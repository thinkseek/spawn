//! PostgreSQL systemic auto-GC adapter (`spawn_gc_sweep` & active job artifact queries).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_core::port::StoreError;

use crate::{PostgresStore, backend};

/// Default retention window for terminal `spawn_agent_queue` rows (14 days).
pub(crate) const DEFAULT_QUEUE_RETENTION_MS: i64 = 1_209_600_000;
/// Minimum allowed `queue_retention_ms` policy bound (1 hour).
pub(crate) const MIN_QUEUE_RETENTION_MS: i64 = 3_600_000;
/// Maximum allowed `queue_retention_ms` policy bound (365 days).
pub(crate) const MAX_QUEUE_RETENTION_MS: i64 = 31_536_000_000;

/// Default retention window for terminal `spawn_remote_jobs` rows (30 days).
pub(crate) const DEFAULT_JOBS_RETENTION_MS: i64 = 2_592_000_000;
/// Minimum allowed `jobs_retention_ms` policy bound (1 hour).
pub(crate) const MIN_JOBS_RETENTION_MS: i64 = 3_600_000;
/// Maximum allowed `jobs_retention_ms` policy bound (365 days).
pub(crate) const MAX_JOBS_RETENTION_MS: i64 = 31_536_000_000;

/// Default maximum expired/terminal rows pruned per operational table in one sweep.
pub(crate) const DEFAULT_MAX_ROW_DELETES: i32 = 10_000;
/// Minimum allowed `max_row_deletes` bound.
pub(crate) const MIN_MAX_ROW_DELETES: i32 = 1;
/// Maximum allowed `max_row_deletes` bound.
pub const MAX_MAX_ROW_DELETES: i32 = 100_000;

/// Bounded policy passed to `public.spawn_gc_sweep(p_policy)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPolicy {
    /// Whether to apply mutations (`false` performs a read-only dry-run count).
    pub apply: bool,
    /// Retention window in ms for terminal `spawn_agent_queue` rows.
    pub queue_retention_ms: i64,
    /// Retention window in ms for terminal `spawn_remote_jobs` rows.
    pub jobs_retention_ms: i64,
    /// Maximum expired leases / terminal operational rows handled per table in one sweep.
    pub max_row_deletes: i32,
}

impl Default for GcPolicy {
    fn default() -> Self {
        Self {
            apply: false,
            queue_retention_ms: DEFAULT_QUEUE_RETENTION_MS,
            jobs_retention_ms: DEFAULT_JOBS_RETENTION_MS,
            max_row_deletes: DEFAULT_MAX_ROW_DELETES,
        }
    }
}

impl GcPolicy {
    /// Validate policy bounds locally before invoking PostgreSQL.
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_QUEUE_RETENTION_MS..=MAX_QUEUE_RETENTION_MS).contains(&self.queue_retention_ms) {
            return Err(format!(
                "queue_retention_ms {} out of range ({MIN_QUEUE_RETENTION_MS}..={MAX_QUEUE_RETENTION_MS})",
                self.queue_retention_ms
            ));
        }
        if !(MIN_JOBS_RETENTION_MS..=MAX_JOBS_RETENTION_MS).contains(&self.jobs_retention_ms) {
            return Err(format!(
                "jobs_retention_ms {} out of range ({MIN_JOBS_RETENTION_MS}..={MAX_JOBS_RETENTION_MS})",
                self.jobs_retention_ms
            ));
        }
        if !(MIN_MAX_ROW_DELETES..=MAX_MAX_ROW_DELETES).contains(&self.max_row_deletes) {
            return Err(format!(
                "max_row_deletes {} out of range ({MIN_MAX_ROW_DELETES}..={MAX_MAX_ROW_DELETES})",
                self.max_row_deletes
            ));
        }
        Ok(())
    }
}

/// Summary returned by `spawn_node_sweep()` inside [`GcSweepOutcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcNodeSweep {
    /// Leases transitioned to `result_pending` awaiting grace completion.
    pub waiting: i64,
    /// Expired leases fenced after their grace period elapsed.
    pub fenced: i64,
    /// Nodes marked `lost` after missing their heartbeat threshold.
    pub lost: i64,
}

/// Structured outcome returned by `spawn_gc_sweep(p_policy)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcSweepOutcome {
    /// Whether this sweep ran as a read-only dry-run.
    pub dry_run: bool,
    /// Number of active Bridge shards holding live session advisory locks.
    pub active_bridges: i64,
    /// Stale `spawn_bridge_shards` rows found (or removed when `dry_run == false`).
    pub stale_shards: i64,
    /// Expired `spawn_agent_queue` `delivering` leases candidate-counted (or marked failed).
    pub expired_queue_leases: i64,
    /// Terminal `spawn_agent_queue` rows candidate-counted (or deleted past retention).
    pub deleted_queue_rows: i64,
    /// Terminal `spawn_remote_jobs` rows candidate-counted (or deleted past retention).
    pub deleted_remote_jobs: i64,
    /// Result of `spawn_node_sweep()` when applied (`None` on dry-run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_sweep: Option<GcNodeSweep>,
    /// Control-stream `host.gc` event id when applied (`None` on dry-run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_event_id: Option<i64>,
}

/// Active remote jobs and referenced content-addressed artifact digests (`<algo>:<hex>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveRemoteJobRefs {
    /// Active job ids in states `queued`, `leased`, or `result_pending`, and
    /// completed `agent` jobs not yet judged.
    pub job_ids: BTreeSet<String>,
    /// Normalized `<algo>:<64-hex>` artifact digests referenced by active remote jobs.
    pub artifact_digests: BTreeSet<String>,
}

fn collect_digest_if_valid(raw: &str, out: &mut BTreeSet<String>) {
    let trimmed = raw.trim();
    let candidate = trimmed
        .rsplit_once("/artifacts/")
        .map_or(trimmed, |(_, suffix)| suffix);
    let Some((algo, hex)) = candidate.split_once(':') else {
        return;
    };
    if matches!(algo, "sha256" | "blake3")
        && hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        out.insert(format!("{algo}:{}", hex.to_ascii_lowercase()));
    }
}

fn collect_json_digests(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(s) => collect_digest_if_valid(s, out),
        Value::Array(items) => {
            for item in items {
                collect_json_digests(item, out);
            }
        }
        Value::Object(map) => {
            for val in map.values() {
                collect_json_digests(val, out);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

impl PostgresStore {
    /// Invoke the owner-only `spawn_gc_sweep(p_policy)` PostgreSQL RPC.
    ///
    /// Runs in a single PostgreSQL statement transaction: when `policy.apply` is
    /// `true`, expired leases, terminal operational row pruning, `spawn_node_sweep()`,
    /// and one `host.gc` audit event commit atomically under SQL's GC/append locks;
    /// when `false`, performs a read-only count snapshot without mutating rows.
    ///
    /// # Errors
    ///
    /// - [`StoreError::Rejected`] on out-of-range policy bounds (client or SQL
    ///   `22023`) or missing owner privilege;
    /// - [`StoreError::Unreachable`] on connection loss;
    /// - [`StoreError::Corrupt`] if the returned JSON cannot decode into [`GcSweepOutcome`].
    pub fn gc_sweep(&self, policy: &GcPolicy) -> Result<GcSweepOutcome, StoreError> {
        policy.validate().map_err(StoreError::Rejected)?;
        let policy_json =
            serde_json::to_value(policy).map_err(|err| StoreError::Backend(err.to_string()))?;
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let row = client
            .query_one("select spawn_gc_sweep($1)", &[&policy_json])
            .map_err(|err| {
                if let Some(db) = err.as_db_error()
                    && db.code() == &postgres::error::SqlState::INVALID_PARAMETER_VALUE
                {
                    return StoreError::Rejected(db.message().to_string());
                }
                backend(&err)
            })?;
        let outcome: Value = row.get(0);
        serde_json::from_value(outcome).map_err(|err| StoreError::Corrupt(err.to_string()))
    }

    /// Return active remote job IDs and referenced artifact digests (`queued`, `leased`,
    /// `result_pending`, and an `agent` job completed but not yet judged: its bundle
    /// and result wait for the integrator's collection) so host disk GC never deletes
    /// artifacts or results in flight.
    ///
    /// Runs as one read-only `SELECT` snapshot with no advisory lock; connectivity
    /// failures map to [`StoreError::Unreachable`].
    pub fn active_remote_job_refs(&self) -> Result<ActiveRemoteJobRefs, StoreError> {
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rows = client
            .query(
                "select job_id, spec, requires
                   from spawn_remote_jobs
                  where state in ('queued', 'leased', 'result_pending')
                     -- Judging (valid or a fault, kept or not) moves the epoch past the result's.
                     or (kind = 'agent' and state = 'completed'
                         and result ->> 'lease_epoch' = lease_epoch::text)",
                &[],
            )
            .map_err(|err| backend(&err))?;
        let mut refs = ActiveRemoteJobRefs::default();
        for row in rows {
            let job_id: String = row.get(0);
            let spec: Value = row.get(1);
            let requires: Value = row.get(2);
            refs.job_ids.insert(job_id);
            collect_json_digests(&spec, &mut refs.artifact_digests);
            collect_json_digests(&requires, &mut refs.artifact_digests);
        }
        Ok(refs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_defaults_and_bounds_validate_strictly() {
        let def = GcPolicy::default();
        assert!(!def.apply);
        def.validate().expect("default policy must validate");

        let bad_queue = GcPolicy {
            queue_retention_ms: MAX_QUEUE_RETENTION_MS + 1,
            ..def
        };
        assert!(bad_queue.validate().is_err());

        let bad_jobs = GcPolicy {
            jobs_retention_ms: MIN_JOBS_RETENTION_MS - 1,
            ..def
        };
        assert!(bad_jobs.validate().is_err());

        let bad_rows = GcPolicy {
            max_row_deletes: MAX_MAX_ROW_DELETES + 1,
            ..def
        };
        assert!(bad_rows.validate().is_err());
    }

    #[test]
    fn collect_json_digests_normalizes_urls_and_requires() {
        let spec = serde_json::json!({
            "artifact_urls": [
                {
                    "role": "delta_bundle",
                    "url": "/node/v1/artifacts/sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "digest": "sha256:0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF"
                }
            ]
        });
        let requires = serde_json::json!({
            "registry": "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        });
        let mut out = BTreeSet::new();
        collect_json_digests(&spec, &mut out);
        collect_json_digests(&requires, &mut out);
        assert!(
            out.contains("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert!(
            out.contains("blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(out.len(), 2);
    }
}
