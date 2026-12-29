//! PostgreSQL persistence for authorized schedules, event triggers, and

use postgres::Row;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::automation::{
    AutomationState, BoundaryVerdict, DeliveryTarget, LongRunLimits, MisfirePolicy, OutboundAuth,
    OutboundState, PaidUsageAuth, ProjectBoundarySnapshot, RunStatus, StopReason, TimelineRunEntry,
    TriggerSpec, UsageBillingMode, evaluate_boundary_and_paid_auth,
};
use spawn_core::port::StoreError;
use spawn_core::redact::redact;

use crate::row::{self, corrupt};
use crate::{PostgresStore, backend};

fn masked_strings(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact(text)),
        Value::Array(items) => Value::Array(items.iter().map(masked_strings).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), masked_strings(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Stored row from `spawn_automations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRecord {
    /// Automation identifier.
    pub id: i64,
    /// Parent mission identifier.
    pub mission_id: i64,
    /// Project boundary recorded at creation and re-checked on every trigger.
    pub project_boundary: String,
    /// Human-readable automation name.
    pub name: String,
    /// Task prompt / goal brief template.
    pub brief: String,
    /// Trigger specification (schedule, interval, event, or long-running).
    pub trigger_spec: TriggerSpec,
    /// Configured IANA timezone name.
    pub timezone: String,
    /// Misfire policy (`skip` or `catch_up_once`).
    pub misfire_policy: MisfirePolicy,
    /// Deliverable location or outbound channel target.
    pub delivery_target: DeliveryTarget,
    /// Paid-usage authorization (strictly separate from outbound publish).
    pub paid_auth: PaidUsageAuth,
    /// Outbound publish authorization (default `draft_only`).
    pub outbound_auth: OutboundAuth,
    /// Optional long-running goal stop limits.
    pub long_run_limits: Option<LongRunLimits>,
    /// Current lifecycle state.
    pub state: AutomationState,
    /// Monotonic generation bumped on pause/resume/cancel/revoke.
    pub generation: i64,
    /// Monotonic authorization epoch bumped on auth update/revocation.
    pub auth_epoch: i64,
    /// Completed rounds count.
    pub rounds_completed: u32,
    /// Cumulative spend recorded across runs in micro-USD.
    pub spent_usd_micros: i64,
    /// Start instant for wall-clock limits.
    pub started_at_ms: i64,
    /// Watermark of last evaluated/fired schedule slot.
    pub last_slot_ms: Option<i64>,
    /// Earliest next due instant for wake-on-record scheduling.
    pub next_due_ms: Option<i64>,
    /// Principal who created this automation.
    pub created_by: String,
    /// Creation timestamp in epoch ms.
    pub created_at_ms: i64,
    /// Last update timestamp in epoch ms.
    pub updated_at_ms: i64,
}

/// One statement snapshot for a scheduler pass, in automation and run ID order.
#[derive(Debug, Default)]
pub struct AutomationTick {
    /// Definitions, including inactive ones with outstanding runs.
    pub automations: Vec<AutomationRecord>,
    /// In-flight runs and their linked task states.
    pub running: Vec<(AutomationRunRecord, Option<String>)>,
    /// Earliest active deadline before any writes by this pass.
    pub next_due_ms: Option<i64>,
}

/// Stored row from `spawn_automation_runs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRunRecord {
    /// Run identifier.
    pub id: i64,
    /// Parent automation identifier.
    pub automation_id: i64,
    /// Parent mission identifier.
    pub mission_id: i64,
    /// Linked `mission_tasks.id` when dispatched onto the mission task line.
    pub task_id: Option<i64>,
    /// Trigger kind discriminator.
    pub trigger_kind: String,
    /// Canonical deduplication key (`(schedule_id, slot)` or `(source, event_id)`).
    pub dedup_key: String,
    /// Human-readable slot or event label.
    pub slot_label: Option<String>,
    /// Event source when triggered by an event.
    pub event_source: Option<String>,
    /// Event identifier when triggered by an event.
    pub event_id: Option<String>,
    /// Automation generation at admission time.
    pub generation: i64,
    /// Authorization epoch at admission time.
    pub auth_epoch: i64,
    /// Run lifecycle status.
    pub status: RunStatus,
    /// Optional block or cancellation reason.
    pub block_reason: Option<String>,
    /// Recorded cost in micro-USD.
    pub cost_usd_micros: i64,
    /// Billing mode (`subscription` or `paid`).
    pub billing: String,
    /// Deliverable link or artifact reference.
    pub deliverable_ref: Option<String>,
    /// Outbound delivery state.
    pub outbound_state: OutboundState,
    /// Human decision prompt, if required.
    pub decision_needed: Option<String>,
    /// Start timestamp in epoch ms.
    pub started_at_ms: i64,
    /// Finish timestamp in epoch ms, if terminal.
    pub finished_at_ms: Option<i64>,
}

/// How an admitted run should be dispatched onto the mission task line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunDispatchMode {
    /// Record a blocked trigger without dispatching any mission task.
    Blocked {
        /// Machine/human explanation why the trigger was blocked.
        reason: String,
        /// Optional decision-needed summary.
        decision_needed: Option<String>,
    },
    /// Admit a live run and atomically assign a linked ephemeral `mission_tasks` row.
    DispatchTask {
        /// Ephemeral worker label for `spawn_task_assign`.
        worker_label: String,
        /// Full task brief (masked before SQL).
        task_brief: String,
        /// Billing mode (`subscription` or `paid`).
        billing: String,
        /// Estimated paid cost in micro-USD recorded until completion.
        estimated_cost_usd_micros: i64,
    },
}

/// Atomic trigger admission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmitRunRequest {
    /// Automation identifier.
    pub automation_id: i64,
    /// Expected automation generation (aborts if concurrent pause/cancel/revoke happened).
    pub expected_generation: i64,
    /// Expected authorization epoch (aborts if auth changed/revoked).
    pub expected_auth_epoch: i64,
    /// Canonical deduplication key.
    pub dedup_key: String,
    /// Optional human-readable slot or event label.
    pub slot_label: Option<String>,
    /// Event source (set only for event triggers).
    pub event_source: Option<String>,
    /// Event id (set only for event triggers).
    pub event_id: Option<String>,
    /// Optional new `last_slot_ms` watermark to persist atomically.
    pub new_last_slot_ms: Option<i64>,
    /// Optional new `next_due_ms` to persist atomically.
    pub new_next_due_ms: Option<i64>,
    /// Timestamp of admission in epoch ms.
    pub now_ms: i64,
    /// Blocked record vs live task dispatch.
    pub mode: RunDispatchMode,
}

/// Outcome of [`PostgresStore::admit_automation_run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitRunOutcome {
    /// New run admitted (and linked task assigned when `DispatchTask`).
    Admitted {
        /// Created run identifier.
        run_id: i64,
        /// Created linked `mission_tasks.id`, if dispatched.
        task_id: Option<i64>,
    },
    /// Run recorded as blocked by the live boundary or paid-auth check.
    Blocked {
        /// Created blocked run identifier.
        run_id: i64,
        /// Machine/human explanation why the trigger was blocked.
        block_reason: String,
    },
    /// Deduplicated: slot or `(source, event_id)` was already recorded.
    Duplicate {
        /// Existing run identifier.
        existing_run_id: i64,
    },
    /// Another run for this automation is still queued/running.
    AlreadyInFlight {
        /// In-flight run identifier.
        run_id: i64,
    },
    /// Automation was concurrently paused, cancelled, revoked, or mutated.
    StaleOrInactive {
        /// Live automation state observed under the lock.
        state: String,
        /// Live generation observed under the lock.
        generation: i64,
    },
}

/// Request to mark an automation run finished and accumulate spend/rounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompleteRunRequest {
    /// Run identifier.
    pub run_id: i64,
    /// Terminal status (`completed`, `failed`, or `cancelled`).
    pub status: RunStatus,
    /// Recorded cost in micro-USD.
    pub cost_usd_micros: i64,
    /// Optional deliverable link / reference.
    pub deliverable_ref: Option<String>,
    /// Resulting outbound state (e.g. `DraftReady` or `NotRequired`).
    pub outbound_state: OutboundState,
    /// Optional decision-needed prompt for the timeline.
    pub decision_needed: Option<String>,
    /// Finish timestamp in epoch ms.
    pub finished_at_ms: i64,
}

const SELECT_AUTOMATIONS: &str = "select id, mission_id, project_boundary, name, brief, \
    trigger_kind, trigger_spec, timezone, misfire_policy, delivery_target, paid_auth, \
    outbound_auth, long_run_limits, state, state_reason, generation, auth_epoch, \
    rounds_completed, spent_usd_micros, started_at_ms, last_slot_ms, next_due_ms, \
    created_by, created_at_ms, updated_at_ms \
    from spawn_automations \
    where ($1::bigint is null or mission_id = $1) \
    order by id";

const SELECT_RUNS: &str = "select id, automation_id, mission_id, task_id, trigger_kind, \
    dedup_key, slot_label, event_source, event_id, generation, auth_epoch, status, \
    block_reason, cost_usd_micros, billing, deliverable_ref, outbound_state, \
    decision_needed, started_at_ms, finished_at_ms \
    from spawn_automation_runs \
    where ($1::bigint is null or automation_id = $1) \
      and ($2::bigint is null or mission_id = $2) \
    order by started_at_ms asc, id asc \
    limit $3";

const LOCK_AUTO_TX: &str = "select spawn_lock_migrate_shared(); \
    select pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()))";

fn lock_mission_tx(tx: &mut postgres::Transaction<'_>, mission_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
        &[&mission_id],
    )
    .map_err(|e| backend(&e))?;
    Ok(())
}

impl PostgresStore {
    fn in_automation_tx<T>(
        &self,
        run: impl FnOnce(&mut postgres::Transaction<'_>) -> Result<Option<T>, StoreError>,
        on_abort: impl FnOnce() -> T,
    ) -> Result<T, StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|e| backend(&e))?;
        tx.batch_execute(LOCK_AUTO_TX).map_err(|e| backend(&e))?;
        match run(&mut tx)? {
            Some(val) => {
                tx.commit().map_err(|e| backend(&e))?;
                Ok(val)
            }
            None => Ok(on_abort()),
        }
    }

    fn lock_auto_mission(
        tx: &mut postgres::Transaction<'_>,
        automation_id: i64,
    ) -> Result<Option<i64>, StoreError> {
        let Some(row) = tx
            .query_opt(
                "select mission_id from spawn_automations where id = $1",
                &[&automation_id],
            )
            .map_err(|e| backend(&e))?
        else {
            return Ok(None);
        };
        let mission_id: i64 = row::get(&row, 0)?;
        lock_mission_tx(tx, mission_id)?;
        Ok(Some(mission_id))
    }

    /// Execute a checked `spawn_human_automation(op, payload)` mutation.
    pub fn human_automation(&self, op: &str, payload: &Value) -> Result<Value, StoreError> {
        let safe_payload = masked_strings(payload);
        row::get(
            &self.query_one(
                "select spawn_human_automation($1, $2)",
                &[&op, &safe_payload],
            )?,
            0,
        )
    }

    /// One-statement scheduler tick snapshot of automations and in-flight runs.
    pub fn automation_tick(&self) -> Result<AutomationTick, StoreError> {
        let sql = format!(
            "select a.*, to_jsonb(r) as run, k.state as task_state \
               from ({SELECT_AUTOMATIONS}) a \
               left join spawn_automation_runs r on r.automation_id = a.id and r.status in ('queued', 'running') \
               left join mission_tasks k on k.id = r.task_id order by a.id"
        );
        let rows = self
            .lock()
            .query_typed(&sql, &[(&None::<i64>, postgres::types::Type::INT8)])
            .map_err(|e| backend(&e))?;
        let mut tick = AutomationTick::default();
        for row in &rows {
            let auto = decode_automation_row(row)?;
            if let Some(run) = row.try_get::<_, Option<Value>>("run").map_err(corrupt)? {
                tick.running.push((
                    serde_json::from_value(run).map_err(corrupt)?,
                    row.try_get("task_state").map_err(corrupt)?,
                ));
            }
            if matches!(auto.state, AutomationState::Active {})
                && let Some(at) = auto.next_due_ms
            {
                tick.next_due_ms = Some(tick.next_due_ms.map_or(at, |due| due.min(at)));
            }
            tick.automations.push(auto);
        }
        tick.running.sort_unstable_by_key(|(run, _)| run.id);
        Ok(tick)
    }

    /// List automations, optionally filtered to one mission.
    pub fn list_automations(
        &self,
        mission_id: Option<i64>,
    ) -> Result<Vec<AutomationRecord>, StoreError> {
        self.query_vec(SELECT_AUTOMATIONS, &[&mission_id], decode_automation_row)
    }

    /// List automation runs in chronological order, optionally filtered.
    pub fn list_automation_runs(
        &self,
        automation_id: Option<i64>,
        mission_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AutomationRunRecord>, StoreError> {
        let bounded = limit.clamp(1, 2000);
        self.query_vec(
            SELECT_RUNS,
            &[&automation_id, &mission_id, &bounded],
            decode_run_row,
        )
    }

    /// Count every run ever admitted for an automation (monotonic attempt sequence).
    pub fn automation_run_count(&self, automation_id: i64) -> Result<i64, StoreError> {
        row::get(
            &self.query_one(
                "select count(*) from spawn_automation_runs where automation_id = $1",
                &[&automation_id],
            )?,
            0,
        )
    }

    /// Earliest `next_due_ms` across active automations.
    pub fn automation_next_due_ms(&self) -> Result<Option<i64>, StoreError> {
        row::get(
            &self.query_one(
                "select min(next_due_ms) from spawn_automations where state = 'active' and next_due_ms is not null",
                &[],
            )?,
            0,
        )
    }

    /// Atomically admit one automation run under `L0 -> TOPO -> L2 -> FOR UPDATE`.
    pub fn admit_automation_run(
        &self,
        req: &AdmitRunRequest,
    ) -> Result<AdmitRunOutcome, StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|e| backend(&e))?;
        tx.batch_execute(LOCK_AUTO_TX).map_err(|e| backend(&e))?;
        let Some(mid) = Self::lock_auto_mission(&mut tx, req.automation_id)? else {
            return Ok(AdmitRunOutcome::StaleOrInactive {
                state: "missing".into(),
                generation: 0,
            });
        };
        let sql = "select state, generation, auth_epoch, trigger_kind, project_boundary, paid_auth from spawn_automations where id = $1 for update";
        let row = tx
            .query_one(sql, &[&req.automation_id])
            .map_err(|e| backend(&e))?;
        let state: String = row::get(&row, 0)?;
        let genv: i64 = row::get(&row, 1)?;
        let epoch: i64 = row::get(&row, 2)?;
        let kind: String = row::get(&row, 3)?;
        if state != "active" || genv != req.expected_generation || epoch != req.expected_auth_epoch
        {
            return Ok(AdmitRunOutcome::StaleOrInactive {
                state,
                generation: genv,
            });
        }
        if let Some(existing_run_id) = find_duplicate_run(&mut tx, req)? {
            return Ok(AdmitRunOutcome::Duplicate { existing_run_id });
        }
        let sql = "select id from spawn_automation_runs where automation_id = $1 and status in ('queued', 'running') limit 1";
        let inflight = tx
            .query_opt(sql, &[&req.automation_id])
            .map_err(|e| backend(&e))?;
        if let Some(inflight) = inflight {
            return Ok(AdmitRunOutcome::AlreadyInFlight {
                run_id: row::get(&inflight, 0)?,
            });
        }
        let project_boundary: String = row::get(&row, 4)?;
        let paid_auth: PaidUsageAuth = row::json(&row, 5)?;
        let spent = refresh_automation_spend(&mut tx, req.automation_id)?;
        let billing = match &req.mode {
            RunDispatchMode::DispatchTask {
                billing,
                estimated_cost_usd_micros,
                ..
            } if billing == "paid" => UsageBillingMode::Paid {
                estimated_usd_micros: (*estimated_cost_usd_micros).max(0),
            },
            _ => UsageBillingMode::Subscription,
        };
        let boundary_sql = "select jsonb_build_object('expected_boundary', $2::text, 'live_boundary', spawn_mission_project_boundary(id), 'mission_state', state, 'mission_availability', case when pause_event is not null then 'paused' when halted is not null then 'halted' else 'runnable' end) from mission_missions where id = $1";
        let boundary = tx
            .query_opt(boundary_sql, &[&mid, &project_boundary])
            .map_err(|e| backend(&e))?
            .map(|row| row::json::<ProjectBoundarySnapshot>(&row, 0))
            .transpose()?;
        let verdict = boundary.map_or_else(
            || BoundaryVerdict::Denied {
                code: "mission_missing".into(),
                reason: format!("mission {mid} missing"),
            },
            |snapshot| {
                evaluate_boundary_and_paid_auth(
                    &AutomationState::Active {},
                    &snapshot,
                    &paid_auth,
                    spent,
                    billing,
                    req.now_ms,
                )
            },
        );
        let (mode, blocked) = match verdict {
            BoundaryVerdict::Allowed {} => {
                let reason = match &req.mode {
                    RunDispatchMode::Blocked { reason, .. } => Some(reason.clone()),
                    RunDispatchMode::DispatchTask { .. } => None,
                };
                (req.mode.clone(), reason)
            }
            BoundaryVerdict::Denied { code, reason } => {
                let block_reason = format!("{code}: {reason}");
                (
                    RunDispatchMode::Blocked {
                        reason: block_reason.clone(),
                        decision_needed: Some(format!("[{code}] {reason}")),
                    },
                    Some(block_reason),
                )
            }
        };
        let (run_id, task_id) = insert_admitted_run(&mut tx, req, &mode, mid, genv, epoch, &kind)?;
        tx.commit().map_err(|e| backend(&e))?;
        if let Some(block_reason) = blocked {
            return Ok(AdmitRunOutcome::Blocked {
                run_id,
                block_reason,
            });
        }
        Ok(AdmitRunOutcome::Admitted { run_id, task_id })
    }

    /// Advance schedule watermark and `next_due_ms` atomically when slots are skipped.
    pub fn advance_automation_watermark(
        &self,
        automation_id: i64,
        expected_generation: i64,
        last_slot_ms: i64,
        next_due_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        self.in_automation_tx(
            |tx| {
                if Self::lock_auto_mission(tx, automation_id)?.is_none() {
                    return Ok(None);
                }
                let changed = tx
                    .execute(
                        "update spawn_automations set last_slot_ms = greatest(coalesce(last_slot_ms, $2), $2), next_due_ms = $3, updated_at_ms = $4 where id = $1 and state = 'active' and generation = $5",
                        &[&automation_id, &last_slot_ms, &next_due_ms, &now_ms, &expected_generation],
                    )
                    .map_err(|e| backend(&e))?;
                Ok(Some(changed == 1))
            },
            || false,
        )
    }

    /// Stop an active automation due to a guardrail limit, cancelling in-flight runs.
    /// Acquires L1 (`1399957337`) before L0, TOPO shared, and L2 to match the SQL lock order.
    pub fn stop_automation_guardrail(
        &self,
        automation_id: i64,
        expected_generation: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let safe_reason = redact(reason);
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|e| backend(&e))?;
        let landing_free: bool = row::get(
            &tx.query_one("select pg_try_advisory_xact_lock(1399957337)", &[])
                .map_err(|e| backend(&e))?,
            0,
        )?;
        tx.batch_execute(LOCK_AUTO_TX).map_err(|e| backend(&e))?;
        if Self::lock_auto_mission(&mut tx, automation_id)?.is_none() {
            return Ok(false);
        }
        let changed = tx
            .execute(
                "update spawn_automations set state = 'stopped', state_reason = $2, generation = generation + 1, auth_epoch = auth_epoch + 1, next_due_ms = null, updated_at_ms = $3 where id = $1 and state = 'active' and generation = $4",
                &[&automation_id, &safe_reason, &now_ms, &expected_generation],
            )
            .map_err(|e| backend(&e))?;
        if changed == 0 {
            return Ok(false);
        }
        cancel_inflight_runs(&mut tx, automation_id, &safe_reason, now_ms, landing_free)?;
        refresh_automation_spend(&mut tx, automation_id)?;
        tx.commit().map_err(|e| backend(&e))?;
        Ok(true)
    }

    /// Finalize an automation run, updating spend/rounds and outbound state.
    pub fn complete_automation_run(&self, req: &CompleteRunRequest) -> Result<(), StoreError> {
        self.in_automation_tx(
            |tx| {
                let row = tx
                    .query_one(
                        "select automation_id, mission_id from spawn_automation_runs where id = $1",
                        &[&req.run_id],
                    )
                    .map_err(|e| backend(&e))?;
                let (automation_id, mission_id): (i64, i64) = (row::get(&row, 0)?, row::get(&row, 1)?);
                lock_mission_tx(tx, mission_id)?;
                let row = tx
                    .query_one(
                        "select task_id, cost_usd_micros, status from spawn_automation_runs where id = $1 for update",
                        &[&req.run_id],
                    )
                    .map_err(|e| backend(&e))?;
                let task_id: Option<i64> = row::get(&row, 0)?;
                let stored_cost: i64 = row::get(&row, 1)?;
                let status: String = row::get(&row, 2)?;
                if !matches!(status.as_str(), "queued" | "running") {
                    return Ok(None);
                }
                refresh_automation_spend(tx, automation_id)?;
                let outbound_json = serde_json::to_value(&req.outbound_state).map_err(corrupt)?;
                let (safe_ref, safe_decision) = (
                    req.deliverable_ref.as_deref().map(redact),
                    req.decision_needed.as_deref().map(redact),
                );
                let ledger_cost = match task_id {
                    Some(tid) => row::get::<i64>(
                        &tx.query_one(
                            "select coalesce(round(sum(usd) * 1000000), 0)::bigint \
                               from spawn_cost_messages where task_id = $1",
                            &[&tid],
                        )
                        .map_err(|e| backend(&e))?,
                        0,
                    )?
                    .max(0),
                    None => 0,
                };
                let explicit = req.cost_usd_micros.max(0);
                let cost = if req.status == RunStatus::Cancelled || ledger_cost > 0 {
                    ledger_cost
                } else if explicit > 0 {
                    explicit
                } else {
                    stored_cost.max(0)
                };
                tx.execute(
                    "update spawn_automation_runs set status = $2, cost_usd_micros = $3, deliverable_ref = $4, outbound_state = $5, decision_needed = $6, finished_at_ms = $7 where id = $1",
                    &[&req.run_id, &req.status.as_str(), &cost, &safe_ref, &outbound_json, &safe_decision, &req.finished_at_ms],
                )
                .map_err(|e| backend(&e))?;
                let round_inc: i32 = i32::from(req.status == RunStatus::Completed);
                tx.execute(
                    "update spawn_automations set rounds_completed = rounds_completed + $2, spent_usd_micros = spent_usd_micros + $3, updated_at_ms = $4 where id = $1",
                    &[&automation_id, &round_inc, &cost, &req.finished_at_ms],
                )
                .map_err(|e| backend(&e))?;
                Ok(Some(()))
            },
            || (),
        )
    }

    /// Transition a run's `outbound_state` fenced on active, generation, auth_epoch, run status, and exact previous state.
    pub fn update_run_outbound_state(
        &self,
        run_id: i64,
        expected_auth_epoch: i64,
        expected_generation: i64,
        expected_prev: &OutboundState,
        outbound_state: &OutboundState,
        decision_needed: Option<&str>,
    ) -> Result<bool, StoreError> {
        self.in_automation_tx(
            |tx| {
                let Some(row) = tx
                    .query_opt(
                        "select automation_id, mission_id from spawn_automation_runs where id = $1",
                        &[&run_id],
                    )
                    .map_err(|e| backend(&e))?
                else {
                    return Ok(None);
                };
                let (automation_id, mission_id): (i64, i64) = (row::get(&row, 0)?, row::get(&row, 1)?);
                lock_mission_tx(tx, mission_id)?;
                let current: bool = row::get(
                    &tx.query_one(
                        "select state = 'active' and generation = $2 and auth_epoch = $3 from spawn_automations where id = $1 for update",
                        &[&automation_id, &expected_generation, &expected_auth_epoch],
                    )
                    .map_err(|e| backend(&e))?,
                    0,
                )?;
                if !current {
                    return Ok(None);
                }
                let prev_json = serde_json::to_value(expected_prev).map_err(corrupt)?;
                let outbound_json = serde_json::to_value(outbound_state).map_err(corrupt)?;
                let safe_decision = decision_needed.map(redact);
                let changed = tx
                    .execute(
                        "update spawn_automation_runs set outbound_state = $2, decision_needed = $3 \
                          where id = $1 and status = 'completed' and outbound_state = $4",
                        &[&run_id, &outbound_json, &safe_decision, &prev_json],
                    )
                    .map_err(|e| backend(&e))?;
                Ok(Some(changed == 1))
            },
            || false,
        )
    }

    /// Chronological [`TimelineRunEntry`] records joined with automation names.
    pub fn list_automation_timeline(
        &self,
        automation_id: Option<i64>,
        mission_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<TimelineRunEntry>, StoreError> {
        let bounded = limit.clamp(1, 2000);
        self.query_vec(
            "select r.id, r.automation_id, a.name, r.mission_id, r.task_id, r.trigger_kind, r.dedup_key, r.slot_label, r.status, r.cost_usd_micros, r.billing, r.deliverable_ref, r.outbound_state, r.decision_needed, r.started_at_ms, r.finished_at_ms \
               from spawn_automation_runs r join spawn_automations a on a.id = r.automation_id \
              where ($1::bigint is null or r.automation_id = $1) and ($2::bigint is null or r.mission_id = $2) \
              order by r.started_at_ms asc, r.id asc limit $3",
            &[&automation_id, &mission_id, &bounded],
            |row| {
                let status_raw: String = row::get(row, 8)?;
                Ok(TimelineRunEntry {
                    run_id: row::get(row, 0)?,
                    automation_id: row::get(row, 1)?,
                    automation_name: row::get(row, 2)?,
                    mission_id: row::get(row, 3)?,
                    task_id: row::get(row, 4)?,
                    trigger_kind: row::get(row, 5)?,
                    dedup_key: row::get(row, 6)?,
                    slot_label: row::get(row, 7)?,
                    status: RunStatus::parse(&status_raw).map_err(corrupt)?,
                    cost_usd_micros: row::get(row, 9)?,
                    billing: row::get(row, 10)?,
                    deliverable_ref: row::get(row, 11)?,
                    outbound_state: row::json(row, 12)?,
                    decision_needed: row::get(row, 13)?,
                    started_at_ms: row::get(row, 14)?,
                    finished_at_ms: row::get(row, 15)?,
                })
            },
        )
    }
}

const REFRESH_SPEND: &str = "with ledger as (select r.id, r.cost_usd_micros as old_cost, coalesce(round(sum(c.usd) * 1000000), 0)::bigint as ledger_cost from spawn_automation_runs r left join spawn_cost_messages c on c.task_id = r.task_id where r.automation_id = $1 and r.task_id is not null and r.status in ('completed', 'failed', 'cancelled') group by r.id), upd as (update spawn_automation_runs r set cost_usd_micros = l.ledger_cost from ledger l where r.id = l.id and l.ledger_cost > 0 and l.ledger_cost <> l.old_cost returning l.old_cost, l.ledger_cost as new_cost), delta as (select coalesce(sum(new_cost - old_cost), 0)::bigint as d from upd) update spawn_automations a set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0) from delta where a.id = $1 returning a.spent_usd_micros";

fn refresh_automation_spend(
    tx: &mut postgres::Transaction<'_>,
    automation_id: i64,
) -> Result<i64, StoreError> {
    let row = tx
        .query_one(REFRESH_SPEND, &[&automation_id])
        .map_err(|e| backend(&e))?;
    row::get(&row, 0)
}

fn insert_admitted_run(
    tx: &mut postgres::Transaction<'_>,
    req: &AdmitRunRequest,
    mode: &RunDispatchMode,
    mission_id: i64,
    generation: i64,
    auth_epoch: i64,
    trigger_kind: &str,
) -> Result<(i64, Option<i64>), StoreError> {
    let (task_id, status, block_reason, billing, decision_needed, finished_at_ms, initial_cost) =
        match mode {
            RunDispatchMode::Blocked {
                reason,
                decision_needed,
            } => (
                None,
                RunStatus::Blocked.as_str(),
                Some(redact(reason)),
                "subscription".to_string(),
                decision_needed.as_deref().map(redact),
                Some(req.now_ms),
                0,
            ),
            RunDispatchMode::DispatchTask {
                worker_label,
                task_brief,
                billing,
                estimated_cost_usd_micros,
            } => {
                let safe_brief = redact(task_brief);
                let tid: i64 = tx
                    .query_one(
                        "select spawn_task_assign($1, 'ephemeral', $2, $3, 'default', \
                         true, false, 2, null, null, null, null, null)",
                        &[&mission_id, worker_label, &safe_brief],
                    )
                    .map_err(|error| backend(&error))?
                    .try_get(0)
                    .map_err(corrupt)?;
                (
                    Some(tid),
                    RunStatus::Running.as_str(),
                    None,
                    billing.clone(),
                    None,
                    None,
                    (*estimated_cost_usd_micros).max(0),
                )
            }
        };
    let run_id: i64 = tx
        .query_one(
            "insert into spawn_automation_runs ( \
                automation_id, mission_id, task_id, trigger_kind, dedup_key, slot_label, \
                event_source, event_id, generation, auth_epoch, status, block_reason, \
                cost_usd_micros, billing, outbound_state, decision_needed, \
                started_at_ms, finished_at_ms \
             ) values ( \
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $17, $13, \
                '{\"kind\":\"not_required\"}'::jsonb, $14, $15, $16 \
             ) returning id",
            &[
                &req.automation_id,
                &mission_id,
                &task_id,
                &trigger_kind,
                &req.dedup_key,
                &req.slot_label,
                &req.event_source,
                &req.event_id,
                &generation,
                &auth_epoch,
                &status,
                &block_reason,
                &billing,
                &decision_needed,
                &req.now_ms,
                &finished_at_ms,
                &initial_cost,
            ],
        )
        .map_err(|error| backend(&error))?
        .try_get(0)
        .map_err(corrupt)?;
    tx.execute(
        "update spawn_automations \
            set last_slot_ms = coalesce($2, last_slot_ms), \
                next_due_ms = coalesce($3, next_due_ms), \
                updated_at_ms = $4 \
          where id = $1",
        &[
            &req.automation_id,
            &req.new_last_slot_ms,
            &req.new_next_due_ms,
            &req.now_ms,
        ],
    )
    .map_err(|error| backend(&error))?;
    Ok((run_id, task_id))
}

fn find_duplicate_run(
    tx: &mut postgres::Transaction<'_>,
    req: &AdmitRunRequest,
) -> Result<Option<i64>, StoreError> {
    if let Some(hit) = tx
        .query_opt(
            "select id from spawn_automation_runs \
              where automation_id = $1 and dedup_key = $2",
            &[&req.automation_id, &req.dedup_key],
        )
        .map_err(|error| backend(&error))?
    {
        return Ok(Some(hit.try_get(0).map_err(corrupt)?));
    }
    if let (Some(src), Some(eid)) = (&req.event_source, &req.event_id)
        && let Some(hit) = tx
            .query_opt(
                "select id from spawn_automation_runs \
                  where automation_id = $1 and event_source = $2 and event_id = $3",
                &[&req.automation_id, src, eid],
            )
            .map_err(|error| backend(&error))?
    {
        return Ok(Some(hit.try_get(0).map_err(corrupt)?));
    }
    Ok(None)
}

fn cancel_inflight_runs(
    tx: &mut postgres::Transaction<'_>,
    automation_id: i64,
    reason: &str,
    now_ms: i64,
    landing_free: bool,
) -> Result<(), StoreError> {
    let rows = tx
        .query(
            "select id, task_id from spawn_automation_runs \
              where automation_id = $1 and status in ('queued', 'running') \
              order by id for update",
            &[&automation_id],
        )
        .map_err(|error| backend(&error))?;
    for row in rows {
        let run_id: i64 = row.try_get(0).map_err(corrupt)?;
        let task_id: Option<i64> = row.try_get(1).map_err(corrupt)?;
        tx.execute(
            "update spawn_automation_runs \
                set status = 'cancelled', block_reason = $2, finished_at_ms = $3, \
                    cost_usd_micros = 0 \
              where id = $1",
            &[&run_id, &reason, &now_ms],
        )
        .map_err(|error| backend(&error))?;
        if let Some(tid) = task_id
            && let Some(state) = tx
                .query_opt(
                    "select k.state from mission_tasks k join mission_missions m on m.id = k.mission_id \
                      where k.id = $1 and not exists (select 1 from spawn_remote_return_locks l where l.task_id = k.id) \
                        and (k.state in ('assigned', 'delivered', 'reported', 'revise') \
                             or (k.state = 'accepted' and m.gate is not null) or (k.state = 'landing' and $2))",
                    &[&tid, &landing_free],
                )
                .map_err(|error| backend(&error))?
                .map(|row| row::get::<String>(&row, 0))
                .transpose()?
        {
            let mut rec = json!({"type": "task.cancelled", "id": tid, "by": "owner"});
            if state == "landing" {
                rec["from_landing"] = json!(true);
                rec["reason"] = json!(reason);
            }
            tx.execute("select spawn_control_record($1)", &[&rec])
                .map_err(|error| backend(&error))?;
        }
    }
    Ok(())
}

fn decode_automation_row(row: &Row) -> Result<AutomationRecord, StoreError> {
    let misfire_raw: String = row::get(row, 8)?;
    let limits_val: Option<Value> = row::get(row, 12)?;
    let state_raw: String = row::get(row, 13)?;
    let state_reason: Option<String> = row::get(row, 14)?;
    let rounds_completed = u32::try_from(row::get::<i32>(row, 17)?).map_err(corrupt)?;
    let long_run_limits = match limits_val {
        Some(v) if !v.is_null() => Some(serde_json::from_value(v).map_err(corrupt)?),
        _ => None,
    };
    Ok(AutomationRecord {
        id: row::get(row, 0)?,
        mission_id: row::get(row, 1)?,
        project_boundary: row::get(row, 2)?,
        name: row::get(row, 3)?,
        brief: row::get(row, 4)?,
        trigger_spec: row::json(row, 6)?,
        timezone: row::get(row, 7)?,
        misfire_policy: MisfirePolicy::parse(&misfire_raw).map_err(corrupt)?,
        delivery_target: row::json(row, 9)?,
        paid_auth: row::json(row, 10)?,
        outbound_auth: row::json(row, 11)?,
        long_run_limits,
        state: decode_state(&state_raw, state_reason.unwrap_or_default())?,
        generation: row::get(row, 15)?,
        auth_epoch: row::get(row, 16)?,
        rounds_completed,
        spent_usd_micros: row::get(row, 18)?,
        started_at_ms: row::get(row, 19)?,
        last_slot_ms: row::get(row, 20)?,
        next_due_ms: row::get(row, 21)?,
        created_by: row::get(row, 22)?,
        created_at_ms: row::get(row, 23)?,
        updated_at_ms: row::get(row, 24)?,
    })
}

fn decode_state(raw: &str, reason: String) -> Result<AutomationState, StoreError> {
    match raw {
        "active" => Ok(AutomationState::Active {}),
        "paused" => Ok(AutomationState::Paused { reason }),
        "completed" => Ok(AutomationState::Completed { reason }),
        "stopped" => Ok(AutomationState::Stopped {
            stop_reason: match reason.as_str() {
                "max_rounds_reached" => StopReason::MaxRoundsReached {},
                "spend_cap_reached" => StopReason::SpendCapReached {},
                "wall_clock_limit_reached" => StopReason::WallClockLimitReached {},
                "project_boundary_changed" => StopReason::ProjectBoundaryChanged {},
                _ => StopReason::GoalSatisfied {},
            },
        }),
        "cancelled" => Ok(AutomationState::Cancelled { reason }),
        "auth_revoked" => Ok(AutomationState::AuthRevoked { reason }),
        other => Err(corrupt(format!("unknown automation state '{other}'"))),
    }
}

fn decode_run_row(row: &Row) -> Result<AutomationRunRecord, StoreError> {
    let status_raw: String = row::get(row, 11)?;
    Ok(AutomationRunRecord {
        id: row::get(row, 0)?,
        automation_id: row::get(row, 1)?,
        mission_id: row::get(row, 2)?,
        task_id: row::get(row, 3)?,
        trigger_kind: row::get(row, 4)?,
        dedup_key: row::get(row, 5)?,
        slot_label: row::get(row, 6)?,
        event_source: row::get(row, 7)?,
        event_id: row::get(row, 8)?,
        generation: row::get(row, 9)?,
        auth_epoch: row::get(row, 10)?,
        status: RunStatus::parse(&status_raw).map_err(corrupt)?,
        block_reason: row::get(row, 12)?,
        cost_usd_micros: row::get(row, 13)?,
        billing: row::get(row, 14)?,
        deliverable_ref: row::get(row, 15)?,
        outbound_state: row::json(row, 16)?,
        decision_needed: row::get(row, 17)?,
        started_at_ms: row::get(row, 18)?,
        finished_at_ms: row::get(row, 19)?,
    })
}
