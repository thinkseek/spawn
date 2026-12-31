//! Agent grading catalog (`grading_presets`), calibration outcomes, friction tax, and rerouting.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_core::event::ModelProfile;
use spawn_core::grading::{
    AgentTaskVerdict, AttemptFailureKind, CALIBRATION_WINDOW, ExecutionProfile, FrictionBucket,
    FrictionIncident, GradedPreset, PresetActivity, PresetState, Pv5SampleSummary, SkillGrade,
    TaskDifficulty, TaskOutcomeSample,
};
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! closed_outcome_where {
    () => {
        "(k.state in ('landed', 'accepted') \
          or (k.state = 'cancelled' and k.quality_rejections > 0 \
              and not exists (select 1 from mission_tasks s \
                               where s.reissue_of = k.id or s.reassign_of = k.id \
                                  or (s.continues = k.id and s.first_preset_id = k.first_preset_id)))) \
         and not spawn_cost_task_conflict(k.id)"
    };
}

const CATALOG: &str = "select preset_id, engine_label, model_label, model_profile, cost_rank, \
    state, onboarded_grade, calibrated_grade, locked_grade, window_start_ms, created_at_ms, \
    updated_at_ms, last_event, execution_profile, cooling_until_ms, async_only \
    from grading_presets order by preset_id";

const ACTIVITY: &str = "select first_preset_id, difficulty, max(created_at_ms) from mission_tasks \
    where first_preset_id is not null group by first_preset_id, difficulty order by first_preset_id, difficulty";

const IN_FLIGHT: &str = "select preset_id, count(*)::bigint from mission_tasks \
    where preset_id is not null and state in ('assigned', 'revise', 'delivered') \
    group by preset_id";

const PV5_SAMPLES: &str = concat!(
    "select k.first_preset_id, k.difficulty, count(*)::bigint as total, \
            count(*) filter (where k.state in ('landed', 'accepted') and k.quality_rejections = 0)::bigint as first_pass, \
            min(k.created_at_ms) as earliest_at_ms, max(k.updated_at_ms) as latest_at_ms \
       from mission_tasks k join grading_presets gp on gp.preset_id = k.first_preset_id \
      where k.first_preset_id is not null and k.created_at_ms >= gp.window_start_ms and ",
    closed_outcome_where!(),
    " group by k.first_preset_id, k.difficulty order by k.first_preset_id, k.difficulty"
);

const OUTCOMES: &str = concat!(
    "select k.id, (k.state in ('landed', 'accepted') and k.quality_rejections = 0) as first_pass, \
            k.quality_rejections from mission_tasks k \
      where k.first_preset_id = $1 and k.difficulty = $2 and k.created_at_ms >= $3 and ",
    closed_outcome_where!(),
    " order by k.updated_at_ms desc, k.id desc limit $4"
);

const FRICTIONS: &str = r"
with ev as (
  select e.session_seq, e.recorded_at_ms, e.r
    from unnest(array['conflict','incompatible','aborted','no_room','host_fault','stale','rejected']) v(verdict)
   cross join lateral (
     select e.session_seq, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as r
       from spawn_events e
      where e.session_id = 'session_control' and e.event_name = 'control.recorded'
        and e.recorded_at_ms >= $1 and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated'
        and (e.kind -> 'detail' -> 'record' ->> 'verdict') = v.verdict
        and (v.verdict <> 'rejected' or e.kind -> 'detail' -> 'record' ->> 'refusal_kind' = 'landing_infra'
             or spawn_is_gate_infra_reason(e.kind -> 'detail' -> 'record' ->> 'reason',
                                           e.kind -> 'detail' -> 'record' ->> 'note'))
      offset 0) e
  union all
  select e.session_seq, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as r
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.recorded_at_ms >= $1
     and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.reviewed'
     and coalesce(e.kind -> 'detail' -> 'record' ->> 'accepted', '') <> 'true'
     and ((e.kind -> 'detail' -> 'record' -> 'quality') = 'false'::jsonb
          or ((e.kind -> 'detail' -> 'record' ->> 'quality') is null
              and e.kind -> 'detail' -> 'record' ->> 'by' = 'remote-report-refused'))
  union all
  select e.session_seq, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as r
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.recorded_at_ms >= $1
     and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.drifted'
     and coalesce(e.kind -> 'detail' -> 'record' -> 'action' ->> 'type', '') <> 'refresh_facts'), prior as (
  select e.session_seq,
         max(pe.recorded_at_ms) filter (where f.event_type in ('task.gated', 'task.reported')) as prev_gate_ms,
         max(pe.recorded_at_ms) filter (where f.event_type = 'task.reviewed') as prev_review_ms,
         max(pe.recorded_at_ms) filter (where f.event_type = 'task.delivered') as prev_deliver_ms,
         -- The delivery job follows sequence order, even when timestamps are out of order.
         (array_agg(case when f.event_type = 'task.delivered' then pe.kind -> 'detail' -> 'record' ->> 'remote_job' end
                    order by f.session_seq desc) filter (where f.event_type = 'task.delivered'))[1] as prev_deliver_job,
         max(pe.recorded_at_ms) filter (where f.event_type in ('task.delivered', 'task.reported', 'task.reviewed')) as prev_review_any_ms
    from ev e
    join mission_task_stage_facts f
      on f.task_id = case when (e.r ->> 'id') ~ '^[0-9]{1,19}$' and (e.r ->> 'id')::numeric <= 9223372036854775807 then (e.r ->> 'id')::bigint end
     and f.session_seq < e.session_seq
     and f.event_type in ('task.gated', 'task.reported', 'task.reviewed', 'task.delivered')
    join spawn_events pe
      on pe.session_id = 'session_control'
     and pe.session_seq = f.session_seq
     and pe.recorded_at_ms <= e.recorded_at_ms
   where (e.r ->> 'type') in ('task.gated', 'task.reviewed') and (e.r ->> 'id') ~ '^[0-9]+$'
   group by e.session_seq
)
select (e.r ->> 'id')::bigint as task, k.mission_id as mission,
       e.recorded_at_ms as recorded_at_ms,
       e.r ->> 'type' as source, e.r ->> 'verdict' as verdict,
       (e.r ->> 'quality')::boolean as quality, e.r ->> 'refusal_kind' as refusal_kind,
       e.r ->> 'reason' as reason, e.r ->> 'note' as note, e.r ->> 'by' as review_by,
       case e.r ->> 'type'
         when 'task.gated' then coalesce(
           case when jsonb_typeof(e.r -> 'gate_ms') = 'number' and (e.r ->> 'gate_ms')::numeric >= 0 then (e.r ->> 'gate_ms')::numeric::bigint end,
           (select (s.m[1])::bigint from regexp_matches(e.r ->> 'log', '^[ \t]*\| stage gate [^ \t\n]+ ([0-9]{1,15})ms total[ \t\r]*$', 'gn') with ordinality s(m, i) order by s.i desc limit 1),
           (select greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms)) from spawn_remote_jobs j
             where j.task_id = (e.r ->> 'id')::bigint and j.kind = 'gate' and j.finished_at_ms is not null
               and j.finished_at_ms <= e.recorded_at_ms and (prev.prev_gate_ms is null or j.finished_at_ms > prev.prev_gate_ms)
             order by j.finished_at_ms desc, j.job_id desc limit 1), 0)
         when 'task.reviewed' then coalesce(
           (select greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms)) from spawn_remote_jobs j
             where j.task_id = (e.r ->> 'id')::bigint and j.kind = 'agent' and j.finished_at_ms is not null
               and j.finished_at_ms <= e.recorded_at_ms and (prev.prev_review_ms is null or j.finished_at_ms > prev.prev_review_ms)
               and (prev.prev_deliver_ms is null or j.finished_at_ms > prev.prev_deliver_ms
                    or (j.job_id = prev.prev_deliver_job and (prev.prev_review_ms is null or prev.prev_deliver_ms > prev.prev_review_ms)))
             order by j.finished_at_ms desc, j.job_id desc limit 1),
           case when prev.prev_review_any_ms is not null then least(e.recorded_at_ms - prev.prev_review_any_ms, 86400000) end,
           case when k.created_at_ms is not null and e.recorded_at_ms > k.created_at_ms then least(e.recorded_at_ms - k.created_at_ms, 86400000) end, 0)
         else 0 end as wasted_ms,
       nullif(left(trim(coalesce(nullif(e.r ->> 'reason', ''), nullif(e.r ->> 'note', ''), nullif(e.r ->> 'evidence', ''), nullif(e.r -> 'action' ->> 'type', ''), '')), 160), '') as sample,
       coalesce(k.created_at_ms >= $1 and (k.state in ('landed', 'accepted') or (k.state = 'cancelled' and k.quality_rejections > 0)), false) as judged
  from ev e
  left join mission_tasks k on k.id = (case when (e.r ->> 'id') ~ '^[0-9]+$' then (e.r ->> 'id')::bigint end)
  left join prior prev on prev.session_seq = e.session_seq
 where (e.r ->> 'id') ~ '^[0-9]+$'
 order by e.session_seq";

const JUDGED_TASKS: &str = "select count(*)::bigint from mission_tasks where created_at_ms >= $1 \
    and (state in ('landed', 'accepted') or (state = 'cancelled' and quality_rejections > 0))";

/// One task's loop-stage timestamps for `evaluation.funnel` (epoch milliseconds).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalFunnelSample {
    /// Task identifier.
    pub task_id: i64,
    /// Task creation (`task.assigned`) timestamp.
    pub created_at_ms: i64,
    /// Worker lease: remote agent job `leased_at_ms`, else `task.delivered` timestamp.
    pub leased_at_ms: Option<i64>,
    /// First `task.reported` timestamp.
    pub reported_at_ms: Option<i64>,
    /// Gate start: remote gate job `leased_at_ms`, else `task.gated` time minus `gate_ms`.
    pub gate_start_at_ms: Option<i64>,
    /// Matched remote gate job `enqueued_at_ms` (paired with `gate_start_at_ms`), when present.
    #[serde(default)]
    pub gate_enqueued_at_ms: Option<i64>,
    /// Gate verdict timestamp (`task.gated` accepted for landed tasks, else latest `task.gated`).
    pub gate_verdict_at_ms: Option<i64>,
    /// `task.landed` timestamp.
    pub landed_at_ms: Option<i64>,
}

impl EvalFunnelSample {
    /// Gate queue wait in milliseconds: matched gate job `gate_start_at_ms - gate_enqueued_at_ms`,
    /// falling back to `gate_start_at_ms - reported_at_ms` when `gate_enqueued_at_ms` is absent.
    pub fn gate_wait_ms(&self) -> Option<u64> {
        let start = self.gate_enqueued_at_ms.or(self.reported_at_ms)?;
        let leased = self.gate_start_at_ms?;
        Some(u64::try_from(leased.saturating_sub(start).max(0)).unwrap_or(0))
    }
}

/// One `task.gated` event used for attribution grouping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalGateEvent {
    /// Event timestamp (epoch ms).
    pub at_ms: i64,
    /// Gate verdict string (`accepted`, `rejected`, `aborted`, `host_fault`, ...).
    pub verdict: String,
    /// Scenario name, when the record names one.
    pub scenario: Option<String>,
    /// Verdict evidence code (wrapper reason, `main_red`, `cannot_judge`, ...).
    pub evidence: Option<String>,
    /// Human reason text.
    pub reason: Option<String>,
    /// Human note text.
    pub note: Option<String>,
    /// Landing-infra refusal kind, when present.
    pub refusal_kind: Option<String>,
    /// Remote gate job exit code, when a remote gate job ran.
    pub exit_code: Option<i32>,
    /// Derivable gate wall time in seconds (`gate_ms`, log total, or remote job duration).
    pub wasted_secs: Option<u64>,
}

/// One quality-rejection review event (`task.reviewed` accepted=false, quality).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalReviewRejection {
    /// Event timestamp (epoch ms).
    pub at_ms: i64,
    /// Rejection text (reason/note).
    pub text: Option<String>,
    /// Derivable wall time in seconds, when known.
    pub wasted_secs: Option<u64>,
}

/// Bounded raw telemetry backing the evaluator's funnel, attribution, and proof-chain fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GradingEvalTelemetry {
    /// Recent task funnel samples (oldest first, bounded).
    pub funnel: Vec<EvalFunnelSample>,
    /// Recent `task.gated` events, newest first and bounded.
    pub gate_events: Vec<EvalGateEvent>,
    /// Recent quality-rejection review events, newest first and bounded.
    pub review_rejections: Vec<EvalReviewRejection>,
    /// Total gate verdict events in the window, when queried.
    pub gate_verdicts_total: Option<u64>,
    /// Gate verdict events with `evidence = main_red`, when queried.
    pub main_red_gate_events: Option<u64>,
}

const EVAL_FUNNEL: &str = r"
with recent as (
  select k.id,
         k.created_at_ms,
         k.state,
         min(f.recorded_at_ms) filter (where f.event_type = 'task.delivered') as delivered_at_ms,
         min(f.recorded_at_ms) filter (where f.event_type = 'task.reported') as reported_at_ms,
         max(f.recorded_at_ms) filter (where f.event_type = 'task.landed') as landed_at_ms,
         max(f.recorded_at_ms) filter (where f.event_type = 'task.gated') as gated_at_ms,
         max(f.recorded_at_ms) filter (
           where f.event_type = 'task.gated' and f.verdict = 'accepted' and k.state = 'landed'
         ) as accepted_at_ms,
         (array_agg(f.session_seq order by f.session_seq desc) filter (
           where f.event_type = 'task.gated' and f.verdict = 'accepted' and k.state = 'landed'
         ))[1] as accepted_seq,
         (array_agg(f.session_seq order by f.session_seq desc) filter (
           where f.event_type = 'task.gated'
         ))[1] as gated_seq
    from mission_tasks k
    left join mission_task_stage_facts f on f.task_id = k.id
   where k.created_at_ms >= $1
   group by k.id, k.created_at_ms, k.state
   order by k.created_at_ms desc, k.id desc
   limit $2
)
select r.id as task_id,
       r.created_at_ms,
       coalesce(aj.leased_at_ms, r.delivered_at_ms) as leased_at_ms,
       r.reported_at_ms,
       coalesce(
         gj.leased_at_ms,
         case when r.accepted_seq is not null then r.accepted_at_ms - gm.ms
              when r.gated_seq is not null then r.gated_at_ms - gm.ms end
       ) as gate_start_at_ms,
       case when gj.leased_at_ms is not null then gj.enqueued_at_ms end as gate_enqueued_at_ms,
       case when r.accepted_seq is not null then r.accepted_at_ms else r.gated_at_ms end as gate_verdict_at_ms,
       r.landed_at_ms
  from recent r
  left join lateral (
      select j.leased_at_ms
        from spawn_remote_jobs j
       where j.task_id = r.id and j.kind = 'agent' and j.leased_at_ms is not null
       order by j.enqueued_at_ms asc, j.job_id asc
       limit 1
  ) aj on true
  left join lateral (
      select j.enqueued_at_ms, j.leased_at_ms
        from spawn_remote_jobs j
       where j.task_id = r.id and j.kind in ('gate', 'gate_shadow') and j.finished_at_ms is not null
       order by j.finished_at_ms desc, j.job_id desc
       limit 1
  ) gj on true
  left join lateral (
      select coalesce(
          case when jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'gate_ms') = 'number'
               then case when (e.kind -> 'detail' -> 'record' ->> 'gate_ms')::numeric between 0 and 9223372036854775807
                         then (e.kind -> 'detail' -> 'record' ->> 'gate_ms')::numeric::bigint
                    end end,
          (select (s.m[1])::bigint
             from regexp_matches(e.kind -> 'detail' -> 'record' ->> 'log',
                  '^[ \t]*\| stage gate [^ \t\n]+ ([0-9]{1,15})ms total[ \t\r]*$', 'gn') with ordinality s(m, i)
            order by s.i desc
            limit 1)
      ) as ms
        from spawn_events e
       where e.session_id = 'session_control'
         and e.session_seq = coalesce(r.accepted_seq, r.gated_seq)
  ) gm on true
 order by r.created_at_ms asc, r.id asc
";

const EVAL_GATE_EVENTS: &str = r"
with ev as (
  select e.session_seq,
         e.recorded_at_ms as at_ms,
         e.kind -> 'detail' -> 'record' as r,
         case when (e.kind -> 'detail' -> 'record' ->> 'id') ~ '^[0-9]{1,18}$'
              then (e.kind -> 'detail' -> 'record' ->> 'id')::bigint end as task_id
    from spawn_events e
   where e.session_id = 'session_control'
     and e.event_name = 'control.recorded'
     and e.recorded_at_ms >= $1
     and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated'
   order by e.recorded_at_ms desc, e.session_seq desc
   limit $2
)
select ev.session_seq,
       ev.at_ms,
       ev.r ->> 'verdict' as verdict,
       coalesce(nullif(ev.r ->> 'scenario', ''),
                nullif(ev.r -> 'fact' ->> 'scenario', ''),
                nullif(k.scenario, '')) as scenario,
       ev.r ->> 'evidence' as evidence,
       ev.r ->> 'reason' as reason,
       ev.r ->> 'note' as note,
       ev.r ->> 'refusal_kind' as refusal_kind,
       gj.exit_code as exit_code,
       coalesce(
         gm.field_secs,
         gm.log_secs,
         case when gj.finished_at_ms is not null
              then greatest(0, gj.finished_at_ms - coalesce(gj.leased_at_ms, gj.enqueued_at_ms)) / 1000 end
       ) as wasted_secs
  from ev
  left join mission_tasks k on k.id = ev.task_id
  left join lateral (
      select max(pe.recorded_at_ms) as prev_gate_ms
        from spawn_events pe
       where pe.session_id = 'session_control'
         and pe.event_name = 'control.recorded'
         and (pe.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated'
         and (pe.kind -> 'detail' -> 'record' ->> 'id') = ev.r ->> 'id'
         and pe.session_seq < ev.session_seq
         and pe.recorded_at_ms <= ev.at_ms
  ) prev on true
  left join lateral (
      select j.exit_code, j.enqueued_at_ms, j.leased_at_ms, j.finished_at_ms
        from spawn_remote_jobs j
       where j.task_id = ev.task_id
         and j.kind in ('gate', 'gate_shadow')
         and j.finished_at_ms is not null
         and j.finished_at_ms <= ev.at_ms
         and (prev.prev_gate_ms is null or j.finished_at_ms > prev.prev_gate_ms)
       order by j.finished_at_ms desc, j.job_id desc
       limit 1
  ) gj on true
  cross join lateral (
      select
        case when jsonb_typeof(ev.r -> 'gate_ms') = 'number'
             then case when (ev.r ->> 'gate_ms')::numeric >= 0
                       then ((ev.r ->> 'gate_ms')::numeric / 1000)::bigint
                  end end as field_secs,
        (select ((s.m[1])::numeric / 1000)::bigint
           from regexp_matches(ev.r ->> 'log',
                '^[ \t]*\| stage gate [^ \t\n]+ ([0-9]{1,15})ms total[ \t\r]*$', 'gn') with ordinality s(m, i)
          order by s.i desc
          limit 1) as log_secs
  ) gm
 order by ev.at_ms desc, ev.session_seq desc
";

const EVAL_REVIEW_REJECTIONS: &str = r"
select e.recorded_at_ms as at_ms,
       coalesce(nullif(r.r ->> 'reason', ''), nullif(r.r ->> 'note', '')) as text
  from spawn_events e
  cross join lateral (select e.kind -> 'detail' -> 'record' as r) r
 where e.session_id = 'session_control'
   and e.event_name = 'control.recorded'
   and e.recorded_at_ms >= $1
   and (r.r ->> 'type') = 'task.reviewed'
   and coalesce(r.r ->> 'accepted', '') <> 'true'
   and lower(coalesce(r.r ->> 'quality', 'true')) <> 'false'
   and coalesce(r.r ->> 'by', '') <> 'remote-report-refused'
 order by e.recorded_at_ms desc, e.session_seq desc
 limit $2
";

const EVAL_GATE_COUNTS: &str = r"
select count(*)::bigint as total,
       count(*) filter (
         where (e.kind -> 'detail' -> 'record' ->> 'verdict') = 'host_fault'
           and (e.kind -> 'detail' -> 'record' ->> 'evidence') = 'main_red'
       )::bigint as main_red
  from spawn_events e
 where e.session_id = 'session_control'
   and e.event_name = 'control.recorded'
   and e.recorded_at_ms >= $1
   and (e.kind -> 'detail' -> 'record' ->> 'type') = 'task.gated'
   and (e.kind -> 'detail' -> 'record' ->> 'verdict') in
       ('accepted', 'rejected', 'conflict', 'incompatible', 'aborted', 'stale', 'no_room', 'host_fault')
";

/// One task's system friction incident from [`PostgresStore::grading_frictions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFriction {
    /// Task affected.
    pub task_id: i64,
    /// Mission owning `task_id`, when known.
    pub mission_id: Option<i64>,
    /// Epoch milliseconds when the friction event was recorded.
    pub recorded_at_ms: i64,
    /// Friction bucket and wasted seconds.
    pub incident: FrictionIncident,
    /// Short diagnostic excerpt (`reason`/`note`/`evidence`), when present.
    pub sample: Option<String>,
    /// Whether the task falls in the judged denominator.
    pub judged: bool,
}

/// Task fields read by rework rerouting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoutedTask {
    /// Task id in `mission_tasks`.
    pub task: i64,
    /// Lifecycle state.
    pub state: String,
    /// Completed revision count.
    pub revisions: i32,
    /// Quality rejection count.
    pub quality_rejections: i32,
    /// Assigned difficulty.
    pub difficulty: TaskDifficulty,
    /// Current graded preset id.
    pub preset_id: Option<String>,
    /// Initial graded preset id.
    pub first_preset_id: Option<String>,
    /// Stored model profile string.
    pub model: String,
}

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

fn parse_difficulty(rank: i16) -> Result<TaskDifficulty, StoreError> {
    TaskDifficulty::from_rank(i64::from(rank))
        .ok_or_else(|| StoreError::Backend(format!("a stored difficulty {rank}")))
}

fn grade(rank: Option<i16>) -> Result<Option<SkillGrade>, StoreError> {
    rank.map(|r| {
        SkillGrade::from_rank(i64::from(r))
            .ok_or_else(|| StoreError::Backend(format!("a stored grade of {r}")))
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
        async_only: row.get("async_only"),
    })
}

impl PostgresStore {
    pg_methods! {
        /// Record a masked `preset.*` grading event (`spawn_grading_record`).
        pub fn grading_record(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_grading_record($1)", &crate::control_mask::masked(record))
        }
        /// Set or clear a preset cooldown (`spawn_grading_cool`).
        pub fn grading_cool(&self, preset: &str, until_ms: Option<i64>, reason: &str) -> Result<i64, StoreError> {
            query_scalar("select spawn_grading_cool($1, $2, $3)", &preset, &until_ms, &crate::missions::masked(reason))
        }
        /// Cool `from` and reroute delivered `task` onto `preset` (`spawn_task_degrade`).
        pub fn task_degrade(&self, task: i64, preset: &str, from: &str, cooling_until_ms: i64, reason: &str) -> Result<Value, StoreError> {
            query_json("select spawn_task_degrade($1, $2, $3, $4, $5)", &task, &preset, &from, &cooling_until_ms, &crate::missions::masked(reason))
        }
        /// Send `task` back with `note` and atomically reroute its next revision to `preset`.
        pub fn task_reject_rerouted(&self, task: i64, note: &str, revision: Option<i32>, preset: &str, routed_revision: i32, routed_difficulty: TaskDifficulty) -> Result<Value, StoreError> {
            query_json(
                "with reviewed as (select spawn_task_review($1, false, $2, $3) as done) \
                 select spawn_task_reroute($1, $4, $5, $6) from reviewed",
                &task, &crate::missions::masked(note), &revision, &preset, &routed_revision, &i32::from(routed_difficulty.rank())
            )
        }
    }

    /// Whole grading catalog ordered by preset id.
    pub fn grading_catalog(&self) -> Result<Vec<GradedPreset>, StoreError> {
        self.query_vec(CATALOG, &[], preset)
    }

    /// Count of active in-flight tasks (`assigned`/`revise`/`delivered`) per `preset_id`.
    pub fn grading_in_flight(&self) -> Result<BTreeMap<String, usize>, StoreError> {
        let mut counts = BTreeMap::new();
        for row in self.query(IN_FLIGHT, &[])? {
            let id: String = row.get(0);
            let n: i64 = row.get(1);
            counts.insert(id, usize::try_from(n).unwrap_or(0));
        }
        Ok(counts)
    }

    /// Closed outcome samples for `(preset, difficulty)` since `since_ms`.
    pub fn grading_outcomes(
        &self,
        preset: &str,
        difficulty: TaskDifficulty,
        since_ms: i64,
    ) -> Result<Vec<TaskOutcomeSample>, StoreError> {
        let window = i64::try_from(CALIBRATION_WINDOW).unwrap_or(i64::MAX);
        self.query_map(
            OUTCOMES,
            &[&preset, &difficulty.rank(), &since_ms, &window],
            |row| TaskOutcomeSample {
                task_id: row.get(0),
                verdict: agent_verdict(row.get(1), row.get(2)),
                timed_out: false,
                exec_secs: None,
            },
        )
    }

    /// System friction incidents at or after `since_ms`.
    pub fn grading_frictions(&self, since_ms: i64) -> Result<Vec<TaskFriction>, StoreError> {
        Ok(self
            .query(FRICTIONS, &[&since_ms])?
            .iter()
            .filter_map(|row| {
                let source: String = row.get("source");
                let verdict: Option<String> = row.get("verdict");
                let quality: Option<bool> = row.get("quality");
                let refusal_kind: Option<String> = row.get("refusal_kind");
                let reason: Option<String> = row.get("reason");
                let note: Option<String> = row.get("note");
                let review_by: Option<String> = row.get("review_by");
                let sample: Option<String> = row.get("sample");
                let failure = match source.as_str() {
                    "task.gated" => verdict.as_deref().and_then(|v| {
                        AttemptFailureKind::of_gate_event_with_note(
                            v,
                            refusal_kind.as_deref(),
                            reason.as_deref(),
                            note.as_deref(),
                        )
                    }),
                    "task.reviewed" => AttemptFailureKind::of_review_by(
                        false,
                        quality,
                        refusal_kind.as_deref(),
                        review_by.as_deref(),
                    ),
                    "task.drifted" => Some(AttemptFailureKind::SystemFriction {
                        bucket: FrictionBucket::DriftAndStall {},
                    }),
                    _ => None,
                };
                match failure {
                    Some(AttemptFailureKind::SystemFriction { bucket }) => {
                        let wasted_ms: i64 = row.get("wasted_ms");
                        Some(TaskFriction {
                            task_id: row.get("task"),
                            mission_id: row.get("mission"),
                            recorded_at_ms: row.get("recorded_at_ms"),
                            incident: FrictionIncident {
                                bucket,
                                wasted_secs: u64::try_from(wasted_ms.div_euclid(1000)).unwrap_or(0),
                            },
                            sample,
                            judged: row.get("judged"),
                        })
                    }
                    Some(AttemptFailureKind::AgentQuality {}) | None => None,
                }
            })
            .collect())
    }

    /// Count of judged tasks created at or after `since_ms`.
    pub fn grading_judged_tasks(&self, since_ms: i64) -> Result<u64, StoreError> {
        let judged: i64 = self.query_scalar(JUDGED_TASKS, &[&since_ms])?;
        Ok(u64::try_from(judged).unwrap_or(u64::MAX))
    }

    /// Routing metadata for `task`, or `None`.
    pub fn routed_task(&self, task: i64) -> Result<Option<RoutedTask>, StoreError> {
        self.query_opt(
            "select state, revisions, quality_rejections, difficulty, preset_id, first_preset_id, model \
               from mission_tasks where id = $1",
            &[&task],
        )?
        .map(|row| {
            Ok(RoutedTask {
                task,
                state: row.get("state"),
                revisions: row.get("revisions"),
                quality_rejections: row.get("quality_rejections"),
                difficulty: parse_difficulty(row.get("difficulty"))?,
                preset_id: row.get("preset_id"),
                first_preset_id: row.get("first_preset_id"),
                model: row.get("model"),
            })
        })
        .transpose()
    }

    /// Latest first-assignment timestamp per `(preset, difficulty)`.
    pub fn grading_activity(&self) -> Result<Vec<PresetActivity>, StoreError> {
        self.query_vec(ACTIVITY, &[], |row| {
            Ok(PresetActivity {
                preset_id: row.get(0),
                difficulty: parse_difficulty(row.get(1))?,
                last_assigned_ms: row.get(2),
            })
        })
    }

    /// Aggregated closed outcomes inside each preset's active calibration window.
    pub fn grading_pv5_samples(&self) -> Result<Vec<Pv5SampleSummary>, StoreError> {
        self.query_vec(PV5_SAMPLES, &[], |row| {
            let total_raw: i64 = row.get(2);
            let first_pass_raw: i64 = row.get(3);
            Ok(Pv5SampleSummary {
                preset_id: row.get(0),
                difficulty: parse_difficulty(row.get(1))?,
                total: u64::try_from(total_raw)
                    .map_err(|_| StoreError::Backend(format!("a sample total {total_raw}")))?,
                first_pass: u64::try_from(first_pass_raw).map_err(|_| {
                    StoreError::Backend(format!("a first-pass count {first_pass_raw}"))
                })?,
                earliest_at_ms: row.get(4),
                latest_at_ms: row.get(5),
            })
        })
    }

    /// Record an integrator rejection and atomically reroute the task's next revision to `preset`.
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
            "with gated as (select spawn_integrator_record($1) as event) \
             select event, case when event is null then null else spawn_task_reroute($2, $3, $4, $5) end from gated",
            &[
                &record,
                &task,
                &preset,
                &routed_revision,
                &i32::from(routed_difficulty.rank()),
            ],
        )?;
        match (row.get::<_, Option<i64>>(0), row.get::<_, Option<Value>>(1)) {
            (Some(event), Some(rerouted)) => Ok((event, rerouted)),
            _ => Err(StoreError::Rejected(format!("already recorded: {record}"))),
        }
    }

    /// Bounded evaluator telemetry at or after `since_ms`: funnel samples,
    /// gate/review events, and gate verdict counts for main-green health.
    pub fn grading_eval_telemetry(
        &self,
        since_ms: i64,
        limit: i64,
    ) -> Result<GradingEvalTelemetry, StoreError> {
        let funnel = self.query_vec(EVAL_FUNNEL, &[&since_ms, &limit], |row| {
            Ok(EvalFunnelSample {
                task_id: row.get("task_id"),
                created_at_ms: row.get("created_at_ms"),
                leased_at_ms: row.get("leased_at_ms"),
                reported_at_ms: row.get("reported_at_ms"),
                gate_start_at_ms: row.get("gate_start_at_ms"),
                gate_enqueued_at_ms: row.get("gate_enqueued_at_ms"),
                gate_verdict_at_ms: row.get("gate_verdict_at_ms"),
                landed_at_ms: row.get("landed_at_ms"),
            })
        })?;
        let gate_events = self.query_vec(EVAL_GATE_EVENTS, &[&since_ms, &limit], |row| {
            let secs: Option<i64> = row.get("wasted_secs");
            Ok(EvalGateEvent {
                at_ms: row.get("at_ms"),
                verdict: row.get::<_, Option<String>>("verdict").unwrap_or_default(),
                scenario: row.get("scenario"),
                evidence: row.get("evidence"),
                reason: row.get("reason"),
                note: row.get("note"),
                refusal_kind: row.get("refusal_kind"),
                exit_code: row.get("exit_code"),
                wasted_secs: secs.and_then(|s| u64::try_from(s.max(0)).ok()),
            })
        })?;
        let review_rejections =
            self.query_vec(EVAL_REVIEW_REJECTIONS, &[&since_ms, &limit], |row| {
                Ok(EvalReviewRejection {
                    at_ms: row.get("at_ms"),
                    text: row.get("text"),
                    wasted_secs: None,
                })
            })?;
        let counts = self.query_one(EVAL_GATE_COUNTS, &[&since_ms])?;
        let total: i64 = counts.get("total");
        let main_red: i64 = counts.get("main_red");
        Ok(GradingEvalTelemetry {
            funnel,
            gate_events,
            review_rejections,
            gate_verdicts_total: Some(u64::try_from(total.max(0)).unwrap_or(0)),
            main_red_gate_events: Some(u64::try_from(main_red.max(0)).unwrap_or(0)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::EvalFunnelSample;

    #[test]
    fn eval_funnel_sample_gate_wait_prefers_enqueued_and_falls_back_to_reported() {
        let multi_round = EvalFunnelSample {
            task_id: 1,
            created_at_ms: 0,
            leased_at_ms: Some(1_000),
            reported_at_ms: Some(60_000),
            gate_start_at_ms: Some(7_335_000),
            gate_enqueued_at_ms: Some(7_325_000),
            gate_verdict_at_ms: Some(7_395_000),
            landed_at_ms: Some(7_400_000),
        };
        assert_eq!(multi_round.gate_wait_ms(), Some(10_000));

        let fallback = EvalFunnelSample {
            gate_enqueued_at_ms: None,
            gate_start_at_ms: Some(75_000),
            ..multi_round.clone()
        };
        assert_eq!(fallback.gate_wait_ms(), Some(15_000));

        let clamped = EvalFunnelSample {
            gate_enqueued_at_ms: Some(80_000),
            gate_start_at_ms: Some(75_000),
            ..multi_round.clone()
        };
        assert_eq!(clamped.gate_wait_ms(), Some(0));

        let missing_start = EvalFunnelSample {
            reported_at_ms: None,
            gate_enqueued_at_ms: None,
            ..multi_round.clone()
        };
        assert_eq!(missing_start.gate_wait_ms(), None);

        let missing_lease = EvalFunnelSample {
            gate_start_at_ms: None,
            ..multi_round
        };
        assert_eq!(missing_lease.gate_wait_ms(), None);

        let legacy: EvalFunnelSample = serde_json::from_value(serde_json::json!({
            "task_id": 2,
            "created_at_ms": 0,
            "leased_at_ms": 1_000,
            "reported_at_ms": 2_000,
            "gate_start_at_ms": 5_000,
            "gate_verdict_at_ms": 8_000,
            "landed_at_ms": 9_000,
        }))
        .expect("legacy JSON without gate_enqueued_at_ms");
        assert_eq!(legacy.gate_enqueued_at_ms, None);
        assert_eq!(legacy.gate_wait_ms(), Some(3_000));
    }
}
