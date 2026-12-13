//! Durable PostgreSQL storage and read projections for automatic task
//! recovery, quota-pool cooldown/re-auth tracking, single-fire wake claims,
//! and upstream double-charge billing reconciliation (issue #735).
//!
//! All recovery and pool events are persisted via [`EventLog::append`] onto
//! `session_control` (`agent_control`, `Source::Control`,
//! `EventKind::AgentObserved`) with atomic `(session_id, source,
//! source_event_id)` idempotency keys. Because `session_control` never enters
//! `spawn_session_state` and `agent.observed` stays outside `control.recorded`
//! / `grading.recorded` folds, durability requires zero schema migrations and
//! is readable by both owner and `spawn_reader`.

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

const CONTROL_AGENT: &str = "agent_control";
const CONTROL_SESSION: &str = "session_control";

/// Structured fault fields extracted from a #731 `usage_report` event on
/// `exec_<job_id>`, when a newer node reported one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageReportFault {
    /// Structured fault tag (`rate_limited`, `quota_exhausted`, `auth_failure`, `unknown_exit`).
    pub fault: String,
    /// Redacted quota pool/account digest (`keep:<16hex>`), if present.
    pub account: Option<String>,
    /// Quota reset timestamp in epoch ms, if present.
    pub quota_reset_at_ms: Option<i64>,
}

/// Live task + mission context for one task currently in
/// [`RecoveryPhase::ScheduledRetry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledRecoveryTask {
    /// Task identifier.
    pub task_id: i64,
    /// Mission identifier.
    pub mission_id: i64,
    /// Current task state (`assigned`, `delivered`, `revise`, `cancelled`, ...).
    pub task_state: String,
    /// Current revision round.
    pub revisions: i32,
    /// Whether the mission is `open`/`active` and neither paused nor halted.
    pub mission_active_unpaused: bool,
    /// Current routed preset id, if any.
    pub preset_id: Option<String>,
    /// Latest canonical remote job id, if any.
    pub remote_job: Option<String>,
    /// Folded durable recovery state for this task.
    pub state: TaskRecoveryState,
}

fn control_ids() -> Result<(AgentId, SessionId), StoreError> {
    let agent = AgentId::new(CONTROL_AGENT).map_err(|e| StoreError::Backend(e.to_string()))?;
    let session =
        SessionId::new(CONTROL_SESSION).map_err(|e| StoreError::Backend(e.to_string()))?;
    Ok((agent, session))
}

impl PostgresStore {
    fn append_control_observed(
        &self,
        key: &str,
        event_kind: &str,
        terminal_address: String,
        metadata: Value,
    ) -> Result<bool, StoreError> {
        let (agent_id, session_id) = control_ids()?;
        let new_event = NewEvent {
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
        };
        Ok(self.append(new_event)?.inserted)
    }

    /// Durably append one [`TaskRecoveryEvent`] under idempotency key `key`.
    /// Returns `true` ONLY when inserted for the first time (atomic single-fire
    /// fence for wakes, fault handling, and takeover records).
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
    /// Returns `true` only when inserted for the first time.
    pub fn append_quota_pool_event(
        &self,
        key: &str,
        event: &QuotaPoolEvent,
    ) -> Result<bool, StoreError> {
        let pool_id = match event {
            QuotaPoolEvent::Cooled { pool_id, .. }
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

    /// Record explicit human takeover for `task_id`, stopping automatic
    /// redispatch immediately.
    pub fn record_task_human_takeover(
        &self,
        task_id: i64,
        by: &str,
        reason: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let key = format!("task-recovery:takeover:{task_id}:{at_ms}:{by}");
        let event = TaskRecoveryEvent::ControlStopped {
            task_id,
            stop_reason: RecoveryStopReason::HumanTakeover {},
            by: by.to_string(),
            at_ms,
            reason: reason.to_string(),
        };
        self.append_task_recovery_event(&key, &event)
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
        let key = format!("task-recovery:verified:{task_id}:{job_id}:{at_ms}");
        let event = TaskRecoveryEvent::VerificationResolved {
            task_id,
            job_id: job_id.to_string(),
            by: by.to_string(),
            note: note.to_string(),
            at_ms,
        };
        self.append_task_recovery_event(&key, &event)
    }

    /// Record completed re-authentication for `pool_id`, restoring authorization
    /// and resetting consecutive 401 counts.
    pub fn record_pool_reauth_completed(
        &self,
        pool_id: &str,
        by: &str,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let key = format!("quota-pool:reauth-done:{pool_id}:{at_ms}");
        let event = QuotaPoolEvent::ReauthCompleted {
            pool_id: pool_id.to_string(),
            by: by.to_string(),
        };
        self.append_quota_pool_event(&key, &event)
    }

    /// Read durable [`TaskRecoveryEvent`] records in chronological order,
    /// optionally filtered to `task_id`. Callable by `spawn_reader`.
    pub fn task_recovery_events(
        &self,
        task_id: Option<i64>,
    ) -> Result<Vec<TaskRecoveryEvent>, StoreError> {
        let rows = if let Some(id) = task_id {
            let term = format!("task:{id}");
            self.query(
                "select kind -> 'detail' -> 'metadata' as meta
                   from spawn_events
                  where session_id = 'session_control'
                    and event_name = 'agent.observed'
                    and kind -> 'detail' ->> 'event_kind' = $1
                    and kind -> 'detail' ->> 'terminal_address' = $2
                  order by id asc",
                &[&TASK_RECOVERY_EVENT_KIND, &term],
            )?
        } else {
            self.query(
                "select kind -> 'detail' -> 'metadata' as meta
                   from spawn_events
                  where session_id = 'session_control'
                    and event_name = 'agent.observed'
                    and kind -> 'detail' ->> 'event_kind' = $1
                  order by id asc",
                &[&TASK_RECOVERY_EVENT_KIND],
            )?
        };
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let meta: Value = row.get("meta");
            if let Ok(event) = serde_json::from_value::<TaskRecoveryEvent>(meta) {
                events.push(event);
            }
        }
        Ok(events)
    }

    /// Fold durable [`TaskRecoveryState`] for every task that has recovery history.
    pub fn task_recovery_states(&self) -> Result<BTreeMap<i64, TaskRecoveryState>, StoreError> {
        let events = self.task_recovery_events(None)?;
        let mut map: BTreeMap<i64, TaskRecoveryState> = BTreeMap::new();
        for event in &events {
            map.entry(event.task_id()).or_default().apply(event);
        }
        Ok(map)
    }

    /// Read durable [`QuotaPoolEvent`] records in chronological order.
    pub fn quota_pool_events(&self) -> Result<Vec<QuotaPoolEvent>, StoreError> {
        let rows = self.query(
            "select kind -> 'detail' -> 'metadata' as meta
               from spawn_events
              where session_id = 'session_control'
                and event_name = 'agent.observed'
                and kind -> 'detail' ->> 'event_kind' = $1
              order by id asc",
            &[&QUOTA_POOL_EVENT_KIND],
        )?;
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let meta: Value = row.get("meta");
            if let Ok(event) = serde_json::from_value::<QuotaPoolEvent>(meta) {
                events.push(event);
            }
        }
        Ok(events)
    }

    /// Fold the durable [`PoolTracker`] across all quota pools.
    pub fn quota_pool_tracker(&self) -> Result<PoolTracker, StoreError> {
        let events = self.quota_pool_events()?;
        Ok(PoolTracker::fold(&events))
    }

    /// Read preserved upstream billing/cost rows from `spawn_cost_messages`,
    /// optionally scoped to one `task_id`. Never deletes or collapses rows.
    pub fn task_charge_records(
        &self,
        task_id: Option<i64>,
    ) -> Result<Vec<TaskChargeRecord>, StoreError> {
        let rows = if let Some(id) = task_id {
            self.query(
                "select task_id, execution_id, message_id, model, usd::text as usd, at_ms
                   from spawn_cost_messages
                  where task_id = $1 and usd is not null
                  order by at_ms asc, message_id asc",
                &[&id],
            )?
        } else {
            self.query(
                "select task_id, execution_id, message_id, model, usd::text as usd, at_ms
                   from spawn_cost_messages
                  where task_id is not null and usd is not null
                  order by task_id asc, at_ms asc, message_id asc",
                &[],
            )?
        };
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            records.push(TaskChargeRecord {
                task_id: row.get("task_id"),
                execution_id: row.get("execution_id"),
                message_id: row.get("message_id"),
                model: row.get("model"),
                usd: row.get("usd"),
                at_ms: row.get("at_ms"),
            });
        }
        Ok(records)
    }

    /// Build the unified [`TaskRecoveryView`] map for `/api/missions`, `/api/home`,
    /// and Task Detail. Callable by read-only `spawn_reader`.
    pub fn task_recovery_views(&self) -> Result<BTreeMap<i64, TaskRecoveryView>, StoreError> {
        let states = self.task_recovery_states()?;
        let charges = self.task_charge_records(None)?;
        let mut charges_by_task: BTreeMap<i64, Vec<TaskChargeRecord>> = BTreeMap::new();
        for charge in charges {
            charges_by_task
                .entry(charge.task_id)
                .or_default()
                .push(charge);
        }
        let active_workers = self.active_remote_task_workers()?;

        let mut task_ids: Vec<i64> = states.keys().copied().collect();
        for task_id in charges_by_task.keys() {
            if !states.contains_key(task_id) {
                task_ids.push(*task_id);
            }
        }

        let empty_state = TaskRecoveryState::default();
        let empty_worker = ActiveWorkerInfo::default();
        let mut views = BTreeMap::new();
        for task_id in task_ids {
            let state = states.get(&task_id).unwrap_or(&empty_state);
            let had_recovery =
                !state.attempts.is_empty() || !matches!(state.phase, RecoveryPhase::Clear {});
            let billing = charges_by_task
                .get(&task_id)
                .and_then(|bills| detect_duplicate_charges(task_id, bills, had_recovery));
            let worker = active_workers.get(&task_id).unwrap_or(&empty_worker);
            if let Some(view) = build_recovery_view(state, billing, worker) {
                views.insert(task_id, view);
            }
        }
        Ok(views)
    }

    /// Read active remote worker metadata per task for [`Self::task_recovery_views`].
    fn active_remote_task_workers(&self) -> Result<BTreeMap<i64, ActiveWorkerInfo>, StoreError> {
        let rows = self.query(
            "select distinct on (j.task_id)
                    j.task_id,
                    n.name as node_name,
                    j.spec -> 'inputs' ->> 'engine' as engine,
                    j.spec -> 'inputs' ->> 'model' as model
               from spawn_remote_jobs j
               left join spawn_node_state n on n.node_id = j.node_id
              where j.kind = 'agent'
                and j.task_id is not null
                and j.state in ('queued', 'leased', 'result_pending')
              order by j.task_id, j.enqueued_at_ms desc",
            &[],
        )?;
        let mut out = BTreeMap::new();
        for row in rows {
            let task_id: i64 = row.get("task_id");
            out.insert(
                task_id,
                ActiveWorkerInfo {
                    node: row.get("node_name"),
                    engine: row.get("engine"),
                    model: row.get("model"),
                },
            );
        }
        Ok(out)
    }

    /// Return every task currently in [`RecoveryPhase::ScheduledRetry`] joined
    /// with its live mission/task state for the automatic wake loop.
    pub fn scheduled_recovery_tasks(&self) -> Result<Vec<ScheduledRecoveryTask>, StoreError> {
        let states = self.task_recovery_states()?;
        let mut result = Vec::new();
        for (task_id, state) in states {
            if !matches!(state.phase, RecoveryPhase::ScheduledRetry { .. }) {
                continue;
            }
            let Some(row) = self.query_opt(
                "select k.mission_id,
                        k.state as task_state,
                        k.revisions,
                        k.preset_id,
                        (m.state in ('open', 'active')
                         and m.pause_event is null
                         and m.halted is null) as mission_active_unpaused,
                        spawn_task_remote_job(k.id) as remote_job
                   from mission_tasks k
                   join mission_missions m on m.id = k.mission_id
                  where k.id = $1",
                &[&task_id],
            )?
            else {
                continue;
            };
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
        Ok(result)
    }

    /// Read the latest structured #731 `usage_report` fault for `job_id`, if any.
    pub fn job_usage_report_fault(
        &self,
        job_id: &str,
    ) -> Result<Option<UsageReportFault>, StoreError> {
        let exec_id = format!("exec_{job_id}");
        let Some(row) = self.query_opt(
            "select kind -> 'detail' -> 'metadata' ->> 'fault' as fault,
                    kind -> 'detail' -> 'metadata' ->> 'account' as account,
                    (kind -> 'detail' -> 'metadata' ->> 'quota_reset_at_ms')::bigint as reset_at_ms
               from spawn_events
              where execution_id = $1
                and event_name = 'agent.observed'
                and kind -> 'detail' ->> 'event_kind' = 'usage_report'
                and kind -> 'detail' -> 'metadata' ->> 'fault' is not null
              order by id desc
              limit 1",
            &[&exec_id],
        )?
        else {
            return Ok(None);
        };
        let Some(fault) = row.get::<_, Option<String>>("fault") else {
            return Ok(None);
        };
        Ok(Some(UsageReportFault {
            fault,
            account: row.get("account"),
            quota_reset_at_ms: row.get("reset_at_ms"),
        }))
    }

    /// Whether `task_id` currently holds an unsettled `ReturnState::Uncertain`
    /// publication lock (owner only).
    pub fn task_has_uncertain_return_lock(&self, task_id: i64) -> Result<bool, StoreError> {
        Ok(self
            .remote_return_reservation(task_id)?
            .is_some_and(|held| held.state == ReturnState::Uncertain))
    }

    /// Read effective model input price per million tokens in micro-USD from
    /// `spawn_model_prices`, used by peer failover price-cap admission.
    pub fn model_price_micros(&self) -> Result<BTreeMap<String, u64>, StoreError> {
        let rows = self.query(
            "select model,
                    coalesce((rates ->> 'input')::double precision, 0.0) as input_usd
               from spawn_model_prices",
            &[],
        )?;
        let mut out = BTreeMap::new();
        for row in rows {
            let model: String = row.get("model");
            let input_usd: f64 = row.get("input_usd");
            if input_usd.is_finite()
                && input_usd >= 0.0
                && let Ok(micros) = format!("{:.0}", input_usd * 1_000_000.0).parse::<u64>()
            {
                out.insert(model, micros);
            }
        }
        Ok(out)
    }
}
