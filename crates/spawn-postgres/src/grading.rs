//! Agent grading's store (docs/agent-grading.md): the grading catalog
//! (`grading_presets`, the fold of the control session's
//! `grading.recorded` events), the facts routing and calibration decide
//! on, and the records they make.
//!
//! The rules themselves are `spawn_core::grading`'s, pure; this module
//! reads what they need and records what they decide, through the checked
//! SQL functions (`spawn_grading_record`, `spawn_task_assign`,
//! `spawn_task_reroute`), which validate against the tables under the
//! append lock.

use serde::Serialize;
use serde_json::Value;
use spawn_core::event::ModelProfile;
use spawn_core::grading::{
    AgentTaskVerdict, AttemptFailureKind, CALIBRATION_WINDOW, ExecutionProfile, FrictionIncident,
    GradedPreset, PresetActivity, PresetState, Pv5SampleSummary, SkillGrade, TaskDifficulty,
    TaskOutcomeSample,
};
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Every graded preset, by id.
const CATALOG: &str = "select preset_id, engine_label, model_label, model_profile, cost_rank,
                              state, onboarded_grade, calibrated_grade, locked_grade,
                              window_start_ms, created_at_ms, updated_at_ms, last_event,
                              execution_profile, cooling_until_ms
                         from grading_presets order by preset_id";

/// When each preset last had a task first assigned to it, by difficulty:
/// the facts the anti-starvation re-probe reads
/// (`spawn_core::grading::reprobe_due`). Grouped on the leading columns of
/// `mission_tasks_first_preset` (`first_preset_id`, `difficulty`), whose
/// rows it reads for `created_at_ms`, which that index does not hold (it
/// holds `updated_at_ms`, calibration's order).
const ACTIVITY: &str = "select first_preset_id, difficulty, max(created_at_ms)
                          from mission_tasks
                         where first_preset_id is not null
                         group by first_preset_id, difficulty
                         order by first_preset_id, difficulty";

/// Aggregated closed outcomes inside each preset's active calibration window
/// for PV5 28-day window observability (`spawn grade status --json` and
/// `GET /api/grading`), using the exact deduplicated closing semantics of
/// `OUTCOMES`.
const PV5_SAMPLES: &str = r"
select k.first_preset_id,
       k.difficulty,
       count(*)::bigint as total,
       count(*) filter (where k.state in ('landed', 'accepted')
                          and k.quality_rejections = 0)::bigint as first_pass,
       min(k.created_at_ms) as earliest_at_ms,
       max(k.updated_at_ms) as latest_at_ms
  from mission_tasks k
  join grading_presets gp on gp.preset_id = k.first_preset_id
 where k.first_preset_id is not null
   and k.created_at_ms >= gp.window_start_ms
   and (k.state in ('landed', 'accepted')
        or (k.state = 'cancelled' and k.quality_rejections > 0
            and not exists (select 1 from mission_tasks s
                             where s.reissue_of = k.id
                                or s.reassign_of = k.id
                                or (s.continues = k.id
                                    and s.first_preset_id = k.first_preset_id))))
   and not spawn_cost_task_conflict(k.id)
 group by k.first_preset_id, k.difficulty
 order by k.first_preset_id, k.difficulty";

/// A preset's calibration window: the tasks first assigned to preset `$1`
/// (`first_preset_id`, which a rework reroute never moves: a task counts
/// for the preset it was assigned to, never the stronger one that took its
/// rework) at difficulty `$2`, assigned since `$3` (its window start),
/// closed, newest first, at most [`CALIBRATION_WINDOW`] (`$4`), through
/// `mission_tasks_first_preset`.
///
/// Closed: landed or accepted; or cancelled after at least one quality
/// rejection, unless a re-issue or reassign carried its work (and its
/// rejections) on to a successor, which counts instead, or a budget
/// overrun's continuation (`continues`) carried its grading on: the
/// continuation names the same first preset (`spawn_objective_assign`
/// carries `first_preset_id` and `quality_rejections`) and counts
/// instead, so the one piece of work is one sample. A continuation that
/// carried nothing (no first preset, the catalog had nothing to take its
/// rework) leaves the overrun counted. A cancel with no
/// quality rejection (a re-issue, a reassign, over budget, aborted, its
/// mission closed, its resident retired, a person's clean cancel) says
/// nothing of the preset and is left out. First pass: landed or accepted
/// with no quality rejection; a gate's `conflict` or `incompatible` is no
/// quality rejection.
const OUTCOMES: &str = r"
select k.id, (k.state in ('landed', 'accepted') and k.quality_rejections = 0) as first_pass,
       k.quality_rejections
  from mission_tasks k
 where k.first_preset_id = $1
   and k.difficulty = $2
   and k.created_at_ms >= $3
   and (k.state in ('landed', 'accepted')
        or (k.state = 'cancelled' and k.quality_rejections > 0
            and not exists (select 1 from mission_tasks s
                             where s.reissue_of = k.id or s.reassign_of = k.id
                                or (s.continues = k.id
                                    and s.first_preset_id = k.first_preset_id))))
   and not spawn_cost_task_conflict(k.id)
 order by k.updated_at_ms desc, k.id desc
 limit $4";

/// The system friction the record holds (`FRICTIONS`): every recorded
/// `task.gated` verdict and every review that refused a handoff before
/// judging the work (`quality: false`, its `refusal_kind` naming the draft
/// alone or a safety classifier's trip). Which of them is a friction, and of
/// what bucket, is [`AttemptFailureKind`]'s rule, not this read's. Each
/// row's `judged` is [`JUDGED_TASKS`]'s own predicate over the same `$1`
/// window, so an unjudged task can never count toward the tax.
const FRICTIONS: &str = r"
select (x.r ->> 'id')::bigint as task,
       x.r ->> 'type' as source,
       x.r ->> 'verdict' as verdict,
       (x.r ->> 'quality')::boolean as quality,
       x.r ->> 'refusal_kind' as refusal_kind,
       case when jsonb_typeof(x.r -> 'gate_ms') = 'number'
            then (x.r ->> 'gate_ms')::bigint else 0 end as wasted_ms,
       coalesce(k.created_at_ms >= $1
                and (k.state in ('landed', 'accepted')
                     or (k.state = 'cancelled' and k.quality_rejections > 0)),
                false) as judged
  from spawn_events e
 cross join lateral (select e.kind -> 'detail' -> 'record' as r offset 0) x
  left join mission_tasks k
         on k.id = (case when (x.r ->> 'id') ~ '^[0-9]+$'
                         then (x.r ->> 'id')::bigint end)
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.recorded_at_ms >= $1
   and x.r ->> 'type' in ('task.gated', 'task.reviewed')
   and (x.r ->> 'id') ~ '^[0-9]+$'
   and (x.r ->> 'type' = 'task.gated' or x.r -> 'quality' = 'false'::jsonb)
 order by e.session_seq";

/// How many tasks the record judged at or after `$1`: closed landed or
/// accepted, or cancelled after at least one quality rejection, created in
/// the window. The system-friction tax is measured against this set, so an
/// infrastructure-only cancellation never dilutes it, and the denominator is
/// the same window [`FRICTIONS`] marks `judged` by (`OUTCOMES` reads a
/// preset's window by the same rule, plus its preset and difficulty).
const JUDGED_TASKS: &str = "
select count(*)::bigint
  from mission_tasks
 where created_at_ms >= $1
   and (state in ('landed', 'accepted')
        or (state = 'cancelled' and quality_rejections > 0))";

/// One task's system friction, as [`FRICTIONS`] gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskFriction {
    /// The task it hit.
    pub task_id: i64,
    /// The friction, with what it wasted.
    pub incident: FrictionIncident,
    /// Whether the record judged that task's work (`JUDGED_TASKS`'s rule):
    /// an unjudged task never counts toward the tax.
    pub judged: bool,
}

/// A task's verdict on its work from what its own row says.
fn agent_verdict(first_pass: bool, rejections: i32) -> AgentTaskVerdict {
    if rejections > 0 {
        AgentTaskVerdict::Reworked {
            quality_rejections: u32::try_from(rejections).unwrap_or(u32::MAX),
        }
    } else if first_pass {
        AgentTaskVerdict::FirstPass {}
    } else {
        AgentTaskVerdict::Unjudged {}
    }
}

/// What a rework reroute reads of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoutedTask {
    /// Task id in `mission_tasks`.
    pub task: i64,
    /// Current lifecycle state (`assigned`, `delivered`, `revise`, etc.).
    pub state: String,
    /// Number of revisions already completed on this task.
    pub revisions: i32,
    /// Sends-back for quality (a review's `revise`, a gate's `rejected`).
    pub quality_rejections: i32,
    /// Difficulty assigned for the current routing step.
    pub difficulty: TaskDifficulty,
    /// Preset id currently assigned to this task, if graded.
    pub preset_id: Option<String>,
    /// Initial preset id recorded when the task chain first started.
    pub first_preset_id: Option<String>,
    /// Model profile string stored on the task row.
    pub model: String,
}

fn grade(rank: Option<i16>) -> Result<Option<SkillGrade>, StoreError> {
    rank.map(|rank| {
        SkillGrade::from_rank(i64::from(rank))
            .ok_or_else(|| StoreError::Backend(format!("a stored grade of {rank}")))
    })
    .transpose()
}

fn preset(row: &postgres::Row) -> Result<GradedPreset, StoreError> {
    let model: String = row.get("model_profile");
    let state: String = row.get("state");
    let cost_rank: i32 = row.get("cost_rank");
    let execution_profile: Option<String> = row.get("execution_profile");
    Ok(GradedPreset {
        preset_id: row.get("preset_id"),
        engine_label: row.get("engine_label"),
        model_label: row.get("model_label"),
        model_profile: ModelProfile::parse(&model)
            .ok_or_else(|| StoreError::Backend(format!("a stored model profile {model}")))?,
        execution_profile: execution_profile
            .map(|name| {
                ExecutionProfile::parse(&name).ok_or_else(|| {
                    StoreError::Backend(format!("a stored execution profile {name}"))
                })
            })
            .transpose()?,
        cost_rank: u32::try_from(cost_rank)
            .map_err(|_| StoreError::Backend(format!("a stored cost rank {cost_rank}")))?,
        state: PresetState::parse(&state)
            .ok_or_else(|| StoreError::Backend(format!("a stored preset state {state}")))?,
        onboarded_grade: grade(row.get("onboarded_grade"))?,
        calibrated_grade: grade(row.get("calibrated_grade"))?,
        locked_grade: grade(row.get("locked_grade"))?,
        window_start_ms: row.get("window_start_ms"),
        created_at_ms: row.get("created_at_ms"),
        updated_at_ms: row.get("updated_at_ms"),
        last_event: row.get("last_event"),
        cooling_until_ms: row.get("cooling_until_ms"),
    })
}

impl PostgresStore {
    /// The whole grading catalog, by preset id.
    pub fn grading_catalog(&self) -> Result<Vec<GradedPreset>, StoreError> {
        self.query(CATALOG, &[])?.iter().map(preset).collect()
    }

    /// Record one grading change (`spawn_grading_record`, owner only): a
    /// `preset.*` record, checked against the catalog and appended as one
    /// `grading.recorded` event of the control session, folded into
    /// `grading_presets` in the same transaction. Its free text is masked
    /// first. Returns the event id.
    pub fn grading_record(&self, record: &Value) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select spawn_grading_record($1)",
                &[&crate::control_mask::masked(record)],
            )?
            .get(0))
    }

    /// Rebuild `grading_presets` from its log (`spawn_grading_refold`).
    pub fn grading_refold(&self) -> Result<(), StoreError> {
        self.execute("select spawn_grading_refold()", &[])?;
        Ok(())
    }

    /// Cool preset `preset` until `until_ms` (`None`: clear its cooldown),
    /// recording `reason` as a `preset.cooling` event of the grading log
    /// (`spawn_grading_cool`): the integrator's and the supervisor's quota
    /// fallback, kept by a refold. Returns the event id.
    pub fn grading_cool(
        &self,
        preset: &str,
        until_ms: Option<i64>,
        reason: &str,
    ) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select spawn_grading_cool($1, $2, $3)",
                &[&preset, &until_ms, &crate::missions::masked(reason)],
            )?
            .get(0))
    }

    /// Degrade delivered task `task` from preset `from` onto `preset`
    /// (`spawn_task_degrade`): cool `from` until `cooling_until_ms`, reroute
    /// the task onto `preset`'s model, engine and model label, and reset it
    /// for a fresh remote dispatch, in one transaction. Returns the record.
    pub fn task_degrade(
        &self,
        task: i64,
        preset: &str,
        from: &str,
        cooling_until_ms: i64,
        reason: &str,
    ) -> Result<Value, StoreError> {
        self.query_json(
            "select spawn_task_degrade($1, $2, $3, $4, $5)",
            &[
                &task,
                &preset,
                &from,
                &cooling_until_ms,
                &crate::missions::masked(reason),
            ],
        )
    }

    /// `preset`'s calibration window (`OUTCOMES`): its closed tasks at
    /// `difficulty` assigned at or after `since_ms`, newest first, each
    /// with the verdict its own quality rejections say.
    pub fn grading_outcomes(
        &self,
        preset: &str,
        difficulty: TaskDifficulty,
        since_ms: i64,
    ) -> Result<Vec<TaskOutcomeSample>, StoreError> {
        let window = i64::try_from(CALIBRATION_WINDOW).unwrap_or(i64::MAX);
        Ok(self
            .query(OUTCOMES, &[&preset, &difficulty.rank(), &since_ms, &window])?
            .iter()
            .map(|row| {
                let first_pass: bool = row.get(1);
                let rejections: i32 = row.get(2);
                TaskOutcomeSample {
                    task_id: row.get(0),
                    verdict: agent_verdict(first_pass, rejections),
                }
            })
            .collect())
    }

    /// The system friction the record holds at or after `since_ms`
    /// (`FRICTIONS`): every incident, with the task it hit and what it
    /// wasted. Classified by `spawn_core::grading`, so the two books are
    /// split by one rule wherever they are read.
    pub fn grading_frictions(&self, since_ms: i64) -> Result<Vec<TaskFriction>, StoreError> {
        Ok(self
            .query(FRICTIONS, &[&since_ms])?
            .iter()
            .filter_map(|row| {
                let source: String = row.get("source");
                let verdict: Option<String> = row.get("verdict");
                let quality: Option<bool> = row.get("quality");
                let refusal_kind: Option<String> = row.get("refusal_kind");
                let failure = match source.as_str() {
                    "task.gated" => verdict
                        .as_deref()
                        .and_then(AttemptFailureKind::of_gate_verdict_name),
                    "task.reviewed" => quality.and_then(|quality| {
                        AttemptFailureKind::of_review(false, Some(quality), refusal_kind.as_deref())
                    }),
                    _ => None,
                };
                match failure {
                    Some(AttemptFailureKind::SystemFriction { bucket }) => {
                        let wasted_ms: i64 = row.get("wasted_ms");
                        Some(TaskFriction {
                            task_id: row.get("task"),
                            incident: FrictionIncident {
                                bucket,
                                wasted_secs: u64::try_from(wasted_ms.div_euclid(1000)).unwrap_or(0),
                            },
                            judged: row.get("judged"),
                        })
                    }
                    // A quality rejection is the agent's book, not this
                    // read's; a verdict that attributes nothing has none.
                    Some(AttemptFailureKind::AgentQuality {}) | None => None,
                }
            })
            .collect())
    }

    /// How many tasks the record judged at or after `since_ms`
    /// (`JUDGED_TASKS`): closed landed or accepted, or cancelled after a
    /// quality rejection, created in that window. The system-friction tax's
    /// denominator, the same window [`Self::grading_frictions`] marks
    /// `judged` by, so no friction can count against a task this set omits.
    pub fn grading_judged_tasks(&self, since_ms: i64) -> Result<u64, StoreError> {
        let judged: i64 = self.query_one(JUDGED_TASKS, &[&since_ms])?.get(0);
        Ok(u64::try_from(judged).unwrap_or(u64::MAX))
    }

    /// What a rework reroute reads of `task`, or none for no such task.
    pub fn routed_task(&self, task: i64) -> Result<Option<RoutedTask>, StoreError> {
        self.query_opt(
            "select state, revisions, quality_rejections, difficulty, preset_id,
                    first_preset_id, model
               from mission_tasks where id = $1",
            &[&task],
        )?
        .map(|row| {
            let rank: i16 = row.get("difficulty");
            Ok(RoutedTask {
                task,
                state: row.get("state"),
                revisions: row.get("revisions"),
                quality_rejections: row.get("quality_rejections"),
                difficulty: TaskDifficulty::from_rank(i64::from(rank))
                    .ok_or_else(|| StoreError::Backend(format!("a stored difficulty {rank}")))?,
                preset_id: row.get("preset_id"),
                first_preset_id: row.get("first_preset_id"),
                model: row.get("model"),
            })
        })
        .transpose()
    }

    /// When each preset last had a task first assigned to it, by
    /// difficulty (`ACTIVITY`).
    pub fn grading_activity(&self) -> Result<Vec<PresetActivity>, StoreError> {
        self.query(ACTIVITY, &[])?
            .iter()
            .map(|row| {
                let rank: i16 = row.get(1);
                Ok(PresetActivity {
                    preset_id: row.get(0),
                    difficulty: TaskDifficulty::from_rank(i64::from(rank)).ok_or_else(|| {
                        StoreError::Backend(format!("a stored difficulty {rank}"))
                    })?,
                    last_assigned_ms: row.get(2),
                })
            })
            .collect()
    }

    /// Aggregated closed outcomes inside each preset's active calibration
    /// window (`PV5_SAMPLES`), grouped by `(first_preset_id, difficulty)`.
    pub fn grading_pv5_samples(&self) -> Result<Vec<Pv5SampleSummary>, StoreError> {
        self.query(PV5_SAMPLES, &[])?
            .iter()
            .map(|row| {
                let rank: i16 = row.get(1);
                let total_raw: i64 = row.get(2);
                let first_pass_raw: i64 = row.get(3);
                Ok(Pv5SampleSummary {
                    preset_id: row.get(0),
                    difficulty: TaskDifficulty::from_rank(i64::from(rank)).ok_or_else(|| {
                        StoreError::Backend(format!("a stored difficulty {rank}"))
                    })?,
                    total: u64::try_from(total_raw)
                        .map_err(|_| StoreError::Backend(format!("a sample total {total_raw}")))?,
                    first_pass: u64::try_from(first_pass_raw).map_err(|_| {
                        StoreError::Backend(format!("a first-pass count {first_pass_raw}"))
                    })?,
                    earliest_at_ms: row.get(4),
                    latest_at_ms: row.get(5),
                })
            })
            .collect()
    }

    /// As [`Self::task_assign_with`], at `difficulty` and on the graded
    /// preset `preset` (routed by the caller; `model` its model profile),
    /// or on none.
    #[allow(clippy::too_many_arguments)]
    pub fn task_assign_routed(
        &self,
        mission: i64,
        kind: &str,
        worker: &str,
        brief: &str,
        model: &str,
        again: bool,
        pin: bool,
        difficulty: TaskDifficulty,
        preset: Option<&str>,
    ) -> Result<i64, StoreError> {
        self.task_assign_classified(
            mission, kind, worker, brief, model, again, pin, difficulty, preset, None,
        )
    }

    /// As [`Self::task_assign_routed`], recording the difficulty
    /// classifier's decision (`classification`, an object naming its
    /// `difficulty`, `score`, `rules` and `signals`) on the
    /// `task.assigned` record when there is one.
    #[allow(clippy::too_many_arguments)]
    pub fn task_assign_classified(
        &self,
        mission: i64,
        kind: &str,
        worker: &str,
        brief: &str,
        model: &str,
        again: bool,
        pin: bool,
        difficulty: TaskDifficulty,
        preset: Option<&str>,
        classification: Option<&Value>,
    ) -> Result<i64, StoreError> {
        let row = self.query_one(
            "select spawn_task_assign($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            &[
                &mission,
                &kind,
                &worker,
                &crate::missions::masked(brief),
                &model,
                &again,
                &pin,
                &i32::from(difficulty.rank()),
                &preset,
                &classification,
            ],
        )?;
        Ok(row.get(0))
    }

    /// Send `task` back with `note` (as [`Self::task_review`]) and, in the
    /// same statement, reroute its next revision to `preset`
    /// (`spawn_task_reroute`): routed for `routed_revision`, the revision
    /// the task is at once sent back, at `routed_difficulty`. Either both
    /// are recorded or neither. Returns the `task.rerouted` record.
    pub fn task_reject_rerouted(
        &self,
        task: i64,
        note: &str,
        revision: Option<i32>,
        preset: &str,
        routed_revision: i32,
        routed_difficulty: TaskDifficulty,
    ) -> Result<Value, StoreError> {
        self.query_json(
            "with reviewed as (select spawn_task_review($1, false, $2, $3) as done)
             select spawn_task_reroute($1, $4, $5, $6) from reviewed",
            &[
                &task,
                &crate::missions::masked(note),
                &revision,
                &preset,
                &routed_revision,
                &i32::from(routed_difficulty.rank()),
            ],
        )
    }

    /// Record the integrator's `record` (a `task.gated` whose verdict is a
    /// quality rejection, `rejected`) and, in the same statement, reroute
    /// the task's next revision to `preset` (`spawn_task_reroute`, at
    /// `routed_revision` and `routed_difficulty`), exactly as
    /// [`Self::task_reject_rerouted`] does for a review: both are recorded
    /// or neither. A record the integrator already made (its
    /// `spawn_integrator_record` answers null) reroutes nothing and is
    /// refused as [`Self::integrator_record`] refuses it. Returns the
    /// verdict's event id and the `task.rerouted` record.
    pub fn integrator_record_rerouted(
        &self,
        record: &Value,
        preset: &str,
        routed_revision: i32,
        routed_difficulty: TaskDifficulty,
    ) -> Result<(i64, Value), StoreError> {
        let record = crate::control_mask::masked(record);
        let task = record["id"].as_i64().ok_or_else(|| {
            StoreError::Rejected(format!("a gate verdict names no task: {record}"))
        })?;
        let row = self.query_one(
            "with gated as (select spawn_integrator_record($1) as event)
             select event,
                    case when event is null then null
                         else spawn_task_reroute($2, $3, $4, $5) end
               from gated",
            &[
                &record,
                &task,
                &preset,
                &routed_revision,
                &i32::from(routed_difficulty.rank()),
            ],
        )?;
        let event: Option<i64> = row.get(0);
        let rerouted: Option<Value> = row.get(1);
        match (event, rerouted) {
            (Some(event), Some(rerouted)) => Ok((event, rerouted)),
            _ => Err(StoreError::Rejected(format!("already recorded: {record}"))),
        }
    }
}
