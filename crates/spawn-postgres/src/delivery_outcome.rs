//! Read-only 6-axis delivery outcome report with 2 conservation laws.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Target window coverage rate (95%).
pub const DELIVERY_COVERAGE_TARGET: f64 = 0.95;

/// Known PostgreSQL-only observability boundaries surfaced in every report.
pub const SIGNAL_LIMITATIONS: &[&str] = &[
    "Human intervention rate counts only explicit human/owner actors (actors.human > 0); out-of-band raw PTY keystrokes over WebSocket or direct SSH edits are not logged as structured task interventions.",
    "Rows with `by IS NULL` and `spawn_commands` with the default principal `spawn` are reported separately as `actors.ambiguous` and `ambiguous_intervention_rate` instead of being attributed to a human.",
    "Mission-wide drops (`mission_missions.state = 'dropped'`) are classified under failure reason `mission_dropped` and excluded from per-task `manual_cancel` unless cancelled from `landing`.",
];

const EVENT_DOMAINS: &str = "agent_quality:gate_rejected_quality,review_rejected_quality;landing_and_verify_infra:gate_rejected_landing_infra,gate_conflict,gate_incompatible,gate_stale;controller_and_node_infra:gate_host_fault,gate_aborted,gate_no_room,gate_fallback_local,agent_dead_letter,mission_halted,execution_interrupted,self_heal_triggered,turn_failed;drift_and_stall:task_drifted,task_restarted,review_schema_reject,review_safety_trip";
const WALL_KEYS: &str = "total_ms dispatch_setup_ms agent_active_and_queue_ms reported_to_gated_ms gate_fault_backoff_ms post_accept_regate_ms drift_and_recovery_ms post_reject_rework_ms reported_to_cancel_ms accept_to_land_ms other_stage_ms unaccounted_ms";
const COMPUTE_KEYS: &str = "agent_completed_exec_ms agent_dead_letter_exec_ms agent_cancelled_lease_dangle_ms gate_completed_exec_ms gate_fallback_local_exec_ms";
const QUEUE_KEYS: &str = "agent_queue_ms gate_queue_ms";
const JOB_COUNT_KEYS: &str =
    "agent_jobs agent_dead_letter_jobs agent_cancelled_jobs gate_jobs gate_fallback_local_jobs";
const COST_TOKEN_KEYS: &str =
    "input_tokens output_tokens cache_read_tokens cache_write_tokens total_tokens";

const GATE_INFRA_PRED: &str = "(coalesce(e.r->>'refusal_kind','')='landing_infra' or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'verify_chain refused') or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'verify_chain: ') or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'graft quarantine rejected') or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'base does not build') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'verify_chain refused') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'verify_chain: ') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'graft quarantine rejected') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'base does not build'))";

const EV_BUCKET: &str = "case when e.rec_type='task.gated' and e.r->>'verdict'='rejected' and not (coalesce(e.r->>'refusal_kind','')='landing_infra' or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'verify_chain refused') or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'verify_chain: ') or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'graft quarantine rejected') or starts_with(ltrim(coalesce(e.r->>'reason',''), E' \t\r\n'), 'base does not build') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'verify_chain refused') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'verify_chain: ') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'graft quarantine rejected') or starts_with(ltrim(coalesce(e.r->>'note',''), E' \t\r\n'), 'base does not build')) then 'agent_quality.gate_rejected_quality' when e.rec_type='task.gated' and e.r->>'verdict'='rejected' then 'landing_and_verify_infra.gate_rejected_landing_infra' when e.rec_type='task.gated' and e.r->>'verdict'='conflict' then 'landing_and_verify_infra.gate_conflict' when e.rec_type='task.gated' and e.r->>'verdict'='incompatible' then 'landing_and_verify_infra.gate_incompatible' when e.rec_type='task.gated' and e.r->>'verdict'='stale' then 'landing_and_verify_infra.gate_stale' when e.rec_type='task.gated' and e.r->>'verdict'='host_fault' then 'controller_and_node_infra.gate_host_fault' when e.rec_type='task.gated' and e.r->>'verdict'='aborted' then 'controller_and_node_infra.gate_aborted' when e.rec_type='task.gated' and e.r->>'verdict'='no_room' then 'controller_and_node_infra.gate_no_room' when e.rec_type='task.gated' then 'unclassified.task.gated:' || coalesce(e.r->>'verdict','null') when e.rec_type='task.reviewed' and coalesce(e.r->>'accepted','') <> 'true' and (e.r->>'quality') is distinct from 'false' and not ((e.r->>'quality') is null and e.r->>'by'='remote-report-refused') then 'agent_quality.review_rejected_quality' when e.rec_type='task.reviewed' and coalesce(e.r->>'accepted','') <> 'true' then case when e.r->>'refusal_kind'='classifier_trip' then 'drift_and_stall.review_safety_trip' else 'drift_and_stall.review_schema_reject' end when e.rec_type='task.drifted' then 'drift_and_stall.task_drifted' when e.rec_type='task.restarted' then 'drift_and_stall.task_restarted' when e.rec_type='mission.halted' then 'controller_and_node_infra.mission_halted' when e.rec_type='execution.interrupted' then 'controller_and_node_infra.execution_interrupted' when e.rec_type='self_heal.triggered' then 'controller_and_node_infra.self_heal_triggered' else 'unclassified.' || e.rec_type end";
const EV_WHERE: &str = "where (e.rec_type='task.gated' and coalesce(e.r->>'verdict','') <> 'accepted') or (e.rec_type='task.reviewed' and coalesce(e.r->>'accepted','') <> 'true') or e.rec_type in ('task.aborted','task.over_budget','task.drifted','task.restarted','mission.halted','execution.interrupted','self_heal.triggered') or (e.rec_type like 'task.%' and e.rec_type not in ('task.assigned','task.contracted','task.delivered','task.reported','task.reviewed','task.gated','task.landed','task.cancelled','task.stolen','task.held','task.released','task.rerouted','task.pr_opened'))";
const JOB_COLS: &str = "coalesce(sum(case when j.kind='agent' and j.state='completed' and j.leased_at_ms is not null and j.finished_at_ms is not null then greatest(0,j.finished_at_ms-j.leased_at_ms) end),0)::bigint as agent_completed_exec_ms, coalesce(sum(case when j.kind='agent' and j.state='dead_letter' and j.leased_at_ms is not null and j.finished_at_ms is not null then greatest(0,j.finished_at_ms-j.leased_at_ms) end),0)::bigint as agent_dead_letter_exec_ms, coalesce(sum(case when j.kind='agent' and j.state='cancelled' and j.leased_at_ms is not null and j.finished_at_ms is not null then greatest(0,j.finished_at_ms-j.leased_at_ms) end),0)::bigint as agent_cancelled_lease_dangle_ms, coalesce(sum(case when j.kind='agent' then greatest(0,coalesce(j.leased_at_ms,j.finished_at_ms)-j.enqueued_at_ms) end),0)::bigint as agent_queue_ms, coalesce(sum(case when j.kind='gate' and j.state='completed' and j.leased_at_ms is not null and j.finished_at_ms is not null then greatest(0,j.finished_at_ms-j.leased_at_ms) end),0)::bigint as gate_completed_exec_ms, coalesce(sum(case when j.kind='gate' and j.state='fallback_local' and j.leased_at_ms is not null and j.finished_at_ms is not null then greatest(0,j.finished_at_ms-j.leased_at_ms) end),0)::bigint as gate_fallback_local_exec_ms, coalesce(sum(case when j.kind='gate' then greatest(0,coalesce(j.leased_at_ms,j.finished_at_ms)-j.enqueued_at_ms) end),0)::bigint as gate_queue_ms, count(*) filter (where j.kind='agent')::bigint as agent_jobs, count(*) filter (where j.kind='agent' and j.state='dead_letter')::bigint as agent_dead_letter_jobs, count(*) filter (where j.kind='agent' and j.state='cancelled')::bigint as agent_cancelled_jobs, count(*) filter (where j.kind='gate')::bigint as gate_jobs, count(*) filter (where j.kind='gate' and j.state='fallback_local')::bigint as gate_fallback_local_jobs";
const COMPUTE_OBJ: &str = "jsonb_build_object('agent_completed_exec_ms',coalesce(j.agent_completed_exec_ms,0),'agent_dead_letter_exec_ms',coalesce(j.agent_dead_letter_exec_ms,0),'agent_cancelled_lease_dangle_ms',coalesce(j.agent_cancelled_lease_dangle_ms,0),'gate_completed_exec_ms',coalesce(j.gate_completed_exec_ms,0),'gate_fallback_local_exec_ms',coalesce(j.gate_fallback_local_exec_ms,0))";
const QUEUE_OBJ: &str = "jsonb_build_object('agent_queue_ms',coalesce(j.agent_queue_ms,0),'gate_queue_ms',coalesce(j.gate_queue_ms,0))";
const JOBS_OBJ: &str = "jsonb_build_object('agent_jobs',coalesce(j.agent_jobs,0),'agent_dead_letter_jobs',coalesce(j.agent_dead_letter_jobs,0),'agent_cancelled_jobs',coalesce(j.agent_cancelled_jobs,0),'gate_jobs',coalesce(j.gate_jobs,0),'gate_fallback_local_jobs',coalesce(j.gate_fallback_local_jobs,0))";

static DELIVERY_TASKS_SQL: LazyLock<String> = LazyLock::new(|| {
    [
    "with cohort as materialized (select t.id, t.mission_id, t.kind, t.session_id, t.agent_id, t.state, t.created_at_ms, t.updated_at_ms, t.objective, t.quality_rejections, t.reassign_of, t.candidate, m.text as mission_text, m.state as mission_state, m.accept as mission_accept, (m.gate is not null) as mission_gated from mission_tasks t left join mission_missions m on m.id = t.mission_id where t.created_at_ms >= $1 and t.created_at_ms < $2 and ($3::bigint is null or t.mission_id = $3)), ",
    "ctrl as materialized (select c.id as task_id, e.id as event_id, e.recorded_at_ms, e.kind->'detail'->'record' as r, e.kind->'detail'->'record'->>'type' as rec_type from cohort c join spawn_events e on e.session_id='session_control' and e.event_name='control.recorded' and (e.kind->'detail'->'record'->>'type') like 'task.%' and coalesce(e.kind->'detail'->'record'->>'id', e.kind->'detail'->'record'->>'task') = c.id::text), ",
    "te as materialized (select c.id as task_id, max(e.recorded_at_ms) filter (where e.rec_type='task.landed') as landed_at_ms, max(e.recorded_at_ms) filter (where e.rec_type='task.reviewed' and (e.r->'accepted')='true'::jsonb) as review_accepted_at_ms, max(e.recorded_at_ms) filter (where e.rec_type in ('task.cancelled','task.aborted','task.over_budget')) as cancelled_at_ms, coalesce(bool_or(e.rec_type='task.over_budget'),false) as has_over_budget, coalesce(bool_or(e.rec_type='task.aborted'),false) as has_aborted, (array_agg(e.r->>'by' order by e.event_id desc) filter (where e.rec_type in ('task.cancelled','task.aborted','task.over_budget')))[1] as cancel_by, (array_agg(e.r->>'reason' order by e.event_id desc) filter (where e.rec_type in ('task.cancelled','task.aborted','task.over_budget')))[1] as cancel_reason, coalesce(bool_or(e.rec_type='task.cancelled' and e.r ? 'reissued_as'),false) as cancel_reissued_as, coalesce(bool_or(e.rec_type='task.cancelled' and e.r ? 'reassigned_as'),false) as cancel_reassigned_as, coalesce(bool_or(e.rec_type='task.cancelled' and (e.r->'from_landing')='true'::jsonb),false) as cancel_from_landing, (array_agg(e.r->>'verdict' order by e.event_id desc) filter (where e.rec_type='task.gated'))[1] as last_gate_verdict, coalesce((array_agg(", GATE_INFRA_PRED, " order by e.event_id desc) filter (where e.rec_type='task.gated'))[1],false) as last_gate_infra, (array_agg((e.r->>'accepted')::boolean order by e.event_id desc) filter (where e.rec_type='task.reviewed'))[1] as last_review_accepted, (array_agg((e.r->>'quality')::boolean order by e.event_id desc) filter (where e.rec_type='task.reviewed'))[1] as last_review_quality, (array_agg(e.r->>'by' order by e.event_id desc) filter (where e.rec_type='task.reviewed'))[1] as last_review_by, count(*) filter (where e.rec_type in ('task.restarted','task.stolen','task.cancelled') and (e.r->>'by') in ('human','owner'))::bigint as ctrl_human, count(*) filter (where e.rec_type in ('task.restarted','task.stolen','task.cancelled') and (e.r->>'by') is not null and (e.r->>'by') not in ('human','owner'))::bigint as ctrl_system, count(*) filter (where e.rec_type in ('task.restarted','task.stolen','task.cancelled') and (e.r->>'by') is null)::bigint as ctrl_ambiguous from cohort c left join ctrl e on e.task_id=c.id group by c.id), ",
    "b as materialized (select c.*, te.landed_at_ms, te.review_accepted_at_ms, te.cancelled_at_ms, te.cancel_by, te.cancel_reason, te.last_gate_verdict, te.last_gate_infra, te.last_review_accepted, te.last_review_quality, te.last_review_by, te.has_over_budget, te.has_aborted, te.cancel_reissued_as, te.cancel_reassigned_as, te.cancel_from_landing, te.ctrl_human, te.ctrl_system, te.ctrl_ambiguous, te.cancel_reissued_as or exists (select 1 from mission_tasks s where s.reissue_of=c.id) as reissued_out, te.cancel_reassigned_as or exists (select 1 from mission_tasks s where s.reassign_of=c.id) as reassigned_out, cl.closed_at_ms, greatest(c.created_at_ms, coalesce(cl.closed_at_ms, least($2, spawn_now_ms()))) as end_ms from cohort c join te on te.task_id=c.id cross join lateral (select case when c.state='landed' then coalesce(te.landed_at_ms, c.updated_at_ms) when c.state='accepted' and c.mission_gated is false then coalesce(te.review_accepted_at_ms, c.updated_at_ms) when c.state='cancelled' then coalesce(te.cancelled_at_ms, c.updated_at_ms) else null end as closed_at_ms) cl), ",
    "st as materialized (select f.task_id, f.recorded_at_ms, f.event_type, f.verdict, least(b.end_ms, greatest(b.created_at_ms, f.recorded_at_ms)) as at_ms, b.created_at_ms, b.end_ms, lead(f.recorded_at_ms) over w as next_raw, lead(f.event_type) over w as next_type, row_number() over w = 1 as first_row from b join mission_task_stage_facts f on f.task_id=b.id window w as (partition by f.task_id order by f.recorded_at_ms, f.session_seq)), ",
    "edges as (select task_id, 'dispatch_setup_ms' as bucket, at_ms - created_at_ms as ms from st where first_row union all select task_id, case when event_type='task.drifted' or next_type='task.drifted' then 'drift_and_recovery_ms' when event_type in ('task.assigned','task.contracted') then 'dispatch_setup_ms' when event_type='task.delivered' and next_type in ('task.reported','task.reviewed','task.cancelled','task.delivered') then 'agent_active_and_queue_ms' when event_type='task.reported' and next_type='task.gated' then 'reported_to_gated_ms' when event_type='task.reported' and next_type='task.cancelled' then 'reported_to_cancel_ms' when event_type='task.gated' and verdict='accepted' and next_type='task.landed' then 'accept_to_land_ms' when event_type='task.gated' and verdict='accepted' and next_type='task.gated' then 'post_accept_regate_ms' when event_type='task.gated' and verdict in ('aborted','host_fault','stale','conflict','incompatible') then 'gate_fault_backoff_ms' when (event_type='task.gated' and verdict='rejected') or (event_type='task.reviewed' and verdict='rejected') then 'post_reject_rework_ms' else 'other_stage_ms' end as bucket, least(end_ms, greatest(created_at_ms, coalesce(next_raw, end_ms))) - at_ms as ms from st), ",
    "wall as (select task_id, jsonb_object_agg(bucket, ms) as by_bucket, sum(ms)::bigint as sum_ms from (select task_id, bucket, sum(ms)::bigint as ms from edges group by task_id, bucket) x group by task_id), ",
    "jobs as materialized (select j.task_id, ", JOB_COLS, " from spawn_remote_jobs j join cohort c on c.id=j.task_id group by j.task_id), ",
    "cost as materialized (select c.id as task_id, count(m.message_id) > 0 as covered, coalesce(sum(m.input_tokens),0)::bigint as input_tokens, coalesce(sum(m.output_tokens),0)::bigint as output_tokens, coalesce(sum(m.cache_read_tokens),0)::bigint as cache_read_tokens, coalesce(sum(m.cache_write_tokens),0)::bigint as cache_write_tokens, coalesce(sum(m.input_tokens+m.output_tokens+m.cache_read_tokens+m.cache_write_tokens),0)::bigint as total_tokens, round(sum(m.usd)::numeric, 4)::float8 as total_usd from cohort c left join spawn_cost_messages m on m.task_id=c.id group by c.id), ",
    "ev as (select e.task_id, ", EV_BUCKET, " as bucket from ctrl e ", EV_WHERE, " union all select b.id, 'controller_and_node_infra.turn_failed' from b join spawn_events t on t.event_name='turn.failed' and (t.session_id=b.session_id or exists (select 1 from spawn_remote_jobs j where j.task_id=b.id and t.execution_id='exec_'||j.job_id)) where t.recorded_at_ms >= b.created_at_ms and t.recorded_at_ms <= b.end_ms union all select b.id, 'controller_and_node_infra.mission_halted' from b join spawn_events m on m.session_id='session_control' and m.event_name='control.recorded' and m.kind->'detail'->'record'->>'type'='mission.halted' and m.kind->'detail'->'record'->>'id'=b.mission_id::text where m.recorded_at_ms >= b.created_at_ms and m.recorded_at_ms <= b.end_ms union all select b.id, 'controller_and_node_infra.execution_interrupted' from b join spawn_events x on x.session_id='session_control' and x.event_name='control.recorded' and x.kind->'detail'->'record'->>'type'='execution.interrupted' and (x.kind->'detail'->'record'->>'session_id'=b.session_id or x.kind->'detail'->'record'->>'agent_id'=b.agent_id) where x.recorded_at_ms >= b.created_at_ms and x.recorded_at_ms <= b.end_ms union all select b.id, 'controller_and_node_infra.agent_dead_letter' from b join spawn_remote_jobs j on j.task_id=b.id where j.kind='agent' and j.state='dead_letter' union all select b.id, 'controller_and_node_infra.gate_fallback_local' from b join spawn_remote_jobs j on j.task_id=b.id where j.kind='gate' and j.state='fallback_local'), ",
    "ev_agg as (select task_id, jsonb_object_agg(bucket, n) as m from (select task_id, bucket, count(*)::bigint as n from ev group by task_id, bucket) x group by task_id), ",
    "ev_total as (select task_id, count(*)::bigint as n from ev group by task_id), ",
    "resumes as materialized (select (e.kind->'detail'->'record'->>'id')::bigint as mission_id, e.recorded_at_ms as at_ms, e.kind->'detail'->'record'->>'by' as by from spawn_events e where e.session_id='session_control' and e.event_name='control.recorded' and e.kind->'detail'->'record'->>'type'='mission.resumed' and (e.kind->'detail'->'record'->>'id') ~ '^[0-9]+$' and e.recorded_at_ms >= $1) ",
    "select jsonb_build_object('task_id', b.id, 'mission_id', b.mission_id, 'mission_title', left(btrim(regexp_replace(coalesce(nullif(split_part(regexp_replace(ltrim(coalesce(b.mission_text,'')), '^(\\[workspace:(code|media|factory|general)\\]\\s*)+', ''), E'\\n', 1), ''), ''), '^#+\\s*', '')), 120), 'workspace_kind', coalesce(substring(ltrim(coalesce(b.mission_text,'')) from '^\\[workspace:(code|media|factory|general)\\](?:\\s|$)'), 'code'), 'accept_mode', coalesce(b.mission_accept,'unknown'), 'mission_state', coalesce(b.mission_state,'unknown'), 'task_type', case when b.mission_gated is null then 'unknown' when b.mission_gated and b.objective is not null then 'gated_objective' when b.mission_gated then 'gated_adhoc' when b.objective is not null then 'review_objective' else 'review_adhoc' end, 'raw_state', b.state, 'worker_kind', b.kind, 'created_at_ms', b.created_at_ms, 'candidate', b.candidate, 'quality_rejections', b.quality_rejections, 'accepted_at_ms', case when b.state='landed' then b.landed_at_ms when b.state='accepted' and b.mission_gated is false then b.review_accepted_at_ms else null end, ",
    "'outcome', case when b.mission_state is null or b.mission_gated is null then jsonb_build_object('outcome','unknown','gap','missing_mission') when b.state='landed' then case when b.landed_at_ms >= b.created_at_ms then jsonb_build_object('outcome','accepted','delivery_ms', b.landed_at_ms - b.created_at_ms) else jsonb_build_object('outcome','unknown','gap','missing_accepted_timestamp') end when b.state='accepted' and b.mission_gated then jsonb_build_object('outcome','in_flight') when b.state='accepted' then case when b.review_accepted_at_ms >= b.created_at_ms then jsonb_build_object('outcome','accepted','delivery_ms', b.review_accepted_at_ms - b.created_at_ms) else jsonb_build_object('outcome','unknown','gap','missing_accepted_timestamp') end when b.state in ('assigned','delivered','reported','revise','landing') then jsonb_build_object('outcome','in_flight') when b.state='cancelled' then jsonb_build_object('outcome','failed','reason', case when b.has_over_budget then 'over_budget' when b.has_aborted then 'gate_aborted' when b.reissued_out then 'delivery_reissued' when b.reassigned_out then 'reassigned' when b.cancel_by='spawn-migrate' then 'migration_cleanup' when coalesce(lower(b.cancel_reason),'') like '%solved on the base%' then 'already_solved_on_base' when b.last_gate_verdict='rejected' and b.last_gate_infra then 'infra_friction' when b.last_gate_verdict='rejected' or (b.last_review_accepted is false and b.last_review_quality is distinct from false and not (b.last_review_quality is null and coalesce(b.last_review_by,'')='remote-report-refused')) or b.quality_rejections > 0 then 'quality_rejected' when (b.last_gate_verdict in ('conflict','incompatible','aborted','no_room','host_fault','stale') and b.mission_state is distinct from 'dropped') or (b.last_review_accepted is false and (b.last_review_quality is false or (b.last_review_quality is null and coalesce(b.last_review_by,'')='remote-report-refused'))) then 'infra_friction' when b.mission_state='dropped' then 'mission_dropped' when b.cancel_by in ('human','owner') then 'manual_cancel' when b.cancel_by='spawn_supervisor' then 'supervisor_cancel' when b.cancel_by in ('spawn-integrate','spawn-dispatch') then 'system_cancel' else 'unknown' end) else jsonb_build_object('outcome','unknown','gap','unknown_task_state') end, ",
    "'actors', jsonb_build_object('human', coalesce(rs.human,0)+b.ctrl_human+coalesce(cm.human,0)+case when pred.ok and pred.by in ('human','owner') then 1 else 0 end, 'system', coalesce(rs.system,0)+b.ctrl_system+case when pred.ok and pred.by is not null and pred.by not in ('human','owner') then 1 else 0 end, 'ambiguous', coalesce(rs.ambiguous,0)+b.ctrl_ambiguous+coalesce(cm.ambiguous,0)+case when pred.ok and pred.by is null then 1 else 0 end), ",
    "'wall_clock_ms', jsonb_build_object('total_ms', b.end_ms - b.created_at_ms, 'dispatch_setup_ms', coalesce((w.by_bucket->>'dispatch_setup_ms')::bigint,0), 'agent_active_and_queue_ms', coalesce((w.by_bucket->>'agent_active_and_queue_ms')::bigint,0), 'reported_to_gated_ms', coalesce((w.by_bucket->>'reported_to_gated_ms')::bigint,0), 'gate_fault_backoff_ms', coalesce((w.by_bucket->>'gate_fault_backoff_ms')::bigint,0), 'post_accept_regate_ms', coalesce((w.by_bucket->>'post_accept_regate_ms')::bigint,0), 'drift_and_recovery_ms', coalesce((w.by_bucket->>'drift_and_recovery_ms')::bigint,0), 'post_reject_rework_ms', coalesce((w.by_bucket->>'post_reject_rework_ms')::bigint,0), 'reported_to_cancel_ms', coalesce((w.by_bucket->>'reported_to_cancel_ms')::bigint,0), 'accept_to_land_ms', coalesce((w.by_bucket->>'accept_to_land_ms')::bigint,0), 'other_stage_ms', coalesce((w.by_bucket->>'other_stage_ms')::bigint,0), 'unaccounted_ms', greatest(0, (b.end_ms - b.created_at_ms) - coalesce(w.sum_ms,0))::bigint), ",
    "'compute_ms', ", COMPUTE_OBJ, ", 'queue_ms', ", QUEUE_OBJ, ", 'job_counts', ", JOBS_OBJ, ", ",
    "'cost', jsonb_build_object('covered', coalesce(co.covered,false), 'input_tokens', coalesce(co.input_tokens,0), 'output_tokens', coalesce(co.output_tokens,0), 'cache_read_tokens', coalesce(co.cache_read_tokens,0), 'cache_write_tokens', coalesce(co.cache_write_tokens,0), 'total_tokens', coalesce(co.total_tokens,0), 'total_usd', co.total_usd), ",
    "'events', coalesce(ea.m,'{}'::jsonb) || jsonb_build_object('total', coalesce(et.n,0))) ",
    "from b left join wall w on w.task_id=b.id left join jobs j on j.task_id=b.id left join cost co on co.task_id=b.id left join ev_agg ea on ea.task_id=b.id left join ev_total et on et.task_id=b.id left join lateral (select count(*) filter (where r.by in ('human','owner'))::bigint as human, count(*) filter (where r.by is null)::bigint as ambiguous, count(*) filter (where r.by is not null and r.by not in ('human','owner'))::bigint as system from resumes r where r.mission_id=b.mission_id and r.at_ms >= b.created_at_ms and (b.closed_at_ms is null or r.at_ms <= b.closed_at_ms)) rs on true left join lateral (select count(*) filter (where c.principal='human')::bigint as human, count(*) filter (where c.principal='spawn')::bigint as ambiguous from spawn_commands c where c.session_id=b.session_id and c.principal in ('human','spawn') and c.created_at_ms >= b.created_at_ms and (b.closed_at_ms is null or c.created_at_ms <= b.closed_at_ms) and (select t2.id from mission_tasks t2 where t2.session_id=c.session_id and t2.created_at_ms <= c.created_at_ms and (t2.state in ('assigned','delivered','reported','revise','landing') or t2.updated_at_ms >= c.created_at_ms) order by (t2.delivered_at_ms is not null and t2.delivered_at_ms <= c.created_at_ms) desc, coalesce(t2.delivered_at_ms, t2.created_at_ms) desc, t2.id desc limit 1)=b.id) cm on true left join lateral (select r->>'by' as by, true as ok from spawn_events pe cross join lateral (select pe.kind->'detail'->'record' as r) x where pe.session_id='session_control' and pe.event_name='control.recorded' and pe.kind->'detail'->'record'->>'type'='task.cancelled' and pe.kind->'detail'->'record' ? 'reassigned_as' and pe.kind->'detail'->'record'->>'id'=b.reassign_of::text order by pe.id desc limit 1) pred on b.reassign_of is not null order by b.created_at_ms asc, b.id asc",
].concat()
});

static ACTIVITY_SQL: LazyLock<String> = LazyLock::new(|| {
    [
    "with ctrl as materialized (select e.kind->'detail'->'record' as r, e.kind->'detail'->'record'->>'type' as rec_type from spawn_events e where e.session_id='session_control' and e.event_name='control.recorded' and e.recorded_at_ms >= $1 and e.recorded_at_ms < $2), ",
    "ev as (select ", EV_BUCKET, " as bucket from ctrl e ", EV_WHERE, " union all select 'controller_and_node_infra.turn_failed' from spawn_events t where t.event_name='turn.failed' and t.recorded_at_ms >= $1 and t.recorded_at_ms < $2 union all select 'controller_and_node_infra.agent_dead_letter' from spawn_remote_jobs j where j.kind='agent' and j.state='dead_letter' and j.finished_at_ms >= $1 and j.finished_at_ms < $2 union all select 'controller_and_node_infra.gate_fallback_local' from spawn_remote_jobs j where j.kind='gate' and j.state='fallback_local' and j.finished_at_ms >= $1 and j.finished_at_ms < $2), ",
    "evm as (select coalesce(jsonb_object_agg(bucket,n),'{}'::jsonb) as m from (select bucket, count(*)::bigint as n from ev group by bucket) x), ",
    "evt as (select count(*)::bigint as n from ev), ",
    "jobs as (select ", JOB_COLS, " from spawn_remote_jobs j where j.finished_at_ms >= $1 and j.finished_at_ms < $2), ",
    "cost as (select count(*)::bigint as messages, count(distinct m.task_id)::bigint as covered_tasks, coalesce(sum(m.input_tokens),0)::bigint as input_tokens, coalesce(sum(m.output_tokens),0)::bigint as output_tokens, coalesce(sum(m.cache_read_tokens),0)::bigint as cache_read_tokens, coalesce(sum(m.cache_write_tokens),0)::bigint as cache_write_tokens, coalesce(sum(m.input_tokens+m.output_tokens+m.cache_read_tokens+m.cache_write_tokens),0)::bigint as total_tokens, round(sum(m.usd)::numeric,4)::float8 as total_usd from spawn_cost_messages m where m.at_ms >= $1 and m.at_ms < $2) ",
    "select jsonb_build_object('window_mode','activity_events','since_ms',$1,'until_ms',$2,'events',(select m from evm) || jsonb_build_object('total',(select n from evt)),'compute_ms',", COMPUTE_OBJ, ",'queue_ms',", QUEUE_OBJ, ",'job_counts',", JOBS_OBJ, ",'cost',(select jsonb_build_object('messages',messages,'covered_tasks',covered_tasks,'input_tokens',input_tokens,'output_tokens',output_tokens,'cache_read_tokens',cache_read_tokens,'cache_write_tokens',cache_write_tokens,'total_tokens',total_tokens,'total_usd',total_usd) from cost)) from jobs j",
].concat()
});

#[rustfmt::skip]
fn event_domains() -> Vec<(&'static str, Vec<&'static str>)> {
    EVENT_DOMAINS.split(';').map(|d| { let (n, ks) = d.split_once(':').unwrap(); (n, ks.split(',').collect()) }).collect()
}

fn rate(num: u64, den: u64) -> Option<f64> {
    (den > 0).then(|| {
        let n = f64::from(u32::try_from(num).unwrap_or(u32::MAX));
        let d = f64::from(u32::try_from(den).unwrap_or(u32::MAX));
        (n / d * 10_000.0).round() / 10_000.0
    })
}

fn inc(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.into()).or_insert(0) += 1;
}

fn sum_obj(dst: &mut BTreeMap<String, u64>, src: &Value) {
    for (k, v) in src.as_object().into_iter().flatten() {
        *dst.entry(k.clone()).or_insert(0) += v.as_u64().unwrap_or(0);
    }
}

#[rustfmt::skip]
fn pick(keys: &str, map: &BTreeMap<String, u64>) -> Value {
    Value::Object(keys.split_whitespace().map(|k| (k.into(), json!(map.get(k).copied().unwrap_or(0)))).collect())
}

#[rustfmt::skip]
fn empty_domains() -> BTreeMap<String, BTreeMap<String, u64>> {
    let mut m: BTreeMap<String, BTreeMap<String, u64>> = event_domains().into_iter().map(|(d, keys)| (d.to_string(), keys.into_iter().map(|k| (k.to_string(), 0)).collect())).collect();
    m.insert("unclassified".into(), BTreeMap::new());
    m
}

fn nest_events(flat: &Value) -> Value {
    let mut domains = empty_domains();
    let mut total = None;
    for (k, v) in flat.as_object().into_iter().flatten() {
        let n = v.as_u64().unwrap_or(0);
        if k == "total" {
            total = Some(n);
        } else {
            let (dom, key) = k.split_once('.').unwrap_or(("unclassified", k.as_str()));
            *domains
                .entry(dom.to_string())
                .or_default()
                .entry(key.to_string())
                .or_insert(0) += n;
        }
    }
    let mut obj = Map::new();
    for (d, _) in event_domains() {
        obj.insert(d.into(), json!(domains.remove(d).unwrap_or_default()));
    }
    let unclassified = domains.remove("unclassified").unwrap_or_default();
    for (d, m) in domains {
        obj.insert(d, json!(m));
    }
    obj.insert("unclassified".into(), json!(unclassified));
    let sum: u64 = obj
        .values()
        .filter_map(Value::as_object)
        .flat_map(|m| m.values())
        .filter_map(Value::as_u64)
        .sum();
    obj.insert("total".into(), json!(total.unwrap_or(sum)));
    Value::Object(obj)
}

fn nest_events_field(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut()
        && let Some(ev) = obj.remove("events")
    {
        obj.insert("events".into(), nest_events(&ev));
    }
    v
}

fn sum_events(dst: &mut BTreeMap<String, BTreeMap<String, u64>>, ev: &Value, total: &mut u64) {
    *total += ev["total"].as_u64().unwrap_or(0);
    for (dom, obj) in ev.as_object().into_iter().flatten() {
        if dom != "total" {
            let d = dst.entry(dom.clone()).or_default();
            for (k, v) in obj.as_object().into_iter().flatten() {
                *d.entry(k.clone()).or_insert(0) += v.as_u64().unwrap_or(0);
            }
        }
    }
}

fn events_json(evs: &BTreeMap<String, BTreeMap<String, u64>>, total: u64) -> (Value, u64) {
    let mut obj = Map::new();
    let domains = event_domains();
    for (d, _) in &domains {
        obj.insert((*d).into(), json!(evs.get(*d).cloned().unwrap_or_default()));
    }
    let unclassified = evs.get("unclassified").cloned().unwrap_or_default();
    let n: u64 = unclassified.values().sum();
    for (d, m) in evs {
        if d != "unclassified" && !domains.iter().any(|(name, _)| name == d) {
            obj.insert(d.clone(), json!(m));
        }
    }
    obj.insert("unclassified".into(), json!(unclassified));
    obj.insert("total".into(), json!(total));
    (Value::Object(obj), n)
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

#[derive(Default)]
struct CostAcc {
    covered: u64,
    tokens: BTreeMap<String, u64>,
    usd: BTreeMap<String, f64>,
}

#[rustfmt::skip]
impl CostAcc {
    fn add(&mut self, f: &Value) {
        let c = &f["cost"];
        if c["covered"].as_bool() == Some(true) { self.covered += 1; }
        for k in COST_TOKEN_KEYS.split_whitespace() { *self.tokens.entry(k.into()).or_insert(0) += c[k].as_u64().unwrap_or(0); }
        let usd = c["total_usd"].as_f64().unwrap_or(0.0);
        let key = match f["outcome"]["outcome"].as_str() { Some("accepted") => "landed_usd", Some("failed") => "cancelled_sunk_usd", Some("in_flight") => "in_flight_usd", _ => "" };
        let rework = if f["quality_rejections"].as_u64().unwrap_or(0) > 0 { "rework_tasks_usd" } else { "" };
        for k in ["total_usd", key, rework] { if !k.is_empty() { *self.usd.entry(k.into()).or_insert(0.0) += usd; } }
    }
    fn json(&self) -> Value {
        let mut m = Map::new();
        m.insert("covered_tasks".into(), json!(self.covered));
        for k in COST_TOKEN_KEYS.split_whitespace() { m.insert(k.into(), json!(self.tokens.get(k).copied().unwrap_or(0))); }
        for k in ["total_usd", "landed_usd", "cancelled_sunk_usd", "in_flight_usd", "rework_tasks_usd"] {
            m.insert(k.into(), json!(round4(self.usd.get(k).copied().unwrap_or(0.0))));
        }
        Value::Object(m)
    }
}

#[rustfmt::skip]
fn summarize_scope(facts: &[&Value]) -> (Value, BTreeMap<String, u64>) {
    let (mut acc, mut fail, mut inf, mut unk, mut cls) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut iv_t, mut amb_t, mut iv_e, mut auto_a) = (0u64, 0u64, 0u64, 0u64);
    let (mut durs, mut fails, mut gaps) = (Vec::new(), BTreeMap::new(), BTreeMap::new());
    let (mut wall, mut comp, mut queue, mut jobs, mut acts) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    let (mut evs, mut ev_total, mut cost) = (empty_domains(), 0u64, CostAcc::default());
    for f in facts {
        for (dst, key) in [(&mut wall, "wall_clock_ms"), (&mut comp, "compute_ms"), (&mut queue, "queue_ms"), (&mut jobs, "job_counts"), (&mut acts, "actors")] { sum_obj(dst, &f[key]); }
        sum_events(&mut evs, &f["events"], &mut ev_total);
        cost.add(f);
        let out = &f["outcome"];
        let (h, a) = (f["actors"]["human"].as_u64().unwrap_or(0), f["actors"]["ambiguous"].as_u64().unwrap_or(0));
        let closed = match out["outcome"].as_str() {
            Some("accepted") => { (acc, cls, auto_a) = (acc + 1, cls + 1, auto_a + u64::from(h == 0)); durs.extend(out["delivery_ms"].as_u64()); true }
            Some("failed") => {
                fail += 1;
                let r = out["reason"].as_str().unwrap_or("unknown");
                inc(&mut fails, r);
                if r == "unknown" { unk += 1; inc(&mut gaps, "unknown_failure_reason"); } else { cls += 1; }
                true
            }
            Some("in_flight") => { inf += 1; inc(&mut gaps, "in_flight"); false }
            _ => { unk += 1; inc(&mut gaps, out["gap"].as_str().unwrap_or("unknown")); false }
        };
        if closed && h > 0 { iv_t += 1; iv_e += h; }
        if closed && a > 0 { amb_t += 1; }
    }
    durs.sort_unstable();
    let pct = |p: usize| (!durs.is_empty()).then(|| durs[(p * durs.len()).div_ceil(100).max(1) - 1]);
    let (win, closed) = (u64::try_from(facts.len()).unwrap_or(u64::MAX), acc + fail);
    let total_ms = wall.get("total_ms").copied().unwrap_or(0);
    let accounted: u64 = WALL_KEYS.split_whitespace().filter(|k| !matches!(*k, "total_ms" | "unaccounted_ms")).map(|k| wall.get(k).copied().unwrap_or(0)).sum();
    let wall_gap_ms = i64::try_from(total_ms).unwrap_or(i64::MAX) - i64::try_from(accounted).unwrap_or(i64::MAX);
    let (events, unclassified_events) = events_json(&evs, ev_total);
    let s = json!({
        "window_tasks": win, "classified_tasks": cls, "closed_tasks": closed,
        "accepted_tasks": acc, "failed_tasks": fail, "in_flight_tasks": inf, "unknown_tasks": unk,
        "success_rate": rate(acc, closed), "delivery_samples": durs.len(),
        "delivery_p50_ms": pct(50), "delivery_p95_ms": pct(95),
        "intervened_tasks": iv_t, "autonomous_accepted_tasks": auto_a,
        "human_intervention_events": iv_e, "human_intervention_rate": rate(iv_t, closed),
        "ambiguous_intervened_tasks": amb_t, "ambiguous_intervention_rate": rate(amb_t, closed),
        "failure_reasons": fails,
        "actors": pick("human system ambiguous", &acts),
        "wall_clock_ms": pick(WALL_KEYS, &wall), "wall_gap_ms": wall_gap_ms,
        "compute_ms": pick(COMPUTE_KEYS, &comp), "queue_ms": pick(QUEUE_KEYS, &queue),
        "job_counts": pick(JOB_COUNT_KEYS, &jobs), "cost": cost.json(),
        "events": events, "unclassified_events": unclassified_events,
        "system_wasted_secs": comp.get("gate_completed_exec_ms").copied().unwrap_or(0) / 1000,
    });
    (s, gaps)
}

fn with_fields(extra: &[(&str, Value)], scope: Value) -> Value {
    let mut obj: Map<String, Value> = extra
        .iter()
        .map(|(k, v)| ((*k).into(), v.clone()))
        .collect();
    if let Value::Object(m) = scope {
        obj.extend(m);
    }
    Value::Object(obj)
}

fn summarize(
    since_ms: i64,
    until_ms: i64,
    mission_id: Option<i64>,
    facts: &[Value],
    activity: Option<&Value>,
) -> Value {
    let all_refs: Vec<&Value> = facts.iter().collect();
    let (overall, gaps) = summarize_scope(&all_refs);
    let (mut by_t, mut by_m) = (BTreeMap::new(), BTreeMap::new());
    for f in facts {
        by_t.entry(f["task_type"].as_str().unwrap_or("unknown"))
            .or_insert_with(Vec::new)
            .push(f);
        by_m.entry(f["mission_id"].as_i64().unwrap_or(0))
            .or_insert_with(Vec::new)
            .push(f);
    }
    let by_task_type: Vec<_> = by_t
        .into_iter()
        .map(|(k, g)| with_fields(&[("task_type", json!(k))], summarize_scope(&g).0))
        .collect();
    let mut ms: Vec<_> = by_m
        .into_iter()
        .map(|(mid, g)| {
            let (f0, s) = (g[0], summarize_scope(&g).0);
            let n = s["window_tasks"].as_u64().unwrap_or(0);
            let meta = [
                ("mission_id", json!(mid)),
                ("title", f0["mission_title"].clone()),
                ("workspace_kind", f0["workspace_kind"].clone()),
                ("accept_mode", f0["accept_mode"].clone()),
                ("mission_state", f0["mission_state"].clone()),
            ];
            (n, mid, with_fields(&meta, s))
        })
        .collect();
    ms.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let win = overall["window_tasks"].as_u64().unwrap_or(0);
    let cls = overall["classified_tasks"].as_u64().unwrap_or(0);
    let cov = rate(cls, win);
    let by_mission: Vec<_> = ms.into_iter().map(|(_, _, r)| r).collect();
    json!({
        "since_ms": since_ms, "until_ms": until_ms, "mission_id": mission_id,
        "window_mode": "cohort_created",
        "coverage": {
            "window_tasks": win, "classified_tasks": cls,
            "in_flight_tasks": overall["in_flight_tasks"], "unknown_tasks": overall["unknown_tasks"],
            "coverage_rate": cov, "target_coverage_rate": DELIVERY_COVERAGE_TARGET,
            "meets_target": cov.map(|r| r >= DELIVERY_COVERAGE_TARGET), "gaps": gaps,
        },
        "overall": overall, "by_task_type": by_task_type, "by_mission": by_mission,
        "activity_window": activity, "signal_limitations": SIGNAL_LIMITATIONS,
    })
}

/// Fold per-task delivery facts into the structured delivery outcome report JSON.
#[must_use]
pub fn summarize_delivery_outcomes(
    since_ms: i64,
    until_ms: i64,
    mission_id: Option<i64>,
    facts: &[Value],
) -> Value {
    summarize(since_ms, until_ms, mission_id, facts, None)
}

impl PostgresStore {
    /// Read per-task delivery outcome facts in `[since_ms, until_ms)` inside a read-only tx.
    pub fn delivery_outcome_tasks(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Vec<Value>, StoreError> {
        self.in_ro_tx(|tx| {
            let rows = tx
                .query(
                    DELIVERY_TASKS_SQL.as_str(),
                    &[&since_ms, &until_ms, &mission_id],
                )
                .map_err(|e| crate::backend(&e))?;
            Ok(rows.iter().map(|r| nest_events_field(r.get(0))).collect())
        })
    }

    /// Compute the delivery outcome report over `[since_ms, until_ms)` inside a read-only tx.
    pub fn delivery_outcome_report(
        &self,
        since_ms: i64,
        until_ms: i64,
        mission_id: Option<i64>,
    ) -> Result<Value, StoreError> {
        self.in_ro_tx(|tx| {
            let rows = tx
                .query(
                    DELIVERY_TASKS_SQL.as_str(),
                    &[&since_ms, &until_ms, &mission_id],
                )
                .map_err(|e| crate::backend(&e))?;
            let facts: Vec<Value> = rows.iter().map(|r| nest_events_field(r.get(0))).collect();
            let activity: Value = tx
                .query_one(ACTIVITY_SQL.as_str(), &[&since_ms, &until_ms])
                .map_err(|e| crate::backend(&e))?
                .get(0);
            let activity = nest_events_field(activity);
            Ok(summarize(
                since_ms,
                until_ms,
                mission_id,
                &facts,
                Some(&activity),
            ))
        })
    }
}
