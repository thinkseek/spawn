//! PostgreSQL persistence for authorized schedules, event triggers, and
//! long-running goals (`sql/automations.sql`, Issue #740).

use postgres::Row;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::automation::{
    AutomationState, DeliveryTarget, LongRunLimits, MisfirePolicy, MissionAvailability,
    OutboundAuth, OutboundState, PaidUsageAuth, ProjectBoundarySnapshot, RunStatus, StopReason,
    TimelineRunEntry, TriggerSpec,
};
use spawn_core::port::StoreError;
use spawn_core::redact::redact;

use crate::row::corrupt;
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

impl PostgresStore {
    /// Execute a checked `spawn_human_automation(op, payload)` mutation (works as
    /// `spawn_human` or owner; redacts free-text fields before SQL).
    pub fn human_automation(&self, op: &str, payload: &Value) -> Result<Value, StoreError> {
        let safe_payload = masked_strings(payload);
        let mut client = self.lock();
        let row = client
            .query_one(
                "select spawn_human_automation($1, $2)",
                &[&op, &safe_payload],
            )
            .map_err(|error| backend(&error))?;
        row.try_get::<_, Value>(0).map_err(corrupt)
    }

    /// The partial unique index allows at most one in-flight run per automation.
    /// Typed parameters avoid a separate prepare round trip even on first use.
    pub fn automation_tick(&self) -> Result<AutomationTick, StoreError> {
        let sql = format!(
            "select a.*, to_jsonb(r) as run, k.state as task_state
               from ({SELECT_AUTOMATIONS}) a
               left join spawn_automation_runs r on r.automation_id = a.id
                and r.status in ('queued', 'running')
               left join mission_tasks k on k.id = r.task_id
              order by a.id"
        );
        let rows = self
            .lock()
            .query_typed(&sql, &[(&None::<i64>, postgres::types::Type::INT8)])
            .map_err(|error| backend(&error))?;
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
        let mut client = self.lock();
        let rows = client
            .query(SELECT_AUTOMATIONS, &[&mission_id])
            .map_err(|error| backend(&error))?;
        rows.iter().map(decode_automation_row).collect()
    }

    /// List automation runs in chronological order, optionally filtered.
    pub fn list_automation_runs(
        &self,
        automation_id: Option<i64>,
        mission_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<AutomationRunRecord>, StoreError> {
        let bounded = limit.clamp(1, 2000);
        let mut client = self.lock();
        let rows = client
            .query(SELECT_RUNS, &[&automation_id, &mission_id, &bounded])
            .map_err(|error| backend(&error))?;
        rows.iter().map(decode_run_row).collect()
    }

    /// Read the earliest `next_due_ms` across active automations for wake-on-record.
    pub fn automation_next_due_ms(&self) -> Result<Option<i64>, StoreError> {
        let mut client = self.lock();
        let row = client
            .query_one(
                "select min(next_due_ms) from spawn_automations \
                  where state = 'active' and next_due_ms is not null",
                &[],
            )
            .map_err(|error| backend(&error))?;
        row.try_get(0).map_err(corrupt)
    }

    /// Read live project boundary and availability of `mission_id`.
    pub fn mission_boundary_snapshot(
        &self,
        mission_id: i64,
        expected_boundary: &str,
    ) -> Result<Option<ProjectBoundarySnapshot>, StoreError> {
        let mut client = self.lock();
        let Some(row) = client
            .query_opt(
                "select state, pause_event is not null, halted is not null, \
                        spawn_mission_project_boundary(id) \
                   from mission_missions where id = $1",
                &[&mission_id],
            )
            .map_err(|error| backend(&error))?
        else {
            return Ok(None);
        };
        let mission_state: String = row.try_get(0).map_err(corrupt)?;
        let paused: bool = row.try_get(1).map_err(corrupt)?;
        let halted: bool = row.try_get(2).map_err(corrupt)?;
        let live_boundary: String = row.try_get(3).map_err(corrupt)?;
        let mission_availability = if paused {
            MissionAvailability::Paused
        } else if halted {
            MissionAvailability::Halted
        } else {
            MissionAvailability::Runnable
        };
        Ok(Some(ProjectBoundarySnapshot {
            expected_boundary: expected_boundary.to_string(),
            live_boundary,
            mission_state,
            mission_availability,
        }))
    }

    /// Atomically admit one automation run under `L0 shared -> L2 mission lock ->
    /// spawn_automations FOR UPDATE`, guaranteeing deduplication and zero ghost tasks.
    pub fn admit_automation_run(
        &self,
        req: &AdmitRunRequest,
    ) -> Result<AdmitRunOutcome, StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        tx.batch_execute("select spawn_lock_migrate_shared()")
            .map_err(|error| backend(&error))?;

        let Some(meta) = tx
            .query_opt(
                "select mission_id from spawn_automations where id = $1",
                &[&req.automation_id],
            )
            .map_err(|error| backend(&error))?
        else {
            return Ok(AdmitRunOutcome::StaleOrInactive {
                state: "missing".to_string(),
                generation: 0,
            });
        };
        let mission_id: i64 = meta.try_get(0).map_err(corrupt)?;
        tx.execute(
            "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
            &[&mission_id],
        )
        .map_err(|error| backend(&error))?;

        let row = tx
            .query_one(
                "select state, generation, auth_epoch, trigger_kind \
                   from spawn_automations where id = $1 for update",
                &[&req.automation_id],
            )
            .map_err(|error| backend(&error))?;
        let state: String = row.try_get(0).map_err(corrupt)?;
        let generation: i64 = row.try_get(1).map_err(corrupt)?;
        let auth_epoch: i64 = row.try_get(2).map_err(corrupt)?;
        let trigger_kind: String = row.try_get(3).map_err(corrupt)?;

        if state != "active"
            || generation != req.expected_generation
            || auth_epoch != req.expected_auth_epoch
        {
            return Ok(AdmitRunOutcome::StaleOrInactive { state, generation });
        }

        if let Some(existing) = find_duplicate_run(&mut tx, req)? {
            return Ok(AdmitRunOutcome::Duplicate {
                existing_run_id: existing,
            });
        }

        if let Some(inflight) = tx
            .query_opt(
                "select id from spawn_automation_runs \
                  where automation_id = $1 and status in ('queued', 'running') limit 1",
                &[&req.automation_id],
            )
            .map_err(|error| backend(&error))?
        {
            return Ok(AdmitRunOutcome::AlreadyInFlight {
                run_id: inflight.try_get(0).map_err(corrupt)?,
            });
        }

        let (run_id, task_id) = insert_admitted_run(
            &mut tx,
            req,
            mission_id,
            generation,
            auth_epoch,
            &trigger_kind,
        )?;
        tx.commit().map_err(|error| backend(&error))?;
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
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        tx.batch_execute("select spawn_lock_migrate_shared()")
            .map_err(|error| backend(&error))?;
        let Some(row) = tx
            .query_opt(
                "select mission_id from spawn_automations where id = $1",
                &[&automation_id],
            )
            .map_err(|error| backend(&error))?
        else {
            return Ok(false);
        };
        let mission_id: i64 = row.try_get(0).map_err(corrupt)?;
        tx.execute(
            "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
            &[&mission_id],
        )
        .map_err(|error| backend(&error))?;
        let changed = tx
            .execute(
                "update spawn_automations \
                    set last_slot_ms = greatest(coalesce(last_slot_ms, $2), $2), \
                        next_due_ms = $3, \
                        updated_at_ms = $4 \
                  where id = $1 and state = 'active' and generation = $5",
                &[
                    &automation_id,
                    &last_slot_ms,
                    &next_due_ms,
                    &now_ms,
                    &expected_generation,
                ],
            )
            .map_err(|error| backend(&error))?;
        tx.commit().map_err(|error| backend(&error))?;
        Ok(changed == 1)
    }

    /// Stop an active automation due to a guardrail limit (`max_rounds`,
    /// `spend_cap`, `wall_clock`, or `project_boundary_changed`), cancelling
    /// any in-flight run/task cleanly.
    pub fn stop_automation_guardrail(
        &self,
        automation_id: i64,
        expected_generation: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let safe_reason = redact(reason);
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        tx.batch_execute("select spawn_lock_migrate_shared()")
            .map_err(|error| backend(&error))?;
        let Some(row) = tx
            .query_opt(
                "select mission_id from spawn_automations where id = $1",
                &[&automation_id],
            )
            .map_err(|error| backend(&error))?
        else {
            return Ok(false);
        };
        let mission_id: i64 = row.try_get(0).map_err(corrupt)?;
        tx.execute(
            "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
            &[&mission_id],
        )
        .map_err(|error| backend(&error))?;
        let changed = tx
            .execute(
                "update spawn_automations \
                    set state = 'stopped', \
                        state_reason = $2, \
                        generation = generation + 1, \
                        next_due_ms = null, \
                        updated_at_ms = $3 \
                  where id = $1 and state = 'active' and generation = $4",
                &[&automation_id, &safe_reason, &now_ms, &expected_generation],
            )
            .map_err(|error| backend(&error))?;
        if changed == 0 {
            return Ok(false);
        }
        cancel_inflight_runs(&mut tx, automation_id, &safe_reason, now_ms)?;
        tx.commit().map_err(|error| backend(&error))?;
        Ok(true)
    }

    /// Finalize an automation run, updating spend/rounds and outbound state.
    pub fn complete_automation_run(&self, req: &CompleteRunRequest) -> Result<(), StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        tx.batch_execute("select spawn_lock_migrate_shared()")
            .map_err(|error| backend(&error))?;
        let row = tx
            .query_one(
                "select automation_id, mission_id, status \
                   from spawn_automation_runs where id = $1",
                &[&req.run_id],
            )
            .map_err(|error| backend(&error))?;
        let automation_id: i64 = row.try_get(0).map_err(corrupt)?;
        let mission_id: i64 = row.try_get(1).map_err(corrupt)?;
        tx.execute(
            "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
            &[&mission_id],
        )
        .map_err(|error| backend(&error))?;

        let locked = tx
            .query_one(
                "select status from spawn_automation_runs where id = $1 for update",
                &[&req.run_id],
            )
            .map_err(|error| backend(&error))?;
        let current_status: String = locked.try_get(0).map_err(corrupt)?;
        if !matches!(current_status.as_str(), "queued" | "running") {
            return Ok(());
        }

        let outbound_json = serde_json::to_value(&req.outbound_state).map_err(corrupt)?;
        let safe_ref = req.deliverable_ref.as_deref().map(redact);
        let safe_decision = req.decision_needed.as_deref().map(redact);
        let cost = req.cost_usd_micros.max(0);

        tx.execute(
            "update spawn_automation_runs \
                set status = $2, \
                    cost_usd_micros = $3, \
                    deliverable_ref = $4, \
                    outbound_state = $5, \
                    decision_needed = $6, \
                    finished_at_ms = $7 \
              where id = $1",
            &[
                &req.run_id,
                &req.status.as_str(),
                &cost,
                &safe_ref,
                &outbound_json,
                &safe_decision,
                &req.finished_at_ms,
            ],
        )
        .map_err(|error| backend(&error))?;

        let round_inc: i32 = i32::from(req.status == RunStatus::Completed);
        tx.execute(
            "update spawn_automations \
                set rounds_completed = rounds_completed + $2, \
                    spent_usd_micros = spent_usd_micros + $3, \
                    updated_at_ms = $4 \
              where id = $1",
            &[&automation_id, &round_inc, &cost, &req.finished_at_ms],
        )
        .map_err(|error| backend(&error))?;

        tx.commit().map_err(|error| backend(&error))?;
        Ok(())
    }

    /// Update a run's `outbound_state` and optional `decision_needed` only if
    /// the automation's `auth_epoch` has not changed since the caller checked.
    pub fn update_run_outbound_state(
        &self,
        run_id: i64,
        expected_auth_epoch: i64,
        outbound_state: &OutboundState,
        decision_needed: Option<&str>,
    ) -> Result<bool, StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        tx.batch_execute("select spawn_lock_migrate_shared()")
            .map_err(|error| backend(&error))?;
        let Some(row) = tx
            .query_opt(
                "select automation_id, mission_id from spawn_automation_runs where id = $1",
                &[&run_id],
            )
            .map_err(|error| backend(&error))?
        else {
            return Ok(false);
        };
        let automation_id: i64 = row.try_get(0).map_err(corrupt)?;
        let mission_id: i64 = row.try_get(1).map_err(corrupt)?;
        tx.execute(
            "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key($1))",
            &[&mission_id],
        )
        .map_err(|error| backend(&error))?;

        let epoch: i64 = tx
            .query_one(
                "select auth_epoch from spawn_automations where id = $1 for update",
                &[&automation_id],
            )
            .map_err(|error| backend(&error))?
            .try_get(0)
            .map_err(corrupt)?;
        if epoch != expected_auth_epoch {
            return Ok(false);
        }

        let outbound_json = serde_json::to_value(outbound_state).map_err(corrupt)?;
        let safe_decision = decision_needed.map(redact);
        tx.execute(
            "update spawn_automation_runs \
                set outbound_state = $2, \
                    decision_needed = $3 \
              where id = $1",
            &[&run_id, &outbound_json, &safe_decision],
        )
        .map_err(|error| backend(&error))?;
        tx.commit().map_err(|error| backend(&error))?;
        Ok(true)
    }

    /// Build chronological [`TimelineRunEntry`] records joined with automation names.
    pub fn list_automation_timeline(
        &self,
        automation_id: Option<i64>,
        mission_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<TimelineRunEntry>, StoreError> {
        let bounded = limit.clamp(1, 2000);
        let mut client = self.lock();
        let rows = client
            .query(
                "select r.id, r.automation_id, a.name, r.mission_id, r.task_id, \
                        r.trigger_kind, r.dedup_key, r.slot_label, r.status, \
                        r.cost_usd_micros, r.billing, r.deliverable_ref, \
                        r.outbound_state, r.decision_needed, r.started_at_ms, r.finished_at_ms \
                   from spawn_automation_runs r \
                   join spawn_automations a on a.id = r.automation_id \
                  where ($1::bigint is null or r.automation_id = $1) \
                    and ($2::bigint is null or r.mission_id = $2) \
                  order by r.started_at_ms asc, r.id asc \
                  limit $3",
                &[&automation_id, &mission_id, &bounded],
            )
            .map_err(|error| backend(&error))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let status_raw: String = row.try_get(8).map_err(corrupt)?;
            let outbound_val: Value = row.try_get(12).map_err(corrupt)?;
            out.push(TimelineRunEntry {
                run_id: row.try_get(0).map_err(corrupt)?,
                automation_id: row.try_get(1).map_err(corrupt)?,
                automation_name: row.try_get(2).map_err(corrupt)?,
                mission_id: row.try_get(3).map_err(corrupt)?,
                task_id: row.try_get(4).map_err(corrupt)?,
                trigger_kind: row.try_get(5).map_err(corrupt)?,
                dedup_key: row.try_get(6).map_err(corrupt)?,
                slot_label: row.try_get(7).map_err(corrupt)?,
                status: RunStatus::parse(&status_raw).map_err(corrupt)?,
                cost_usd_micros: row.try_get(9).map_err(corrupt)?,
                billing: row.try_get(10).map_err(corrupt)?,
                deliverable_ref: row.try_get(11).map_err(corrupt)?,
                outbound_state: serde_json::from_value(outbound_val).map_err(corrupt)?,
                decision_needed: row.try_get(13).map_err(corrupt)?,
                started_at_ms: row.try_get(14).map_err(corrupt)?,
                finished_at_ms: row.try_get(15).map_err(corrupt)?,
            });
        }
        Ok(out)
    }

    /// Reconcile linked task terminal states (`accepted`, `landed`, `reported`,
    /// `cancelled`) back into running `spawn_automation_runs`.
    pub fn running_runs_with_task_state(
        &self,
    ) -> Result<Vec<(AutomationRunRecord, Option<String>)>, StoreError> {
        let mut client = self.lock();
        let rows = client
            .query(
                "select r.id, r.automation_id, r.mission_id, r.task_id, r.trigger_kind, \
                        r.dedup_key, r.slot_label, r.event_source, r.event_id, r.generation, \
                        r.auth_epoch, r.status, r.block_reason, r.cost_usd_micros, r.billing, \
                        r.deliverable_ref, r.outbound_state, r.decision_needed, \
                        r.started_at_ms, r.finished_at_ms, k.state \
                   from spawn_automation_runs r \
                   left join mission_tasks k on k.id = r.task_id \
                  where r.status in ('queued', 'running') \
                  order by r.id asc",
                &[],
            )
            .map_err(|error| backend(&error))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let run = decode_run_row(row)?;
            let task_state: Option<String> = row.try_get(20).map_err(corrupt)?;
            out.push((run, task_state));
        }
        Ok(out)
    }
}

fn insert_admitted_run(
    tx: &mut postgres::Transaction<'_>,
    req: &AdmitRunRequest,
    mission_id: i64,
    generation: i64,
    auth_epoch: i64,
    trigger_kind: &str,
) -> Result<(i64, Option<i64>), StoreError> {
    let (task_id, status, block_reason, billing, decision_needed, finished_at_ms) = match &req.mode
    {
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
        ),
        RunDispatchMode::DispatchTask {
            worker_label,
            task_brief,
            billing,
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
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 0, $13, \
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
                  where event_source = $1 and event_id = $2",
                &[src, eid],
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
                set status = 'cancelled', block_reason = $2, finished_at_ms = $3 \
              where id = $1",
            &[&run_id, &reason, &now_ms],
        )
        .map_err(|error| backend(&error))?;
        if let Some(tid) = task_id {
            let open: bool = tx
                .query_one(
                    "select exists( \
                        select 1 from mission_tasks k \
                         where k.id = $1 \
                           and k.state in ('assigned', 'delivered', 'reported', 'revise') \
                           and not exists (select 1 from spawn_remote_return_locks l where l.task_id = k.id) \
                     )",
                    &[&tid],
                )
                .map_err(|error| backend(&error))?
                .try_get(0)
                .map_err(corrupt)?;
            if open {
                let rec = json!({"type": "task.cancelled", "id": tid, "by": "owner"});
                tx.execute("select spawn_control_record($1)", &[&rec])
                    .map_err(|error| backend(&error))?;
            }
        }
    }
    Ok(())
}

fn decode_automation_row(row: &Row) -> Result<AutomationRecord, StoreError> {
    let trigger_val: Value = row.try_get(6).map_err(corrupt)?;
    let misfire_raw: String = row.try_get(8).map_err(corrupt)?;
    let delivery_val: Value = row.try_get(9).map_err(corrupt)?;
    let paid_val: Value = row.try_get(10).map_err(corrupt)?;
    let outbound_val: Value = row.try_get(11).map_err(corrupt)?;
    let limits_val: Option<Value> = row.try_get(12).map_err(corrupt)?;
    let state_raw: String = row.try_get(13).map_err(corrupt)?;
    let state_reason: Option<String> = row.try_get(14).map_err(corrupt)?;
    let rounds_i32: i32 = row.try_get(17).map_err(corrupt)?;
    let rounds_completed = u32::try_from(rounds_i32).map_err(corrupt)?;

    let state = decode_state(&state_raw, state_reason.unwrap_or_default())?;
    let long_run_limits = match limits_val {
        Some(v) if !v.is_null() => Some(serde_json::from_value(v).map_err(corrupt)?),
        _ => None,
    };
    Ok(AutomationRecord {
        id: row.try_get(0).map_err(corrupt)?,
        mission_id: row.try_get(1).map_err(corrupt)?,
        project_boundary: row.try_get(2).map_err(corrupt)?,
        name: row.try_get(3).map_err(corrupt)?,
        brief: row.try_get(4).map_err(corrupt)?,
        trigger_spec: serde_json::from_value(trigger_val).map_err(corrupt)?,
        timezone: row.try_get(7).map_err(corrupt)?,
        misfire_policy: MisfirePolicy::parse(&misfire_raw).map_err(corrupt)?,
        delivery_target: serde_json::from_value(delivery_val).map_err(corrupt)?,
        paid_auth: serde_json::from_value(paid_val).map_err(corrupt)?,
        outbound_auth: serde_json::from_value(outbound_val).map_err(corrupt)?,
        long_run_limits,
        state,
        generation: row.try_get(15).map_err(corrupt)?,
        auth_epoch: row.try_get(16).map_err(corrupt)?,
        rounds_completed,
        spent_usd_micros: row.try_get(18).map_err(corrupt)?,
        started_at_ms: row.try_get(19).map_err(corrupt)?,
        last_slot_ms: row.try_get(20).map_err(corrupt)?,
        next_due_ms: row.try_get(21).map_err(corrupt)?,
        created_by: row.try_get(22).map_err(corrupt)?,
        created_at_ms: row.try_get(23).map_err(corrupt)?,
        updated_at_ms: row.try_get(24).map_err(corrupt)?,
    })
}

fn decode_state(raw: &str, reason: String) -> Result<AutomationState, StoreError> {
    match raw {
        "active" => Ok(AutomationState::Active {}),
        "paused" => Ok(AutomationState::Paused { reason }),
        "completed" => Ok(AutomationState::Completed { reason }),
        "stopped" => {
            let stop_reason = match reason.as_str() {
                "max_rounds_reached" => StopReason::MaxRoundsReached {},
                "spend_cap_reached" => StopReason::SpendCapReached {},
                "wall_clock_limit_reached" => StopReason::WallClockLimitReached {},
                "project_boundary_changed" => StopReason::ProjectBoundaryChanged {},
                _ => StopReason::GoalSatisfied {},
            };
            Ok(AutomationState::Stopped { stop_reason })
        }
        "cancelled" => Ok(AutomationState::Cancelled { reason }),
        "auth_revoked" => Ok(AutomationState::AuthRevoked { reason }),
        other => Err(corrupt(format!("unknown automation state '{other}'"))),
    }
}

fn decode_run_row(row: &Row) -> Result<AutomationRunRecord, StoreError> {
    let status_raw: String = row.try_get(11).map_err(corrupt)?;
    let outbound_val: Value = row.try_get(16).map_err(corrupt)?;
    Ok(AutomationRunRecord {
        id: row.try_get(0).map_err(corrupt)?,
        automation_id: row.try_get(1).map_err(corrupt)?,
        mission_id: row.try_get(2).map_err(corrupt)?,
        task_id: row.try_get(3).map_err(corrupt)?,
        trigger_kind: row.try_get(4).map_err(corrupt)?,
        dedup_key: row.try_get(5).map_err(corrupt)?,
        slot_label: row.try_get(6).map_err(corrupt)?,
        event_source: row.try_get(7).map_err(corrupt)?,
        event_id: row.try_get(8).map_err(corrupt)?,
        generation: row.try_get(9).map_err(corrupt)?,
        auth_epoch: row.try_get(10).map_err(corrupt)?,
        status: RunStatus::parse(&status_raw).map_err(corrupt)?,
        block_reason: row.try_get(12).map_err(corrupt)?,
        cost_usd_micros: row.try_get(13).map_err(corrupt)?,
        billing: row.try_get(14).map_err(corrupt)?,
        deliverable_ref: row.try_get(15).map_err(corrupt)?,
        outbound_state: serde_json::from_value(outbound_val).map_err(corrupt)?,
        decision_needed: row.try_get(17).map_err(corrupt)?,
        started_at_ms: row.try_get(18).map_err(corrupt)?,
        finished_at_ms: row.try_get(19).map_err(corrupt)?,
    })
}
