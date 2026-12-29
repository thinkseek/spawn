//! Read model of the fleet for the dashboard.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! supervisor_attention_expr {
    () => {
        r"(case when (s.agent_id = 'agent_supervisor' or starts_with(s.agent_id, 'agent_resident_'))
               and not coalesce(s.live, false)
               and not (s.remote_job_id is not null and s.state = 'BLOCKED')
          then false
          when (s.agent_id = 'agent_supervisor' or starts_with(s.agent_id, 'agent_resident_'))
               and s.remote_job_id is null
               and not coalesce(t.event_name = 'message.received', false)
               and ot.tool_name is null
               and coalesce(sc.state, '') <> 'permission'
          then false
          else coalesce((p.observation ->> 'attention')::boolean,
                        s.remote_job_id is not null and s.state = 'BLOCKED', false)
     end)"
    };
}

macro_rules! supervisor_tag_inputs_sql {
    ($prefix:literal) => {
        concat!(
            r"(select coalesce(jsonb_agg(jsonb_build_object(
                     'id', c.id,
                     'key', c.idempotency_key,
                     'hash', t.hash,
                     'finished_at_ms', c.finished_at_ms,
                     'succeeded', c.succeeded,
                     'error', c.error) order by c.id), '[]'::jsonb)
                   from spawn_commands c
                   cross join lateral (
                     select min(substr(tag, length('",
            $prefix,
            r"') + 1)) as hash
                       from jsonb_array_elements_text(
                              case when jsonb_typeof(c.action -> 'tags') = 'array'
                                   then c.action -> 'tags' else '[]'::jsonb end) tag
                      where starts_with(tag, '",
            $prefix,
            r"')) t
                  where c.session_id = s.session_id and c.principal = 'spawn-dispatch'
                    and c.action ->> 'type' = 'input' and t.hash is not null
                    and c.id > coalesce(born.command_id, 0))"
        )
    };
}

pub(crate) const FLEET_BOARD: &str = concat!(
    r"
select coalesce(jsonb_agg(row_to_json(a) order by a.role_rank, a.session_id), '[]'::jsonb)
from (
  select
    s.session_id,
    s.agent_id,
    case when s.agent_id = 'agent_supervisor' then 'supervisor'
         when s.agent_id = 'agent_rsi' then 'rsi'
         else 'worker' end as role,
    case when s.agent_id = 'agent_supervisor' then 0
         when s.agent_id = 'agent_rsi' then 2 else 1 end as role_rank,
    s.engine,
    s.live,
    s.execution_id,
    s.watched, s.vouch, s.as_of_ms, s.terminal, s.remote_job_id,
    (s.vouch -> 'authority') || jsonb_build_object('driver', s.vouch -> 'driver') as authority,
    s.started_at_ms,
    s.ended_at_ms,
    s.launch,
    case when s.ended_at_ms is not null and s.remote_job_id is null then
      (select jsonb_build_object(
                'cause', x.kind -> 'detail' ->> 'cause',
                'exit_code', (x.kind -> 'detail' ->> 'exit_code')::integer,
                'signal', (x.kind -> 'detail' ->> 'signal')::integer,
                'evidence', x.kind -> 'detail' ->> 'evidence')
         from spawn_events x
        where s.execution_id is not null
          and x.session_id = s.session_id and x.execution_id = s.execution_id
          and x.event_name = 'execution.ended' and x.source = 'bridge'
        order by x.id limit 1)
    end as ended,
    case when s.live then
      (select max(e.recorded_at_ms) from spawn_events e
        where e.session_id = s.session_id
          and e.event_name = 'execution.end_stalled' and e.execution_id = s.execution_id)
    end as end_stalled_at_ms,
    case when dt.id is not null then jsonb_build_object('id', dt.id, 'may_reassign', spawn_task_may_reassign(dt.id)) end as delivered_task,
    case when starts_with(s.agent_id, 'agent_resident_')
              and not coalesce(s.live, false)
              and s.remote_job_id is null
              and coalesce(s.state, 'UNKNOWN') = 'UNKNOWN'
         then 'WAITING'
         else coalesce(s.state, 'UNKNOWN') end as state,
    case when s.remote_job_id is not null and s.state='BLOCKED'
         then jsonb_build_object('state',s.state,'human_question',s.reason,'based_on_seq',coalesce(s.last_session_seq,0),
                                 'attention',true,'needs_human',1.0::float8)
         else p.observation end as judgement,
    p.observation_at_ms as judged_at_ms,
    ",
    supervisor_attention_expr!(),
    r" as attention,
    case when s.remote_job_id is not null then s.started_at_ms
         when p.observation_event_id is not null then
           (select j.recorded_at_ms from agent_judgements j
             where j.session_id = s.session_id
               and j.recorded_at_ms > coalesce((
                     select k.recorded_at_ms from agent_judgements k
                      where k.session_id = s.session_id and k.state is distinct from s.state
                      order by k.recorded_at_ms desc limit 1), 0)
             order by j.recorded_at_ms asc limit 1)
    end as state_since_ms,
    case when p.observation_event_id is not null and ",
    supervisor_attention_expr!(),
    r" then
      (select j.recorded_at_ms from agent_judgements j
        where j.session_id = s.session_id
          and j.recorded_at_ms > coalesce((
                select k.recorded_at_ms from agent_judgements k
                 where k.session_id = s.session_id
                   and not coalesce((k.observation ->> 'attention')::boolean, false)
                 order by k.recorded_at_ms desc limit 1), 0)
        order by j.recorded_at_ms asc limit 1)
    end as attention_since_ms,
    (select left(coalesce(c.action ->> 'prompt', c.action ->> 'text'), 600)
       from spawn_commands c
      where c.session_id = s.session_id
        and c.principal not in ('spawn-dispatch', 'spawn-liveness')
        and coalesce(c.action ->> 'prompt', c.action ->> 'text') is not null
      order by c.id desc limit 1) as task,
    jsonb_build_object(
      'current_tool', ot.tool_name,
      'current_tool_at_ms', ot.started_at_ms,
      'current_tool_summary', ot.summary,
      'jobs', coalesce(jb.jobs, '[]'::jsonb),
      'last_event_name', le.event_name,
      'last_event_at_ms', case when s.remote_job_id is not null
                               then greatest(le.recorded_at_ms, (s.vouch ->> 'vouched_at_ms')::bigint, s.started_at_ms)
                               else le.recorded_at_ms end,
      'screen_state', sc.state,
      'screen_seq', sc.session_seq,
      'screen_at_ms', sc.recorded_at_ms,
      'turn_open', case when s.remote_job_id is not null then s.state = 'WORKING' when s.live then coalesce(t.event_name = 'message.received', false) end,
      'turn_at_ms', case when s.remote_job_id is not null then s.started_at_ms else t.recorded_at_ms end,
      'turn_seq', t.session_seq,
      'event_count', coalesce(p.event_count, 0),
      'tool_calls', coalesce(p.tool_calls, 0),
      'executions', coalesce(p.executions, 0)
    ) as activity
  from spawn_agent_runtime s
  left join spawn_session_state p on p.session_id = s.session_id and s.remote_job_id is null
  left join (
    select distinct on (k.session_id, k.agent_id) k.session_id, k.agent_id, k.id
      from mission_tasks k
     where k.state = 'delivered'
     order by k.session_id, k.agent_id, k.id desc) dt
    on dt.agent_id = s.agent_id and dt.session_id = s.session_id
  left join (
    select j.session_id, j.execution_id,
           jsonb_agg(jsonb_build_object(
             'id', j.job_id, 'kind', j.job_kind, 'started_at_ms', j.started_at_ms,
             'age_ms', spawn_now_ms() - j.started_at_ms) order by j.session_seq) as jobs
      from agent_open_jobs j
     group by j.session_id, j.execution_id) jb
    on s.live and jb.session_id = s.session_id and jb.execution_id = s.execution_id
  left join lateral (
    select e.event_name, e.recorded_at_ms, e.session_seq from spawn_events e
     where s.live and s.remote_job_id is null and e.session_id = s.session_id and e.execution_id = s.execution_id
       and e.event_name in ('message.received', 'turn.stopped', 'turn.failed')
     order by e.session_seq desc limit 1) t on true
  left join lateral (
    select o.tool_name, o.started_at_ms, e.kind -> 'detail' ->> 'summary' as summary
      from agent_open_tools o
      join spawn_events e on e.session_id = o.session_id and e.session_seq = o.session_seq
     where s.live and s.remote_job_id is null and coalesce(p.tool_calls, 0) > 0
       and o.session_id = s.session_id and o.execution_id = s.execution_id
       and o.session_seq > coalesce(t.session_seq, 0)
     order by o.session_seq desc limit 1) ot on true
  left join lateral (
    select e.event_name, e.recorded_at_ms from spawn_events e
     where e.session_id = s.session_id and e.source <> 'observer'
     order by e.session_seq desc limit 1) le on true
  left join lateral (
    select e.kind -> 'detail' ->> 'state' as state, e.session_seq, e.recorded_at_ms
      from spawn_events e
     where s.live and s.remote_job_id is null and e.session_id = s.session_id and e.event_name = 'screen.observed'
       and e.execution_id = s.execution_id
     order by e.id desc limit 1) sc on true
) a"
);

pub(crate) const FLEET_HEALTH: &str = r"
with
  now as materialized (select spawn_now_ms() as ms),
  recent_human as materialized (
    select c.id, c.principal, c.session_id, c.action, c.created_at_ms, c.finished_at_ms, c.succeeded
      from spawn_commands c, now
     where c.principal in ('human', 'spawn')
       and c.created_at_ms >= now.ms - 86400000 and c.created_at_ms < now.ms),
  human_marked as (
    select w.id, w.principal, w.session_id, w.action, w.created_at_ms,
           not coalesce(lag(w.succeeded) over k is false and lag(w.finished_at_ms) over k <= w.created_at_ms
                        and w.created_at_ms - lag(w.finished_at_ms) over k <= 3600000, false) as starts
      from (select * from recent_human union all
            select p.id, p.principal, p.session_id, p.action, p.created_at_ms, p.finished_at_ms, p.succeeded
              from (select principal, session_id, action, min(id) as first_id from recent_human group by 1, 2, 3) g
             cross join lateral (select c.id, c.principal, c.session_id, c.action, c.created_at_ms, c.finished_at_ms, c.succeeded
                                   from spawn_commands c
                                  where c.session_id = g.session_id and c.principal = g.principal and c.id < g.first_id and c.action = g.action
                                  order by c.id desc limit 1) p) w
    window k as (partition by w.principal, w.session_id, w.action order by w.id)),
  human_intents_24h as materialized (
    select count(*) as n
      from (select 1 from (select m.principal, m.session_id, m.action, m.created_at_ms,
                                  sum(case when m.starts then 1 else 0 end) over (partition by m.principal, m.session_id, m.action order by m.id) as chain
                             from human_marked m) c, now
             group by principal, session_id, action, chain, now.ms
            having min(created_at_ms) >= now.ms - 86400000 and min(created_at_ms) < now.ms) x),
  decided as (
    select t.tier, sum(t.n)::bigint as n
      from (
        select case when j.observation ->> 'judge' = 'rules' then 'rules' else 'model' end as tier, count(*) as n
          from agent_judgements j, now
         where j.recorded_at_ms >= now.ms - 86400000 and j.recorded_at_ms < now.ms
         group by 1
        union all
        select case c.principal when 'spawn-dispatch' then 'dispatcher'
                                when 'spawn_supervisor' then 'supervisor'
                                when 'spawn-liveness' then 'liveness'
                                else c.principal end as tier, count(*) as n
          from spawn_commands c, now
         where c.principal not in ('human', 'spawn')
           and c.created_at_ms >= now.ms - 86400000 and c.created_at_ms < now.ms
         group by 1
        union all
        select 'human' as tier, n from human_intents_24h where n > 0
      ) t
     group by t.tier),
  hour as materialized (
    select j.observation
      from agent_judgements j, now
     where j.recorded_at_ms > now.ms - 3600000),
  live_ms as (
    select coalesce(sum(greatest(0,
             least(coalesce(x.ended_at_ms, now.ms), now.ms)
             - greatest(x.started_at_ms, now.ms - 86400000))), 0)::float8 as ms
      from agent_executions x, now
     where coalesce(x.ended_at_ms, now.ms) > now.ms - 86400000),
  intervened as (
    select (select n from human_intents_24h)
         + (select count(*) from spawn_interventions v
             where v.kind <> 'command'
               and v.at_ms >= (select ms from now) - 86400000 and v.at_ms < (select ms from now)) as n),
  events as materialized (
    select e.event_name from spawn_events e, now
     where e.event_name in ('tool.started', 'tool.failed', 'turn.failed')
       and e.recorded_at_ms > now.ms - 3600000),
  status as materialized (
    select live, coalesce(state, 'UNKNOWN') as state
      from agent_status)
select jsonb_build_object(
  'generated_at_ms', (select ms from now),
  'agents_total', (select count(*) from status),
  'live', (select count(*) from status where live),
  'by_state', (select coalesce(jsonb_object_agg(state, n), '{}'::jsonb)
                 from (select state, count(*) as n
                         from status group by 1) t),
  'gate_room', (select coalesce(jsonb_agg(jsonb_build_object(
                   'mission', m.id, 'text', left(m.text, 200), 'task', m.gate_room_task,
                   'since_ms', m.gate_room_since_ms, 'last_ms', m.gate_room_last_ms,
                   'waits', m.gate_room_waits, 'escalated', m.gate_room_escalated)
                   order by m.id), '[]'::jsonb)
                  from mission_missions m
                 where m.gate is not null
                   and (m.state in ('open', 'active') or m.gate_room_task is not null)),
  'last_hour', jsonb_build_object(
    'judgements', (select count(*) from hour),
    'by_judge', (select coalesce(jsonb_object_agg(judge, n), '{}'::jsonb)
                   from (select coalesce(observation ->> 'judge', 'unknown') as judge, count(*) as n
                           from hour group by 1) t),
    'judge_unavailable', (select count(*) from hour
                           where observation ->> 'reason' = 'JUDGE_UNAVAILABLE'),
    'model_latency_p50_ms', (select percentile_cont(0.5) within group
                               (order by (observation ->> 'latency_ms')::float8)
                               from hour where observation ? 'latency_ms'),
    'disagreements', (select count(*) from hour
                       where observation ? 'rules_state'
                         and observation ->> 'rules_state' is distinct from observation ->> 'state'),
    'tool_calls', (select count(*) from events where event_name = 'tool.started'),
    'failures', (select count(*) from events where event_name in ('tool.failed', 'turn.failed'))
  ),
  'ladder_24h', jsonb_build_object('rules', 0, 'model', 0, 'dispatcher', 0, 'supervisor', 0,
                                   'liveness', 0, 'human', 0)
                || (select coalesce(jsonb_object_agg(tier, n), '{}'::jsonb) from decided),
  'agent_hours_24h', (select ms / 3600000.0 from live_ms),
  'interventions_24h', (select n from intervened),
  'agent_ms_24h', (select round(ms)::bigint from live_ms),
  'human_per_agent_hour', (select case when l.ms > 0
                              then ((i.n * 7200000000 + l.ms::bigint) / (2 * l.ms::bigint))::float8 / 1000
                              end from live_ms l, intervened i)
)";

pub(crate) const HOME_LIVENESS_24H: &str = r"
with now as (select spawn_now_ms() as ms)
select (select ms from now) as now_ms,
       (select count(*)
          from spawn_commands c
         where c.principal in ('spawn-liveness', 'liveness')
           and c.created_at_ms >= (select ms from now) - 86400000
           and c.created_at_ms < (select ms from now)) as restarts_24h";

pub(crate) const DISPATCH_FACTS: &str = concat!(
    r"
select coalesce(jsonb_agg(row_to_json(w) order by w.session_id), '[]'::jsonb)
from (
  select
    s.session_id,
    s.agent_id,
    s.live,
    s.execution_id,
    s.watched,
    ec.cause as end_cause,
    p.observation - 'evidence' as observation,
    p.observation_event_id,
    p.observation_at_ms,
    ev.evidence_seq,
    coalesce(tn.ended, false) as turn_ended,
    tn.seq as turn_seq,
    ck.commit as checkpoint,
    coalesce(jb.jobs, '[]'::jsonb) as jobs,
    ep.id as episode,
    ep.action ->> 'type' as episode_action,
    exists (select 1 from spawn_commands c
             where c.session_id = s.session_id
               and c.state not in ('finished', 'failed', 'cancelled')) as open_command,
    greatest(
      (select max(r.recorded_at_ms) from spawn_events r
        where r.session_id = 'session_control' and r.event_name = 'control.recorded'
          and r.kind -> 'detail' -> 'record' ->> 'type' = 'execution.cleared'
          and r.kind -> 'detail' -> 'record' ->> 'session_id' = s.session_id),
      (select max(c.finished_at_ms) from spawn_commands c
        where c.session_id = s.session_id and c.principal = 'spawn-liveness'
          and c.succeeded = true and c.created_at_ms > spawn_now_ms() - 86400000)
    ) as last_liveness_recovery_ms,
    coalesce(mo.model, 'default') as model,
    s.engine,
    case when mo.engine <> 'claude' then mo.launch_model end as model_label,
    (select coalesce(jsonb_agg(jsonb_build_object(
              'id', c.id,
              'key', c.idempotency_key,
              'created_at_ms', c.created_at_ms,
              'finished_at_ms', c.finished_at_ms,
              'succeeded', c.succeeded,
              'error', c.error) order by c.id), '[]'::jsonb)
       from spawn_commands c
      where c.session_id = s.session_id and c.principal = 'spawn-dispatch'
        and (c.created_at_ms > spawn_now_ms() - 86400000
             or c.idempotency_key like 'deliver-%'
             or starts_with(c.idempotency_key, 'restart-')
             or starts_with(c.idempotency_key, 'cancel-notice-')
             or starts_with(c.idempotency_key, 'cancel-stop-')
             or (starts_with(c.idempotency_key, 'stop-')
                 and strpos(c.idempotency_key, '-retry-') > 0
                 and exists (select 1 from spawn_commands k
                              where k.session_id = c.session_id
                                and k.principal = 'spawn-dispatch'
                                and starts_with(k.idempotency_key, 'cancel-stop-')
                                and '-' || split_part(substr(c.idempotency_key, 6), '-retry-', 1)
                                    = right(k.idempotency_key,
                                            length(split_part(substr(c.idempotency_key, 6),
                                                              '-retry-', 1)) + 1)))
             or starts_with(c.idempotency_key, 'drift-')
             or starts_with(c.idempotency_key, 'unpause-')
             or starts_with(c.idempotency_key, 'dispatch-idle-reminder-')
             or c.idempotency_key = 'dispatch-resume-' || coalesce(s.execution_id, 'none')
             or c.idempotency_key = 'dispatch-nudge-' || s.session_id || '-' || coalesce(ep.id, 0)
             or starts_with(c.idempotency_key,
                            'dispatch-nudge-' || s.session_id || '-' || coalesce(ep.id, 0)
                            || '-retry-'))) as dispatched,
    (select coalesce(jsonb_agg(jsonb_build_object(
              'id', c.id,
              'key', c.idempotency_key,
              'principal', c.principal,
              'action', c.action ->> 'type',
              'created_at_ms', c.created_at_ms,
              'finished_at_ms', c.finished_at_ms,
              'succeeded', c.succeeded,
              'error', c.error) order by c.id), '[]'::jsonb)
       from spawn_commands c
      where s.live and c.session_id = s.session_id
        and c.action ->> 'type' in ('stop', 'discard')
        and c.id > (select (e.kind -> 'detail' ->> 'command_id')::bigint
                      from spawn_events e
                     where e.session_id = s.session_id
                       and e.execution_id = s.execution_id
                       and e.event_name = 'execution.started'
                     order by e.id limit 1)) as stops,
    case when s.session_id = 'session_supervisor' then
      (select coalesce(jsonb_agg(distinct tag), '[]'::jsonb)
         from spawn_commands c, jsonb_array_elements_text(c.action -> 'tags') tag
        where c.session_id = s.session_id and c.principal = 'spawn-dispatch'
          and c.succeeded and jsonb_typeof(c.action -> 'tags') = 'array')
    else '[]'::jsonb end as told,
    ld.idempotency_key as last_delivery,
    case when s.session_id in (select r.session_id from spawn_commands r
                                where r.principal = 'spawn-dispatch'
                                  and r.idempotency_key like 'dispatch-resume-%')
      then (select count(*) from agent_executions x
       join spawn_commands c on c.id = x.command_id
      where x.session_id = s.session_id and c.principal = 'spawn-dispatch'
        and c.idempotency_key like 'dispatch-resume-%' and c.succeeded
        and x.started_at_ms > (select coalesce(max(h.started_at_ms), 0)
                                 from agent_executions h
                                where h.session_id = s.session_id and not ",
    died_young!("h"),
    r")
        and ",
    died_young!("x"),
    r") else 0 end as resumed_young,
    case when s.session_id = 'session_supervisor' then jsonb_build_object(
      'start', born.command_id,
      'given', born.charter,
      'inputs', ",
    supervisor_tag_inputs_sql!("charter "),
    r",
      'compacted', (select max(e.id) from spawn_events e
                     where e.session_id = s.session_id and e.event_name = 'session.compacted'
                       and e.id > coalesce(born.native_event, 0)),
      'contexts', ",
    supervisor_tag_inputs_sql!("context "),
    r")
    end as charter,
    (select max(r.id) from spawn_events r
      where r.session_id = 'session_control' and r.event_name = 'control.recorded'
        and r.kind -> 'detail' -> 'record' ->> 'type' = 'execution.interrupted'
        and r.kind -> 'detail' -> 'record' ->> 'session_id' = s.session_id
        and r.kind -> 'detail' -> 'record' ->> 'execution_id' = s.execution_id)
      as recovered,
    case when s.session_id in (select r.session_id from spawn_commands r
                                where r.principal = 'spawn-dispatch'
                                  and r.idempotency_key like 'dispatch-resume-%')
      then (select jsonb_build_object(
              'execution_id', x.execution_id,
              'command_id', c.id,
              'ended_at_ms', x.ended_at_ms,
              'evidence', (select e.kind -> 'detail' ->> 'evidence' from spawn_events e
                            where e.session_id = x.session_id
                              and e.execution_id = x.execution_id
                              and e.event_name = 'execution.ended' and e.source = 'bridge'
                            order by e.id limit 1),
              'error', c.error)
       from agent_executions x
       join spawn_commands c on c.id = x.command_id
      where x.session_id = s.session_id and c.principal = 'spawn-dispatch'
        and c.idempotency_key like 'dispatch-resume-%'
        and ",
    lost_before_ready!("x"),
    r"
        and x.started_at_ms > (select coalesce(max(h.started_at_ms), 0)
                                 from agent_executions h
                                where h.session_id = s.session_id and not ",
    died_young!("h"),
    r" and not ",
    lost_before_ready!("h"),
    r")
      order by x.started_at_ms desc, x.execution_id desc limit 1) else null end as failed_resume
  from spawn_agent_runtime s
  left join spawn_session_state p on p.session_id = s.session_id and s.remote_job_id is null
  left join lateral (
    select (select x.kind -> 'detail' ->> 'cause'
              from spawn_events x
             where x.session_id = st.session_id
               and x.execution_id = st.execution_id
               and x.event_name = 'execution.ended' and x.source = 'bridge'
             order by x.id limit 1) as cause
      from spawn_events st
     where s.remote_job_id is null
       and st.session_id = s.session_id
       and st.event_name = 'execution.started'
     order by st.recorded_at_ms desc, st.execution_id desc limit 1) ec on true
  left join lateral (
    select e.session_seq as evidence_seq
      from spawn_events e
     where e.session_id = s.session_id
       and e.source <> 'observer'
       and e.event_name not in ('artifact.committed', 'artifact.branch_recreated',
                                'merge.conflicted', 'message.acted',
                                'archive.failed', 'archive.resumed')
       and coalesce(e.kind -> 'detail' ->> 'step', '') <> 'waiting'
     order by e.session_seq desc limit 1) ev on true
  left join lateral (
    select e.event_name in ('turn.stopped', 'turn.failed') as ended,
           e.session_seq as seq
      from spawn_events e
     where s.execution_id is not null
       and e.session_id = s.session_id
       and e.execution_id = s.execution_id
       and e.event_name in ('message.received', 'turn.stopped', 'turn.failed')
     order by e.session_seq desc limit 1) tn on true
  left join lateral (
    select e.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
      from spawn_events e
     where e.agent_id = s.agent_id
       and e.event_name = 'artifact.committed'
     order by e.id desc limit 1) ck on true
  left join lateral (
    select e.kind -> 'detail' ->> 'model' as model,
           e.kind -> 'detail' ->> 'engine' as engine,
           e.kind -> 'detail' -> 'launch' ->> 'model' as launch_model
      from spawn_events e
     where s.remote_job_id is null
       and e.session_id = s.session_id
       and e.event_name = 'execution.started'
     order by e.session_seq desc limit 1) mo on true
  left join (
    select j.session_id, j.execution_id,
           jsonb_agg(jsonb_build_object(
             'id', j.job_id, 'kind', j.job_kind, 'event_id', j.event_id,
             'started_at_ms', j.started_at_ms,
             'age_ms', spawn_now_ms() - j.started_at_ms) order by j.session_seq) as jobs
      from agent_open_jobs j
     group by j.session_id, j.execution_id) jb
    on s.live and jb.session_id = s.session_id and jb.execution_id = s.execution_id
  left join (
    select distinct on (c.session_id) c.session_id, c.idempotency_key
      from spawn_commands c
     where c.principal = 'spawn-dispatch'
       and c.idempotency_key like 'deliver-%'
       and (c.succeeded is distinct from false or position($1 in coalesce(c.error, '')) > 0)
     order by c.session_id, c.id desc) ld on ld.session_id = s.session_id
  left join lateral (select c.id as command_id, c.action ->> 'charter' as charter,
                            n.id as native_event
     from spawn_events n
     join spawn_events x on x.session_id = n.session_id and x.event_name = 'execution.started'
                        and x.execution_id = n.execution_id
     join spawn_commands c on c.id = (x.kind -> 'detail' ->> 'command_id')::bigint
    where s.session_id = 'session_supervisor'
      and n.session_id = s.session_id and n.event_name = 'session.native_started'
      and n.kind -> 'detail' ->> 'native_session_id' =
          (select l.kind -> 'detail' ->> 'native_session_id' from spawn_events l
            where l.session_id = s.session_id and l.event_name = 'session.native_started'
            order by l.id desc limit 1)
    order by n.id limit 1) born on true
  left join lateral (select c.id, c.action from spawn_commands c
     where c.session_id = s.session_id
       and (c.principal <> 'spawn-dispatch'
            or (c.idempotency_key like 'deliver-%'
                and (c.succeeded is distinct from false
                     or position($1 in coalesce(c.error, '')) > 0)))
     order by c.id desc limit 1) ep on true
  where s.agent_id like 'agent\_worker\_%' or s.agent_id like 'agent\_resident\_%'
     or s.session_id = 'session_supervisor'
) w"
);

pub(crate) const SESSION_JUDGEMENTS: &str =
    "select coalesce(jsonb_agg(row_to_json(j) order by j.session_seq desc), '[]'::jsonb)
                   from (select session_seq, recorded_at_ms, observation
                           from agent_judgements where session_id = $1
                          order by session_seq desc limit $2) j";

pub(crate) const SESSION_COMMANDS: &str =
    "select coalesce(jsonb_agg(row_to_json(c) order by c.command_id desc), '[]'::jsonb)
                   from (select k.id as command_id, k.principal, k.action ->> 'type' as action,
                                left(coalesce(k.action ->> 'prompt', k.action ->> 'text',
                                              k.action ->> 'key'), 600) as text,
                                k.state, k.succeeded, k.error, k.created_at_ms, k.finished_at_ms,
                                exists (select 1 from spawn_events w
                                         where w.session_id = k.session_id and w.source = 'bridge'
                                           and w.source_event_id = 'cmd_' || k.id || ':waiting')
                                  as waiting,
                                spawn_command_message(k.id, k.session_id, k.action, k.state, k.succeeded,
                                                      k.created_at_ms, k.finished_at_ms, $3,
                                                      m.marked_from, m.now_ms)
                                  - 'tracked' - 'due_ms' - 'typed' - 'ended'
                                  - 'later_taken' - 'later_taken_at_ms' as message
                           from spawn_commands k,
                                (select spawn_messages_marked_from() as marked_from,
                                        spawn_now_ms() as now_ms offset 0) m
                          where k.session_id = $1
                          order by k.id desc limit $2) c";

pub(crate) const UNTOLD_MERGES: &str = "
select coalesce(jsonb_agg(m.file order by m.file), '[]'::jsonb)
  from (select distinct f.file
          from spawn_events e,
               jsonb_array_elements_text(coalesce(e.kind -> 'detail' -> 'files', '[]'::jsonb)) f(file)
         where e.session_id = $1 and e.event_name = 'artifact.committed'
           and e.kind -> 'detail' ->> 'reason' = 'base_merged'
           and e.session_seq > coalesce(
                 (select max(t.session_seq)
                    from spawn_events t
                    join spawn_commands c on c.id = (t.kind -> 'detail' ->> 'command_id')::bigint
                   where t.session_id = $1 and t.event_name = 'command.step'
                     and t.kind -> 'detail' ->> 'step' = 'typed'
                     and c.principal = 'spawn-dispatch'
                     and c.idempotency_key like 'deliver-%'), 0)) m";

pub(crate) const TOLD_AT: &str = r"
select coalesce(jsonb_object_agg(t.tag, t.at_ms), '{}'::jsonb)
  from (select tag, min(coalesce(c.finished_at_ms, c.created_at_ms)) as at_ms
          from spawn_commands c
         cross join lateral jsonb_array_elements_text(
                 case when jsonb_typeof(c.action -> 'tags') = 'array'
                      then c.action -> 'tags' else '[]'::jsonb end) tag
         where c.session_id = $1 and c.principal = 'spawn-dispatch' and c.succeeded
           and tag = any($2)
         group by tag) t";

pub(crate) const LATEST_TURN: &str = r"
select jsonb_build_object(
  'transcript', (select e.kind -> 'detail' ->> 'transcript_path' from spawn_events e
                  where e.session_id = $1 and e.event_name = 'session.native_started'
                    and e.kind -> 'detail' ->> 'transcript_path' is not null
                  order by e.session_seq desc limit 1),
  'workspace', (select e.kind -> 'detail' ->> 'workspace' from spawn_events e
                 where e.session_id = $1 and e.event_name = 'execution.started'
                 order by e.session_seq desc limit 1),
  'turn_ended_at_ms', (select e.recorded_at_ms from spawn_events e
                        where e.session_id = $1
                          and e.event_name in ('turn.stopped', 'turn.failed')
                        order by e.session_seq desc limit 1))";

impl PostgresStore {
    /// When each of `tags` was first delivered into `session` (`TOLD_AT`).
    pub fn told_at(&self, session: &str, tags: &[String]) -> Result<Value, StoreError> {
        self.query_json(TOLD_AT, &[&session, &tags])
    }

    /// `session`'s transcript, workspace and latest turn's end
    pub fn latest_turn(&self, session: &str) -> Result<Value, StoreError> {
        self.query_json(LATEST_TURN, &[&session])
    }

    /// Files main's merges changed in `session`'s branch since the last
    pub fn untold_merges(&self, session: &str) -> Result<Vec<String>, StoreError> {
        let files = self.query_json(UNTOLD_MERGES, &[&session])?;
        Ok(serde_json::from_value(files).unwrap_or_default())
    }

    /// Facts for the dispatcher, as JSON rows.
    pub fn dispatch_facts(&self) -> Result<Value, StoreError> {
        self.query_json(DISPATCH_FACTS, &[&spawn_core::bridge::MAY_HAVE_TYPED])
    }

    /// Every session with its judgement, task and activity, supervisor first.
    pub fn fleet_board(&self) -> Result<Value, StoreError> {
        self.query_json(FLEET_BOARD, &[])
    }

    /// Fleet health and the decision ladder over the last hour and day.
    pub fn fleet_health(&self) -> Result<Value, StoreError> {
        self.query_json(FLEET_HEALTH, &[])
    }

    /// The database clock and the `spawn-liveness` restarts in the last 24 h.
    pub fn home_liveness_24h(&self) -> Result<(i64, i64), StoreError> {
        let row = self.query_one(HOME_LIVENESS_24H, &[])?;
        Ok((row.get(0), row.get(1)))
    }

    /// One session's judgements, newest first, with the evidence each saw.
    pub fn judgements_json(&self, session: &str, limit: u32) -> Result<Value, StoreError> {
        self.query_json(SESSION_JUDGEMENTS, &[&session, &i64::from(limit)])
    }

    /// Commands into one session, newest first, with who sent them.
    pub fn commands_json(
        &self,
        session: &str,
        limit: u32,
        bound_ms: i64,
    ) -> Result<Value, StoreError> {
        self.query_json(SESSION_COMMANDS, &[&session, &i64::from(limit), &bound_ms])
    }
}
