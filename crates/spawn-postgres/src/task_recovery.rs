//! Durable storage and projections for automatic task recovery, quota-pool cooldowns,

use std::collections::BTreeMap;

use serde_json::Value;
use spawn_core::event::{EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, SessionId};
use spawn_core::port::{EventLog, StoreError};
use spawn_core::task_recovery::{
    ActiveWorkerInfo, PoolTracker, QUOTA_POOL_EVENT_KIND, QuotaPoolEvent, RecoveryPhase,
    RecoveryStopReason, TASK_RECOVERY_EVENT_KIND, TaskChargeRecord, TaskRecoveryEvent,
    TaskRecoveryState, TaskRecoveryView, build_recovery_view, detect_duplicate_charges,
};

use crate::PostgresStore;
use crate::remote_jobs::ReturnState;

/// Structured fault fields extracted from a `usage_report` event on `exec_<job_id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageReportFault {
    /// Structured fault tag.
    pub fault: String,
    /// Redacted quota pool/account digest, if present.
    pub account: Option<String>,
    /// Quota reset timestamp (ms), if present.
    pub quota_reset_at_ms: Option<i64>,
}

/// Live task + mission context for one task in [`RecoveryPhase::ScheduledRetry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledRecoveryTask {
    /// Task identifier.
    pub task_id: i64,
    /// Mission identifier.
    pub mission_id: i64,
    /// Current task state.
    pub task_state: String,
    /// Current revision round.
    pub revisions: i32,
    /// Whether the mission is `open`/`active` and neither paused nor halted.
    pub mission_active_unpaused: bool,
    /// Current routed preset id, if any.
    pub preset_id: Option<String>,
    /// Latest canonical remote job id, if any.
    pub remote_job: Option<String>,
    /// Folded durable recovery state.
    pub state: TaskRecoveryState,
}

impl PostgresStore {
    fn append_control_observed(
        &self,
        key: &str,
        event_kind: &str,
        terminal_address: String,
        metadata: Value,
    ) -> Result<bool, StoreError> {
        let agent_id =
            AgentId::new("agent_control").map_err(|e| StoreError::Backend(e.to_string()))?;
        let session_id =
            SessionId::new("session_control").map_err(|e| StoreError::Backend(e.to_string()))?;
        Ok(self
            .append(NewEvent {
                agent_id,
                session_id,
                execution_id: None,
                source: Source::Control,
                source_event_id: Some(key.to_string()),
                kind: EventKind::AgentObserved {
                    terminal_address,
                    managed_session_id: None,
                    engine: None,
                    native_session_id: None,
                    fidelity: "control_only".to_string(),
                    origins: vec!["spawn_control".to_string()],
                    event_kind: event_kind.to_string(),
                    summary: None,
                    observed_at_ms: None,
                    metadata,
                },
            })?
            .inserted)
    }

    fn query_control_observed<T: serde::de::DeserializeOwned>(
        &self,
        event_kind: &str,
        terminal: Option<&str>,
    ) -> Result<Vec<T>, StoreError> {
        let rows = self.query(
            "select kind -> 'detail' -> 'metadata' as meta from spawn_events \
              where session_id = 'session_control' and event_name = 'agent.observed' \
                and kind -> 'detail' ->> 'event_kind' = $1 \
                and ($2::text is null or kind -> 'detail' ->> 'terminal_address' = $2) \
              order by id asc",
            &[&event_kind, &terminal],
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|row| serde_json::from_value(row.get("meta")).ok())
            .collect())
    }

    /// Durably append one [`TaskRecoveryEvent`] under idempotency key `key`.
    pub fn append_task_recovery_event(
        &self,
        key: &str,
        event: &TaskRecoveryEvent,
    ) -> Result<bool, StoreError> {
        let metadata =
            serde_json::to_value(event).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        self.append_control_observed(
            key,
            TASK_RECOVERY_EVENT_KIND,
            format!("task:{}", event.task_id()),
            metadata,
        )
    }

    /// Durably append one [`QuotaPoolEvent`] under idempotency key `key`.
    pub fn append_quota_pool_event(
        &self,
        key: &str,
        event: &QuotaPoolEvent,
    ) -> Result<bool, StoreError> {
        let pool_id = match event {
            QuotaPoolEvent::Cooled { pool_id, .. }
            | QuotaPoolEvent::Admitted { pool_id, .. }
            | QuotaPoolEvent::AuthFailed { pool_id, .. }
            | QuotaPoolEvent::Succeeded { pool_id }
            | QuotaPoolEvent::ReauthCompleted { pool_id, .. } => pool_id.as_str(),
        };
        let metadata =
            serde_json::to_value(event).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        self.append_control_observed(
            key,
            QUOTA_POOL_EVENT_KIND,
            format!("pool:{pool_id}"),
            metadata,
        )
    }

    /// Record explicit human takeover for `task_id`, stopping automatic redispatch.
    pub fn record_task_human_takeover(
        &self,
        task_id: i64,
        by: &str,
        reason: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.append_task_recovery_event(
            &format!("task-recovery:takeover:{task_id}:{at_ms}:{by}"),
            &TaskRecoveryEvent::ControlStopped {
                task_id,
                stop_reason: RecoveryStopReason::HumanTakeover {},
                by: by.to_string(),
                at_ms,
                reason: reason.to_string(),
            },
        )
    }

    /// Record explicit verification resolution for an unknown side-effect state.
    pub fn record_task_verification_resolved(
        &self,
        task_id: i64,
        job_id: &str,
        by: &str,
        note: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.append_task_recovery_event(
            &format!("task-recovery:verified:{task_id}:{job_id}:{at_ms}"),
            &TaskRecoveryEvent::VerificationResolved {
                task_id,
                job_id: job_id.to_string(),
                by: by.to_string(),
                note: note.to_string(),
                at_ms,
            },
        )
    }

    /// Record completed re-authentication for `pool_id`.
    pub fn record_pool_reauth_completed(
        &self,
        pool_id: &str,
        by: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        self.append_quota_pool_event(
            &format!("quota-pool:reauth-done:{pool_id}:{at_ms}"),
            &QuotaPoolEvent::ReauthCompleted {
                pool_id: pool_id.to_string(),
                by: by.to_string(),
            },
        )
    }

    /// Read durable [`TaskRecoveryEvent`] records in chronological order.
    pub fn task_recovery_events(
        &self,
        task_id: Option<i64>,
    ) -> Result<Vec<TaskRecoveryEvent>, StoreError> {
        let term = task_id.map(|id| format!("task:{id}"));
        self.query_control_observed(TASK_RECOVERY_EVENT_KIND, term.as_deref())
    }

    /// Fold durable [`TaskRecoveryState`] for every task with recovery history.
    pub fn task_recovery_states(&self) -> Result<BTreeMap<i64, TaskRecoveryState>, StoreError> {
        let mut map: BTreeMap<i64, TaskRecoveryState> = BTreeMap::new();
        for event in &self.task_recovery_events(None)? {
            map.entry(event.task_id()).or_default().apply(event);
        }
        Ok(map)
    }

    /// Read durable [`QuotaPoolEvent`] records in chronological order.
    pub fn quota_pool_events(&self) -> Result<Vec<QuotaPoolEvent>, StoreError> {
        self.query_control_observed(QUOTA_POOL_EVENT_KIND, None)
    }

    /// Fold the durable [`PoolTracker`] across all quota pools.
    pub fn quota_pool_tracker(&self) -> Result<PoolTracker, StoreError> {
        Ok(PoolTracker::fold(&self.quota_pool_events()?))
    }

    /// Read upstream billing/cost rows for `task_ids`.
    pub fn task_charge_records(
        &self,
        task_ids: &[i64],
    ) -> Result<Vec<TaskChargeRecord>, StoreError> {
        if task_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.query_map(
            "select task_id, execution_id, message_id, model, usd::text as usd, at_ms \
               from spawn_cost_messages where task_id = any($1) and usd is not null \
              order by task_id asc, at_ms asc, message_id asc",
            &[&task_ids],
            |row| TaskChargeRecord {
                task_id: row.get("task_id"),
                execution_id: row.get("execution_id"),
                message_id: row.get("message_id"),
                model: row.get("model"),
                usd: row.get("usd"),
                at_ms: row.get("at_ms"),
            },
        )
    }

    /// Build the unified [`TaskRecoveryView`] map for `/api/missions`, `/api/home`, and Task Detail.
    pub fn task_recovery_views(&self) -> Result<BTreeMap<i64, TaskRecoveryView>, StoreError> {
        let states = self.task_recovery_states()?;
        if states.is_empty() {
            return Ok(BTreeMap::new());
        }
        let task_ids: Vec<i64> = states.keys().copied().collect();
        let mut charges_by_task: BTreeMap<i64, Vec<TaskChargeRecord>> = BTreeMap::new();
        for charge in self.task_charge_records(&task_ids)? {
            charges_by_task
                .entry(charge.task_id)
                .or_default()
                .push(charge);
        }
        let active_workers: BTreeMap<i64, ActiveWorkerInfo> = self
            .query(
                "select distinct on (j.task_id) j.task_id, n.name as node_name, \
                        j.spec -> 'inputs' ->> 'engine' as engine, j.spec -> 'inputs' ->> 'model' as model \
                   from spawn_remote_jobs j left join spawn_node_state n on n.node_id = j.node_id \
                  where j.kind = 'agent' and j.task_id is not null \
                    and j.state in ('queued', 'leased', 'result_pending') \
                  order by j.task_id, j.enqueued_at_ms desc",
                &[],
            )?
            .into_iter()
            .map(|row| {
                (
                    row.get("task_id"),
                    ActiveWorkerInfo {
                        node: row.get("node_name"),
                        engine: row.get("engine"),
                        model: row.get("model"),
                    },
                )
            })
            .collect();
        let empty_worker = ActiveWorkerInfo::default();
        let mut views = BTreeMap::new();
        for (task_id, state) in &states {
            let had_recovery =
                !state.attempts.is_empty() || !matches!(state.phase, RecoveryPhase::Clear {});
            let billing = charges_by_task
                .get(task_id)
                .and_then(|bills| detect_duplicate_charges(*task_id, bills, had_recovery));
            let worker = active_workers.get(task_id).unwrap_or(&empty_worker);
            if let Some(view) = build_recovery_view(state, billing, worker) {
                views.insert(*task_id, view);
            }
        }
        Ok(views)
    }

    /// Return tasks currently in [`RecoveryPhase::ScheduledRetry`] joined with live mission/task state.
    pub fn scheduled_recovery_tasks(&self) -> Result<Vec<ScheduledRecoveryTask>, StoreError> {
        let mut result = Vec::new();
        for (task_id, state) in self.task_recovery_states()? {
            if !matches!(state.phase, RecoveryPhase::ScheduledRetry { .. }) {
                continue;
            }
            if let Some(row) = self.query_opt(
                "select k.mission_id, k.state as task_state, k.revisions, k.preset_id, \
                        (m.state in ('open', 'active') and m.pause_event is null and m.halted is null) as mission_active_unpaused, \
                        spawn_task_remote_job(k.id) as remote_job \
                   from mission_tasks k join mission_missions m on m.id = k.mission_id where k.id = $1",
                &[&task_id],
            )? {
                result.push(ScheduledRecoveryTask {
                    task_id,
                    mission_id: row.get("mission_id"),
                    task_state: row.get("task_state"),
                    revisions: row.get("revisions"),
                    mission_active_unpaused: row.get("mission_active_unpaused"),
                    preset_id: row.get("preset_id"),
                    remote_job: row.get("remote_job"),
                    state,
                });
            }
        }
        Ok(result)
    }

    /// Count queued/leased/running agent jobs by their task's current preset.
    pub fn active_agent_jobs_by_preset(&self) -> Result<BTreeMap<String, u32>, StoreError> {
        let rows = self.query(
            "select k.preset_id, count(*)::bigint as active \
               from spawn_remote_jobs j join mission_tasks k on k.id = j.task_id \
              where j.kind = 'agent' and j.task_id is not null \
                and j.state in ('queued', 'leased', 'result_pending') \
                and k.preset_id is not null \
              group by k.preset_id",
            &[],
        )?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let preset: Option<String> = row.get("preset_id");
                let active: i64 = row.get("active");
                Some((preset?, u32::try_from(active).ok()?))
            })
            .collect())
    }

    /// Read the latest structured `usage_report` fault for `job_id`, if any.
    pub fn job_usage_report_fault(
        &self,
        job_id: &str,
    ) -> Result<Option<UsageReportFault>, StoreError> {
        let exec_id = format!("exec_{job_id}");
        Ok(self
            .query_opt(
                "select kind -> 'detail' -> 'metadata' ->> 'fault' as fault, \
                        kind -> 'detail' -> 'metadata' ->> 'account' as account, \
                        (kind -> 'detail' -> 'metadata' ->> 'quota_reset_at_ms')::bigint as reset_at_ms \
                   from spawn_events \
                  where execution_id = $1 and event_name = 'agent.observed' \
                    and kind -> 'detail' ->> 'event_kind' = 'usage_report' \
                    and kind -> 'detail' -> 'metadata' ->> 'fault' is not null \
                  order by id desc limit 1",
                &[&exec_id],
            )?
            .and_then(|row| {
                Some(UsageReportFault {
                    fault: row.get::<_, Option<String>>("fault")?,
                    account: row.get("account"),
                    quota_reset_at_ms: row.get("reset_at_ms"),
                })
            }))
    }

    /// Whether `task_id` holds an unsettled `ReturnState::Uncertain` publication lock.
    pub fn task_has_uncertain_return_lock(&self, task_id: i64) -> Result<bool, StoreError> {
        Ok(self
            .remote_return_reservation(task_id)?
            .is_some_and(|held| held.state == ReturnState::Uncertain))
    }

    /// Effective model input price per million tokens in micro-USD from `spawn_model_prices`.
    pub fn model_price_micros(&self) -> Result<BTreeMap<String, u64>, StoreError> {
        Ok(self
            .query(
                "select model, coalesce((rates ->> 'input')::double precision, 0.0) as input_usd from spawn_model_prices",
                &[],
            )?
            .into_iter()
            .filter_map(|row| {
                let input_usd: f64 = row.get("input_usd");
                (input_usd.is_finite() && input_usd >= 0.0).then(|| {
                    format!("{:.0}", input_usd * 1_000_000.0)
                        .parse::<u64>()
                        .ok()
                        .map(|micros| (row.get("model"), micros))
                })?
            })
            .collect())
    }
}
