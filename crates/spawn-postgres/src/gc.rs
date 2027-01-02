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
/// Default retention window (14 days) for historical `state = 'notice'` rows.
pub const DEFAULT_NOTICE_RETENTION_MS: i64 = 1_209_600_000;
pub(crate) const MIN_NOTICE_RETENTION_MS: i64 = 3_600_000;
pub(crate) const MAX_NOTICE_RETENTION_MS: i64 = 31_536_000_000;
/// Default maximum non-anchor `state = 'notice'` rows retained in `spawn_alerts`.
pub const DEFAULT_MAX_NOTICE_ROWS: i32 = 10_000;
pub(crate) const MIN_MAX_NOTICE_ROWS: i32 = 1;
/// Maximum allowed `max_notice_rows` bound.
pub const MAX_MAX_NOTICE_ROWS: i32 = 100_000;
/// Default maximum rows pruned per sweep.
pub const DEFAULT_MAX_ROW_DELETES: i32 = 10_000;
pub(crate) const MIN_MAX_ROW_DELETES: i32 = 1;
/// Maximum allowed `max_row_deletes` bound.
pub const MAX_MAX_ROW_DELETES: i32 = 100_000;
/// Default retention window (14 days) for ephemeral non-control telemetry events.
pub const DEFAULT_TELEMETRY_EVENT_RETENTION_MS: i64 = 1_209_600_000;
/// Minimum nonzero telemetry event retention window (1 hour); `0` disables pruning.
pub(crate) const MIN_TELEMETRY_EVENT_RETENTION_MS: i64 = 3_600_000;
/// Maximum telemetry event retention window (1 year).
pub const MAX_TELEMETRY_EVENT_RETENTION_MS: i64 = 31_536_000_000;

fn default_telemetry_event_retention_ms() -> i64 {
    DEFAULT_TELEMETRY_EVENT_RETENTION_MS
}

fn default_notice_retention_ms() -> i64 {
    DEFAULT_NOTICE_RETENTION_MS
}

fn default_max_notice_rows() -> i32 {
    DEFAULT_MAX_NOTICE_ROWS
}

/// Bounded policy passed to `public.spawn_gc_sweep(p_policy)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPolicy {
    /// Apply mutations when `true`; dry-run count when `false`.
    pub apply: bool,
    /// Retention window (ms) for terminal `spawn_agent_queue` rows.
    pub queue_retention_ms: i64,
    /// Retention window (ms) for terminal `spawn_remote_jobs` rows.
    pub jobs_retention_ms: i64,
    /// Retention window (ms) for historical non-anchor `spawn_alerts` notice rows.
    #[serde(default = "default_notice_retention_ms")]
    pub notice_retention_ms: i64,
    /// Maximum non-anchor `spawn_alerts` notice rows retained.
    #[serde(default = "default_max_notice_rows")]
    pub max_notice_rows: i32,
    /// Maximum expired/terminal operational rows handled per table per sweep.
    pub max_row_deletes: i32,
    /// Retention window (ms) for ephemeral non-control telemetry events; `0` disables.
    #[serde(default = "default_telemetry_event_retention_ms")]
    pub telemetry_event_retention_ms: i64,
}

impl Default for GcPolicy {
    fn default() -> Self {
        Self {
            apply: false,
            queue_retention_ms: DEFAULT_QUEUE_RETENTION_MS,
            jobs_retention_ms: DEFAULT_JOBS_RETENTION_MS,
            notice_retention_ms: DEFAULT_NOTICE_RETENTION_MS,
            max_notice_rows: DEFAULT_MAX_NOTICE_ROWS,
            max_row_deletes: DEFAULT_MAX_ROW_DELETES,
            telemetry_event_retention_ms: DEFAULT_TELEMETRY_EVENT_RETENTION_MS,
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
                "notice_retention_ms",
                self.notice_retention_ms,
                MIN_NOTICE_RETENTION_MS,
                MAX_NOTICE_RETENTION_MS,
            ),
            (
                "max_notice_rows",
                i64::from(self.max_notice_rows),
                i64::from(MIN_MAX_NOTICE_ROWS),
                i64::from(MAX_MAX_NOTICE_ROWS),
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
        if self.telemetry_event_retention_ms != 0
            && !(MIN_TELEMETRY_EVENT_RETENTION_MS..=MAX_TELEMETRY_EVENT_RETENTION_MS)
                .contains(&self.telemetry_event_retention_ms)
        {
            return Err(format!(
                "telemetry_event_retention_ms {} out of range (0 or {MIN_TELEMETRY_EVENT_RETENTION_MS}..={MAX_TELEMETRY_EVENT_RETENTION_MS})",
                self.telemetry_event_retention_ms
            ));
        }
        Ok(())
    }
}

/// Structured outcome returned by `spawn_prune_alert_notices(...)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticePruneOutcome {
    /// Whether this sweep ran as a read-only dry-run.
    pub dry_run: bool,
    /// Historical `state = 'notice'` rows counted or deleted.
    pub pruned_notices: i64,
    /// `state = 'notice'` rows remaining after the sweep.
    pub remaining_notices: i64,
    /// Latest `source_main_synced` / `source_main_advanced` anchors preserved per `(kind, subject)`.
    pub preserved_anchors: i64,
    /// Timestamp cutoff (ms) used for age-based notice expiry.
    pub cutoff_ms: i64,
    /// Maximum non-anchor notice count enforced.
    pub max_notices: i32,
    /// Maximum rows eligible for deletion in this call.
    pub max_deletes: i32,
    /// Count of pruned notices rolled up by `kind`.
    #[serde(default)]
    pub pruned_by_kind: std::collections::BTreeMap<String, i64>,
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
    /// Historical `spawn_alerts` notice rows counted or deleted.
    #[serde(default)]
    pub deleted_notice_rows: i64,
    /// Old ephemeral non-control telemetry event rows counted or deleted.
    #[serde(default)]
    pub deleted_telemetry_event_rows: i64,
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

fn collect_text_digests(text: &str, out: &mut BTreeSet<String>) {
    for algo in ["sha256:", "blake3:"] {
        let mut rest = text;
        while let Some(pos) = rest.find(algo) {
            let after = &rest[pos + algo.len()..];
            if let Some(hex) = after.get(..64)
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                out.insert(format!("{algo}{}", hex.to_ascii_lowercase()));
            }
            rest = after;
        }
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

    /// Invoke `spawn_prune_alert_notices(...)` to enforce bounded notice retention.
    pub fn prune_alert_notices(
        &self,
        apply: bool,
        retention_ms: i64,
        max_notices: i32,
        max_deletes: i32,
    ) -> Result<NoticePruneOutcome, StoreError> {
        if !(MIN_NOTICE_RETENTION_MS..=MAX_NOTICE_RETENTION_MS).contains(&retention_ms) {
            return Err(StoreError::Rejected(format!(
                "notice_retention_ms {retention_ms} out of range ({MIN_NOTICE_RETENTION_MS}..={MAX_NOTICE_RETENTION_MS})"
            )));
        }
        if !(MIN_MAX_NOTICE_ROWS..=MAX_MAX_NOTICE_ROWS).contains(&max_notices) {
            return Err(StoreError::Rejected(format!(
                "max_notice_rows {max_notices} out of range ({MIN_MAX_NOTICE_ROWS}..={MAX_MAX_NOTICE_ROWS})"
            )));
        }
        if !(MIN_MAX_ROW_DELETES..=MAX_MAX_ROW_DELETES).contains(&max_deletes) {
            return Err(StoreError::Rejected(format!(
                "max_row_deletes {max_deletes} out of range ({MIN_MAX_ROW_DELETES}..={MAX_MAX_ROW_DELETES})"
            )));
        }
        let row = self
            .lock()
            .query_one(
                "select spawn_prune_alert_notices($1, $2, $3, $4)",
                &[&apply, &retention_ms, &max_notices, &max_deletes],
            )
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

    /// Return artifact digests referenced by active remote jobs or non-terminal mission tasks
    /// (`mission_tasks.state not in ('landed', 'cancelled')`, plus any job of such a task).
    pub fn nonterminal_task_artifact_refs(&self) -> Result<BTreeSet<String>, StoreError> {
        let mut out = BTreeSet::new();
        let job_rows = self.query(
            "select j.spec, j.requires, coalesce(j.result, 'null'::jsonb) \
             from spawn_remote_jobs j \
             where j.state in ('queued', 'leased', 'result_pending') \
                or (j.kind = 'agent' and j.state = 'completed' and j.result ->> 'lease_epoch' = j.lease_epoch::text) \
                or exists (select 1 from mission_tasks k where k.id = j.task_id and k.state not in ('landed', 'cancelled'))",
            &[],
        )?;
        for row in job_rows {
            for col in 0..3 {
                collect_json_digests(&row.get::<_, Value>(col), &mut out);
            }
        }
        let task_rows = self.query(
            "select left(brief, 262144), left(coalesce(report, ''), 262144), \
                    left(coalesce(gate_log, ''), 262144) \
             from mission_tasks where state not in ('landed', 'cancelled')",
            &[],
        )?;
        for row in task_rows {
            let texts: (String, String, String) = (row.get(0), row.get(1), row.get(2));
            for text in [texts.0, texts.1, texts.2] {
                collect_text_digests(&text, &mut out);
            }
        }
        Ok(out)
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
                notice_retention_ms: MIN_NOTICE_RETENTION_MS - 1,
                ..def
            }
            .validate()
            .is_err()
        );
        assert!(
            GcPolicy {
                max_notice_rows: MAX_MAX_NOTICE_ROWS + 1,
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
        assert!(
            GcPolicy {
                telemetry_event_retention_ms: MIN_TELEMETRY_EVENT_RETENTION_MS - 1,
                ..def
            }
            .validate()
            .is_err()
        );
        assert!(
            GcPolicy {
                telemetry_event_retention_ms: 0,
                ..def
            }
            .validate()
            .is_ok()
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

    #[test]
    fn collect_text_digests_finds_embedded_urls_and_lowercases_hex() {
        let hex = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789";
        let text = format!(
            "download https://gw.example/node/v1/artifacts/sha256:{hex} and blake3:{hex}\n\
             ignore sha256:short and sha256:nothex_{}",
            "z".repeat(64)
        );
        let mut out = BTreeSet::new();
        collect_text_digests(&text, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out.contains(&format!("sha256:{}", hex.to_ascii_lowercase())));
        assert!(out.contains(&format!("blake3:{}", hex.to_ascii_lowercase())));
    }

    #[test]
    fn nonterminal_task_artifact_refs_protects_open_tasks_not_terminal_only() {
        let hex_a = "a".repeat(64);
        let hex_b = "b".repeat(64);
        let hex_c = "c".repeat(64);
        let hex_d = "d".repeat(64);
        let hex_e = "e".repeat(64);
        let schema = crate::testing::TestSchema::new("artrefs");
        let store = schema.store();
        let mission = store
            .mission_add("artifact refs", &serde_json::json!([]), "human")
            .expect("mission");
        let open_task = store
            .task_assign(
                mission,
                "ephemeral",
                "worker-open",
                &format!("fetch https://gw/node/v1/artifacts/sha256:{hex_a}"),
                "default",
            )
            .expect("open task");
        let done_task = store
            .task_assign(
                mission,
                "ephemeral",
                "worker-done",
                &format!("fetch sha256:{hex_b}"),
                "default",
            )
            .expect("done task");

        let mut client = postgres::Client::connect(&crate::testing::url(), postgres::NoTls)
            .expect("admin client");
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("search_path");
        client
            .execute(
                "update mission_tasks set state = 'landed' where id = $1",
                &[&done_task],
            )
            .expect("close done task");
        let jobs = [
            (
                "job-active-open1",
                "queued",
                open_task,
                format!("{{\"digest\":\"blake3:{hex_c}\"}}"),
            ),
            (
                "job-done-open001",
                "completed",
                open_task,
                format!("{{\"artifact\":\"sha256:{hex_d}\"}}"),
            ),
            (
                "job-active-done1",
                "queued",
                done_task,
                format!("{{\"digest\":\"blake3:{hex_c}\"}}"),
            ),
            (
                "job-done-done0001",
                "completed",
                done_task,
                format!("{{\"digest\":\"sha256:{hex_e}\"}}"),
            ),
        ];
        for (job_id, state, task_id, spec) in jobs {
            let spec_val: serde_json::Value = serde_json::from_str(&spec).expect("spec json");
            client
                .execute(
                    "insert into spawn_remote_jobs (job_id, kind, state, task_id, spec, enqueued_at_ms) \
                     values ($1, 'gate', $2, $3, $4, 1)",
                    &[&job_id, &state, &task_id, &spec_val],
                )
                .expect("insert job");
        }

        let refs = store.nonterminal_task_artifact_refs().expect("refs");
        assert!(
            refs.contains(&format!("sha256:{hex_a}")),
            "non-terminal brief digest protected"
        );
        assert!(
            refs.contains(&format!("blake3:{hex_c}")),
            "queued job digest protected"
        );
        assert!(
            refs.contains(&format!("sha256:{hex_d}")),
            "completed job of open task protected"
        );
        assert!(
            !refs.contains(&format!("sha256:{hex_b}")),
            "landed task brief not protected"
        );
        assert!(
            !refs.contains(&format!("sha256:{hex_e}")),
            "completed job of landed task not protected"
        );
    }
}
