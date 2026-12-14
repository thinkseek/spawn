//! PostgreSQL systemic auto-GC adapter (`spawn_gc_sweep` & active job artifact queries).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_core::port::StoreError;

use crate::{PostgresStore, backend};

pub(crate) const DEFAULT_QUEUE_RETENTION_MS: i64 = 1_209_600_000;
pub(crate) const MIN_QUEUE_RETENTION_MS: i64 = 3_600_000;
pub(crate) const MAX_QUEUE_RETENTION_MS: i64 = 31_536_000_000;
pub(crate) const DEFAULT_JOBS_RETENTION_MS: i64 = 2_592_000_000;
pub(crate) const MIN_JOBS_RETENTION_MS: i64 = 3_600_000;
pub(crate) const MAX_JOBS_RETENTION_MS: i64 = 31_536_000_000;
pub(crate) const DEFAULT_MAX_ROW_DELETES: i32 = 10_000;
pub(crate) const MIN_MAX_ROW_DELETES: i32 = 1;
/// Maximum allowed `max_row_deletes` bound.
pub const MAX_MAX_ROW_DELETES: i32 = 100_000;

/// Bounded policy passed to `public.spawn_gc_sweep(p_policy)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPolicy {
    /// Apply mutations when `true`; dry-run count when `false`.
    pub apply: bool,
    /// Retention window (ms) for terminal `spawn_agent_queue` rows.
    pub queue_retention_ms: i64,
    /// Retention window (ms) for terminal `spawn_remote_jobs` rows.
    pub jobs_retention_ms: i64,
    /// Maximum expired/terminal operational rows handled per table per sweep.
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
        for (name, val, min, max) in [
            (
                "queue_retention_ms",
                self.queue_retention_ms,
                MIN_QUEUE_RETENTION_MS,
                MAX_QUEUE_RETENTION_MS,
            ),
            (
                "jobs_retention_ms",
                self.jobs_retention_ms,
                MIN_JOBS_RETENTION_MS,
                MAX_JOBS_RETENTION_MS,
            ),
            (
                "max_row_deletes",
                i64::from(self.max_row_deletes),
                i64::from(MIN_MAX_ROW_DELETES),
                i64::from(MAX_MAX_ROW_DELETES),
            ),
        ] {
            if !(min..=max).contains(&val) {
                return Err(format!("{name} {val} out of range ({min}..={max})"));
            }
        }
        Ok(())
    }
}

/// Summary returned by `spawn_node_sweep()` inside [`GcSweepOutcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcNodeSweep {
    /// Leases transitioned to `result_pending`.
    pub waiting: i64,
    /// Expired leases fenced after grace elapsed.
    pub fenced: i64,
    /// Nodes marked `lost`.
    pub lost: i64,
}

/// Structured outcome returned by `spawn_gc_sweep(p_policy)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcSweepOutcome {
    /// Whether this sweep ran as a read-only dry-run.
    pub dry_run: bool,
    /// Active Bridge shards holding live advisory locks.
    pub active_bridges: i64,
    /// Stale `spawn_bridge_shards` rows found or removed.
    pub stale_shards: i64,
    /// Expired `spawn_agent_queue` leases counted or failed.
    pub expired_queue_leases: i64,
    /// Terminal `spawn_agent_queue` rows counted or deleted.
    pub deleted_queue_rows: i64,
    /// Terminal `spawn_remote_jobs` rows counted or deleted.
    pub deleted_remote_jobs: i64,
    /// Result of `spawn_node_sweep()` when applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_sweep: Option<GcNodeSweep>,
    /// Control-stream `host.gc` event id when applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_event_id: Option<i64>,
}

/// Active remote jobs and referenced content-addressed artifact digests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveRemoteJobRefs {
    /// Active job ids and unjudged completed agent jobs.
    pub job_ids: BTreeSet<String>,
    /// Normalized `<algo>:<64-hex>` artifact digests referenced by active jobs.
    pub artifact_digests: BTreeSet<String>,
}

fn collect_digest_if_valid(raw: &str, out: &mut BTreeSet<String>) {
    let trimmed = raw.trim();
    let candidate = trimmed
        .rsplit_once("/artifacts/")
        .map_or(trimmed, |(_, suffix)| suffix);
    if let Some((algo, hex)) = candidate.split_once(':')
        && matches!(algo, "sha256" | "blake3")
        && hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        out.insert(format!("{algo}:{}", hex.to_ascii_lowercase()));
    }
}

fn collect_json_digests(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(s) => collect_digest_if_valid(s, out),
        Value::Array(items) => items.iter().for_each(|i| collect_json_digests(i, out)),
        Value::Object(map) => map.values().for_each(|v| collect_json_digests(v, out)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

impl PostgresStore {
    /// Invoke `spawn_gc_sweep(p_policy)`.
    pub fn gc_sweep(&self, policy: &GcPolicy) -> Result<GcSweepOutcome, StoreError> {
        policy.validate().map_err(StoreError::Rejected)?;
        let policy_json =
            serde_json::to_value(policy).map_err(|err| StoreError::Backend(err.to_string()))?;
        let row = self
            .lock()
            .query_one("select spawn_gc_sweep($1)", &[&policy_json])
            .map_err(|err| {
                if let Some(db) = err.as_db_error()
                    && db.code() == &postgres::error::SqlState::INVALID_PARAMETER_VALUE
                {
                    return StoreError::Rejected(db.message().to_string());
                }
                backend(&err)
            })?;
        serde_json::from_value(row.get(0)).map_err(|err| StoreError::Corrupt(err.to_string()))
    }

    /// Return active remote job IDs and referenced artifact digests so host GC preserves them.
    pub fn active_remote_job_refs(&self) -> Result<ActiveRemoteJobRefs, StoreError> {
        let rows = self.query(
            "select job_id, spec, requires from spawn_remote_jobs \
             where state in ('queued', 'leased', 'result_pending') \
                or (kind = 'agent' and state = 'completed' and result ->> 'lease_epoch' = lease_epoch::text)",
            &[],
        )?;
        let mut refs = ActiveRemoteJobRefs::default();
        for row in rows {
            refs.job_ids.insert(row.get(0));
            collect_json_digests(&row.get::<_, Value>(1), &mut refs.artifact_digests);
            collect_json_digests(&row.get::<_, Value>(2), &mut refs.artifact_digests);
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
        assert!(
            GcPolicy {
                queue_retention_ms: MAX_QUEUE_RETENTION_MS + 1,
                ..def
            }
            .validate()
            .is_err()
        );
        assert!(
            GcPolicy {
                jobs_retention_ms: MIN_JOBS_RETENTION_MS - 1,
                ..def
            }
            .validate()
            .is_err()
        );
        assert!(
            GcPolicy {
                max_row_deletes: MAX_MAX_ROW_DELETES + 1,
                ..def
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn collect_json_digests_normalizes_urls_and_requires() {
        let spec = serde_json::json!({"artifact_urls": [{
            "role": "delta_bundle",
            "url": "/node/v1/artifacts/sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "digest": "sha256:0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF"
        }]});
        let requires = serde_json::json!({"registry": "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"});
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
