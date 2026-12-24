//! Alert ledger reads (`spawn_alerts`), control/mirror feeds, and alert transitions.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

pub(crate) const MISSION_SOURCES: &str = "select coalesce(jsonb_agg(jsonb_build_object( \
    'mission', id, 'sources', sources) order by id), '[]'::jsonb) \
    from mission_missions where state in ('open', 'active')";

pub(crate) const MISSION_GATES: &str = "select coalesce(jsonb_agg(jsonb_build_object( \
    'mission', id, 'gate', gate, 'source', sources ->> 0) order by id), '[]'::jsonb) \
    from mission_missions where state in ('open', 'active')";

pub(crate) const GATE_JOBS: &str = "select coalesce(jsonb_agg(jsonb_build_object( \
    'task', j.task_id, 'job', j.job_id, 'state', j.state, 'node_id', j.node_id, \
    'enqueued_at_ms', j.enqueued_at_ms, 'leased_at_ms', j.leased_at_ms, 'lease_expires_ms', j.lease_expires_ms, \
    'timeout_ms', case when jsonb_typeof(j.spec -> 'timeout_s') = 'number' then (j.spec ->> 'timeout_s')::bigint * 1000 end) \
    order by j.task_id, j.enqueued_at_ms), '[]'::jsonb) from spawn_remote_jobs j \
    where j.kind in ('gate', 'gate_shadow') and j.task_id is not null and j.enqueued_at_ms >= $1";

pub(crate) const SELF_HEAL_CONTEXT: &str = "select jsonb_build_object( \
    'latest_gated', coalesce((select jsonb_agg(row_to_json(g) order by g.event_id desc) from ( \
        select pick.mission, pick.task, e.id as event_id, \
               e.recorded_at_ms as at_ms, e.kind -> 'detail' -> 'record' ->> 'verdict' as verdict, \
               e.kind -> 'detail' -> 'record' ->> 'reason' as reason, \
               right(coalesce(e.kind -> 'detail' -> 'record' ->> 'log', ''), 8192) as log_tail \
          from (select distinct on (k.mission_id) k.mission_id as mission, k.id as task, f.session_seq \
                  from mission_task_stage_facts f \
                  join mission_tasks k on k.id = f.task_id \
                  join mission_missions m on m.id = k.mission_id \
                 where f.event_type = 'task.gated' and m.state in ('open', 'active') \
                 order by k.mission_id, f.session_seq desc) pick \
          join spawn_events e on e.session_id = 'session_control' and e.session_seq = pick.session_seq) g), '[]'::jsonb), \
    'halted_missions', coalesce((select jsonb_agg(jsonb_build_object( \
        'id', m.id, 'paused', m.pause_event is not null, \
        'auto_resume_count', m.auto_resume_count, 'halt_at_ms', m.halt_at_ms) order by m.id) \
        from mission_missions m where m.state in ('open', 'active') and m.halted is not null), '[]'::jsonb), \
    'triggers', coalesce((select jsonb_agg(jsonb_build_object( \
        'event_id', t.id, 'fingerprint', t.record ->> 'fingerprint', \
        'kind', t.record ->> 'kind', 'action', t.record ->> 'action', \
        'at_ms', case when jsonb_typeof(t.record -> 'at_ms') = 'number' \
                      then (t.record ->> 'at_ms')::numeric::bigint else t.recorded_at_ms end) \
        order by t.id desc) from ( \
          select e.id, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record \
            from spawn_events e \
           where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
             and e.kind -> 'detail' -> 'record' ->> 'type' = 'self_heal.triggered' \
             and e.recorded_at_ms >= $1 \
           order by e.id desc limit 200) t), '[]'::jsonb), \
    'resident_context', coalesce((select jsonb_agg(jsonb_build_object( \
        'session_id', r.session_id, 'context_tokens', r.context_tokens, 'at_ms', r.at_ms) order by r.session_id) \
        from (select distinct on (c.session_id) c.session_id, \
                     (c.input_tokens + c.cache_read_tokens + c.cache_write_tokens) as context_tokens, \
                     c.at_ms \
                from spawn_cost_messages c \
               where c.session_id in ('session_supervisor', 'session_resident_ops') \
                 and c.at_ms >= $1 \
               order by c.session_id, c.at_ms desc) r), '[]'::jsonb), \
    'blocked_tasks', coalesce((select jsonb_agg(jsonb_build_object( \
        'task_id', j.task_id, 'mission_id', k.mission_id, 'job_id', j.job_id, \
        'leased_at_ms', j.leased_at_ms, 'detail', left(coalesce(j.runtime_detail, ''), 200)) order by j.leased_at_ms) \
        from spawn_remote_jobs j \
        join mission_tasks k on k.id = j.task_id \
        join mission_missions m on m.id = k.mission_id \
       where j.kind = 'agent' and j.state = 'leased' and j.runtime_phase = 'blocked' \
         and k.state = 'delivered' and m.state in ('open', 'active') \
         and j.attended_on is null), '[]'::jsonb))";

/// Commit xid of event `$param` (or the newest below it, optionally under `$guard`).
macro_rules! xid_for {
    ($param:literal) => {
        xid_for!($param, "")
    };
    ($param:literal, $guard:literal) => {
        concat!(
            "case when ",
            $param,
            "::bigint <= 0::bigint then '0'::xid8 else coalesce( \
              (select w.commit_xid from spawn_events w where w.id = ",
            $param,
            "::bigint), \
              (select w.commit_xid from spawn_events w where w.id < ",
            $param,
            "::bigint",
            $guard,
            " order by w.commit_xid desc, w.id desc limit 1), '0'::xid8) end"
        )
    };
}

macro_rules! snapshot_visible_pred {
    ($xid:literal, $param:literal) => {
        concat!(
            "((",
            $xid,
            "::text)::numeric < nullif(split_part(",
            $param,
            ", ':', 1), '')::numeric \
             or ((",
            $xid,
            "::text)::numeric < nullif(split_part(",
            $param,
            ", ':', 2), '')::numeric \
                 and (nullif(split_part(",
            $param,
            ", ':', 3), '') is null \
                      or not (",
            $xid,
            "::text = any(string_to_array(nullif(split_part(",
            $param,
            ", ':', 3), ''), ','))))))"
        )
    };
}

macro_rules! messages_select {
    ($max_id:literal) => {
        concat!(
            "select jsonb_build_object('now_ms', spawn_now_ms(), 'max_id', ", $max_id,
            ", 'messages', coalesce((select jsonb_agg(x.row order by x.id) from ( \
                select k.id, jsonb_build_object('command_id', k.id, 'agent_id', k.agent_id, \
                  'session_id', k.session_id, 'action', k.action ->> 'type', 'created_at_ms', k.created_at_ms) \
                  || m.message || case when (m.message ->> 'typed')::boolean \
                    then jsonb_build_object('read_since_typed', ( \
                      select count(*) from ( \
                        select 1 from (select (m.message ->> 'typed_at_ms')::bigint as typed_at, \
                          coalesce((select min(t.id) from spawn_events t \
                                     where t.session_id = k.session_id and t.source = 'bridge' \
                                       and t.source_event_id = 'cmd_' || k.id || ':typed'), 0) as typed_id) typing \
                        cross join lateral ( \
                          select 1 from spawn_events e \
                           where e.session_id = k.session_id and e.source = 'claude' \
                             and e.recorded_at_ms >= typing.typed_at \
                             and (e.recorded_at_ms > typing.typed_at \
                                  or (e.recorded_at_ms = typing.typed_at and e.id > typing.typed_id)) \
                           limit 100) r) counted)) \
                    else '{}'::jsonb end as row \
                  from candidates k cross join lateral ( \
                    select spawn_command_message(k.id, k.session_id, k.action, k.state, k.succeeded, \
                                                 k.created_at_ms, k.finished_at_ms, $1, \
                                                 (select spawn_messages_marked_from()), spawn_now_ms()) as message) m \
                 where m.message is not null) x), '[]'::jsonb))"
        )
    };
}

macro_rules! alert_rows {
    () => {
        "jsonb_build_object('key', a.key, 'kind', a.kind, 'subject', a.subject, 'state', a.state, \
         'notice', a.notice, 'text', a.text, 'evidence', a.evidence, \
         'fired_event_id', a.fired_event_id, 'fired_at_ms', a.fired_at_ms, \
         'cleared_event_id', a.cleared_event_id, 'cleared_at_ms', a.cleared_at_ms, \
         'cleared_evidence', a.cleared_evidence) order by a.fired_at_ms, a.key"
    };
}

macro_rules! history_record_types {
    () => {
        "('mission.halted', 'mission.resumed', 'source.moved', 'task.pr_opened', 'admission.waiting', 'admission.admitted', \
          'backup.dumped', 'backup.bundled', 'backup.verified', \
          'backup.drilled.controllers', 'backup.drilled.missions', \
          'backup.drilled.transcripts', 'backup.drilled.sync', \
          'execution.interrupted', 'execution.cleared', 'host.judge')"
    };
}

macro_rules! history_query {
    ($cursor_pred:literal) => {
        concat!(
            "select coalesce(jsonb_agg(jsonb_build_object( \
               'event_id', x.id, 'commit_xid', x.commit_xid::text, \
               'at_ms', x.recorded_at_ms, 'record', x.record) order by x.commit_xid, x.id), '[]'::jsonb) \
             from (select e.id, e.commit_xid, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record \
                     from spawn_events e \
                    where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                      and e.recorded_at_ms >= $1 and ($3::text is null or ",
            snapshot_visible_pred!("e.commit_xid", "$3"),
            ") ",
            $cursor_pred,
            " and e.kind -> 'detail' -> 'record' ->> 'type' in ",
            history_record_types!(),
            " order by e.commit_xid, e.id limit $2) x"
        )
    };
}

pub(crate) const CLOCK: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    " select coalesce(top.commit_xid, '0'::xid8)::text as xid, coalesce(top.id, 0) as id, \
             spawn_now_ms() as now_ms, wm.wm_raced \
        from wm left join lateral ( \
            select commit_xid, id from spawn_events where commit_xid < wm.safe_xid \
             order by commit_xid desc, id desc limit 1) top on true"
);

pub(crate) const MESSAGES_SINCE: &str = concat!(
    "with fresh as (select k.* from spawn_commands k where k.id > $2), candidates as ( \
       select k.* from fresh k where exists (select 1 from spawn_events e where e.session_id = k.session_id and e.event_name = 'message.taken') \
       union select k.* from spawn_commands k where cardinality($3::bigint[]) > 0 and k.id = any($3) \
       union select k.* from spawn_commands k where cardinality($4::bigint[]) > 0 and k.id = any($4) \
         and (exists (select 1 from spawn_events e where e.session_id = k.session_id \
                       and e.event_name in ('message.taken', 'execution.ended', 'command.finished') and e.recorded_at_ms >= $5) \
              or exists (select 1 from spawn_events e where e.session_id = k.session_id \
                          and e.source = 'claude' and e.recorded_at_ms >= $5))) ",
    messages_select!("greatest($2, coalesce((select max(id) from fresh), $2))")
);

pub(crate) const MESSAGES_ALL: &str = concat!(
    "with live as ( \
       select l.session_id, l.from_command from spawn_session_state t cross join lateral ( \
         select s.session_id, (s.kind -> 'detail' ->> 'command_id')::bigint as from_command, s.execution_id \
           from spawn_events s where s.session_id = t.session_id and s.event_name = 'execution.started' \
          order by s.id desc limit 1) l \
        where not exists (select 1 from spawn_events x where x.session_id = l.session_id \
                           and x.event_name = 'execution.ended' and x.source = 'bridge' and x.execution_id = l.execution_id)), \
     candidates as ( \
       select k.* from spawn_commands k join live l on k.session_id = l.session_id and k.id >= l.from_command \
       union select k.* from spawn_commands k where k.state not in ('finished', 'failed', 'cancelled') \
       union select k.* from spawn_commands k where k.id = any($2)) ",
    messages_select!("coalesce((select max(id) from spawn_commands), 0)")
);

pub(crate) const NOW: &str = "select spawn_now_ms()";

pub(crate) const MIRROR: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    ", clock_top as (select e.commit_xid, e.id from spawn_events e, wm where e.commit_xid < wm.safe_xid order by e.commit_xid desc, e.id desc limit 1) \
     select jsonb_build_object( \
       'now_ms', spawn_now_ms(), \
       'watermark', coalesce((select c.id from clock_top c), 0), \
       'watermark_xid', coalesce((select c.commit_xid from clock_top c), '0'::xid8)::text, \
       'clock', coalesce((select c.id from clock_top c), 0), \
       'clock_xid', coalesce((select c.commit_xid from clock_top c), '0'::xid8)::text, \
       'snapshot', pg_current_snapshot()::text, \
       'snapshot_xmax', pg_snapshot_xmax(pg_current_snapshot())::text, \
       'missions', coalesce((select jsonb_agg(jsonb_build_object( \
             'id', m.id, 'state', m.state, 'halted', m.halted, 'accept', m.accept, \
             'gated', m.gate is not null, 'gate_rejections', m.gate_rejections, \
             'gate_rejection_objective', m.gate_rejection_objective, \
             'gate_aborts', m.gate_aborts, 'gate_room_escalated', m.gate_room_escalated, \
             'closed_event', (select max(e.id) from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                               and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.closed' and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text), \
             'backlog', jsonb_typeof(m.objectives) = 'object', 'paused', m.pause_event is not null, \
             'idle', case when m.state in ('open', 'active') and jsonb_typeof(m.objectives) = 'object' \
                               and exists (select 1 from mission_tasks k where k.mission_id = m.id) \
                               and not exists (select 1 from mission_tasks k where k.mission_id = m.id and k.state not in ('landed', 'accepted', 'cancelled')) \
                          then (select jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms) from spawn_events e \
                                 where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                                   and ((e.kind -> 'detail' -> 'record' ->> 'type' in ('task.landed', 'task.cancelled', 'task.aborted', 'task.over_budget', 'task.reviewed', 'task.gated') \
                                         and e.kind -> 'detail' -> 'record' ->> 'id' in (select k.id::text from mission_tasks k where k.mission_id = m.id)) \
                                     or (e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.unpaused' and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text)) \
                                 order by e.id desc limit 1) end) \
           order by m.id) from mission_missions m), '[]'::jsonb), \
       'tasks', coalesce((select jsonb_agg(jsonb_build_object( \
             'id', k.id, 'mission', k.mission_id, 'state', k.state, 'agent_id', k.agent_id, \
             'session_id', k.session_id, 'objective', k.objective, 'revisions', k.revisions, \
             'assigned_event', (select max(e.id) from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                                 and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned' and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text), \
             'assigned_at_ms', (select max(e.recorded_at_ms) from spawn_events e where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                                 and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned' and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text), \
             'agent_free', not exists (select 1 from mission_tasks o where o.agent_id = k.agent_id and o.state in ('delivered', 'reported')), \
             'parked', case when k.gate_parked_pushed is not null then \
                 (select jsonb_build_object('event_id', e.id, 'record', e.kind -> 'detail' -> 'record') from spawn_events e \
                   where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                     and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' \
                     and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text \
                     and e.kind -> 'detail' -> 'record' ->> 'evidence' = 'load_sensitive_parked' \
                   order by e.id desc limit 1) end) \
           order by k.id) from mission_tasks k), '[]'::jsonb)) as payload, wm.wm_raced from wm"
);

pub(crate) const ROWS: &str = concat!(
    "select jsonb_build_object('cursor', coalesce((select greatest(coalesce(max(fired_event_id), 0), coalesce(max(cleared_event_id), 0)) from spawn_alerts), 0), \
     'rows', coalesce((select jsonb_agg(",
    alert_rows!(),
    ") from spawn_alerts a), '[]'::jsonb))"
);
pub(crate) const OPEN_ROWS: &str = concat!(
    "select jsonb_build_object('cursor', coalesce((select greatest(coalesce(max(fired_event_id), 0), coalesce(max(cleared_event_id), 0)) from spawn_alerts), 0), \
     'rows', coalesce((select jsonb_agg(",
    alert_rows!(),
    ") from spawn_alerts a where a.state = 'open'), '[]'::jsonb))"
);
pub(crate) const ROWS_OF: &str = concat!(
    "select coalesce(jsonb_agg(",
    alert_rows!(),
    "), '[]'::jsonb) from spawn_alerts a where a.kind = any($1)"
);
pub(crate) const OPEN_ROWS_ARRAY: &str = concat!(
    "select coalesce(jsonb_agg(",
    alert_rows!(),
    "), '[]'::jsonb) from spawn_alerts a where a.state = 'open'"
);
pub(crate) const OPEN_ROWS_OF: &str = concat!(
    "select coalesce(jsonb_agg(",
    alert_rows!(),
    "), '[]'::jsonb) from spawn_alerts a where a.state = 'open' and a.kind = any($1)"
);

pub(crate) const CONTROL: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    ", top as (select coalesce(t.commit_xid, '0'::xid8) as commit_xid, coalesce(t.id, 0::bigint) as id \
                 from wm left join lateral (select e.commit_xid, e.id from spawn_events e where e.commit_xid < wm.safe_xid order by e.commit_xid desc, e.id desc limit 1) t on true), \
     pos as (select ",
    xid_for!("$1", " and w.commit_xid < wm.safe_xid"),
    " as after_xid, greatest($1::bigint, 0::bigint) as after_id from wm), \
     batch as (select e.commit_xid, e.id, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record from spawn_events e, wm, pos \
                where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                  and e.commit_xid < wm.safe_xid and (e.commit_xid, e.id) > (pos.after_xid, pos.after_id) \
                  and ($3::text is null or not ",
    snapshot_visible_pred!("e.commit_xid", "$3"),
    ") \
                order by e.commit_xid, e.id limit $2), \
     last_row as (select b.commit_xid, b.id from batch b order by b.commit_xid desc, b.id desc limit 1) \
     select jsonb_build_object( \
       'next', coalesce((select l.id from last_row l), $1), \
       'next_xid', coalesce((select l.commit_xid from last_row l), pos.after_xid)::text, \
       'watermark', top.id, 'watermark_xid', top.commit_xid::text, \
       'records', coalesce((select jsonb_agg(jsonb_build_object('event_id', b.id, 'commit_xid', b.commit_xid::text, \
         'at_ms', b.recorded_at_ms, 'record', b.record) order by b.commit_xid, b.id) from batch b), '[]'::jsonb)) as payload, \
       wm.wm_raced from wm, pos, top"
);

pub(crate) const ARCHIVES: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    ", pos as (select ",
    xid_for!("$1", " and w.commit_xid < wm.safe_xid"),
    " as after_xid, greatest($1::bigint, 0::bigint) as after_id from wm) \
     select coalesce((select jsonb_agg(jsonb_build_object( \
       'event_id', e.id, 'name', e.event_name, 'agent_id', e.agent_id, 'session_id', e.session_id, \
       'at_ms', e.recorded_at_ms, 'native', e.kind -> 'detail' ->> 'native', 'reason', e.kind -> 'detail' ->> 'reason') \
       order by e.commit_xid, e.id) from spawn_events e \
       where e.event_name in ('archive.failed', 'archive.resumed') \
         and e.commit_xid < wm.safe_xid and (e.commit_xid, e.id) > (pos.after_xid, pos.after_id)), '[]'::jsonb) as payload, \
       wm.wm_raced from wm, pos"
);

pub(crate) const HISTORY: &str = history_query!("");
pub(crate) const HISTORY_PAGE: &str =
    history_query!("and (e.commit_xid::text::numeric, e.id) > ($4::text::numeric, $5::bigint)");

pub(crate) const TASK_STALL_SINCE: &str = r"
with ev as (
  select e.id as event_id, e.recorded_at_ms as at_ms, e.kind -> 'detail' -> 'record' ->> 'id' as task_id,
         case when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned' then 'assigned'
              when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered' then 'delivered'
              when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported' then 'reported'
              when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' then case e.kind -> 'detail' -> 'record' ->> 'verdict'
                when 'accepted' then 'landing' when 'rejected' then 'revise' when 'conflict' then 'revise'
                when 'incompatible' then 'revise' when 'stale' then case when m.accept = 'gate' then 'reported' else 'accepted' end else null end
              when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reviewed' then case
                when e.kind -> 'detail' -> 'record' ->> 'accepted' = 'true' then 'accepted' else 'revise' end
              when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed' then 'landed'
              when e.kind -> 'detail' -> 'record' ->> 'type' in ('task.aborted', 'task.over_budget', 'task.cancelled') then 'cancelled'
              else null end as state
    from spawn_events e join mission_tasks k on k.id::text = e.kind -> 'detail' -> 'record' ->> 'id'
    join mission_missions m on m.id = k.mission_id
   where e.session_id = 'session_control' and e.event_name = 'control.recorded' and k.state in ('revise', 'reported')
), tr as (
  select task_id, state, at_ms, event_id, lag(state) over (partition by task_id order by event_id) as prev_state from ev where state is not null
), runs as (
  select task_id, state, at_ms, event_id,
         sum(case when prev_state is null or prev_state <> state then 1 else 0 end)
           over (partition by task_id order by event_id rows between unbounded preceding and current row) as run_no from tr
), current_run as (
  select k.id as task_id, k.state as current_state, max(r.run_no) filter (where r.state = k.state) as run_no
    from mission_tasks k left join runs r on r.task_id = k.id::text where k.state in ('revise', 'reported') group by k.id, k.state
)
select coalesce(jsonb_agg(jsonb_build_object(
         'task_id', c.task_id, 'state', c.current_state,
         'since_ms', (select r.at_ms from runs r where r.task_id = c.task_id::text and r.run_no = c.run_no and r.state = c.current_state order by r.event_id asc limit 1))
       order by c.task_id), '[]'::jsonb) as payload from current_run c";

pub(crate) const SOURCE_REDS: &str = r"
select jsonb_build_object('reds', coalesce((
  select jsonb_agg(jsonb_build_object(
           'source', r.source, 'event', r.event, 'main', r.main, 'scenario', r.scenario,
           'since_ms', r.since_ms, 'red_ms', r.red_ms, 'probed_ms', p.probed_ms,
           'failure_count', jsonb_array_length(r.failures),
           'failure_names', (select coalesce(jsonb_agg(top5.name order by top5.ord), '[]'::jsonb)
             from (select bounded.elem ->> 'test' as name, bounded.ord as ord
                     from jsonb_array_elements(r.failures) with ordinality as bounded(elem, ord) order by bounded.ord limit 5) top5),
           'failure_classes', (select coalesce(jsonb_agg(topc.cls order by topc.ord), '[]'::jsonb)
             from (select bounded.elem ->> 'class' as cls, min(bounded.ord) as ord
                     from jsonb_array_elements(r.failures) with ordinality as bounded(elem, ord) group by bounded.elem ->> 'class') topc),
           'tasks', r.tasks,
           'missions', coalesce((select jsonb_agg(m.id order by m.id) from mission_missions m where m.sources @> jsonb_build_array(r.source)), '[]'::jsonb))
         order by r.since_ms, r.source, r.scenario)
    from mission_source_reds r left join mission_source_red_probes p on p.source = r.source), '[]'::jsonb)) as payload";

pub(crate) const HOST_FAULT_STREAKS: &str = r"
with gated as (
  select f.session_seq, f.recorded_at_ms as at_ms, k.mission_id as mission,
         f.task_id::text as task_id, f.verdict
    from mission_task_stage_facts f
    join mission_tasks k on k.id = f.task_id
    join mission_missions m on m.id = k.mission_id
   where f.event_type = 'task.gated' and m.state in ('open', 'active')
), numbered as (
  select g.*,
         sum(case when g.verdict is distinct from 'host_fault' then 1 else 0 end)
           over (partition by g.mission order by g.session_seq
                 rows between unbounded preceding and current row) as segment,
         max(g.session_seq) over (partition by g.mission) as max_seq
    from gated g
), latest_per_mission as (
  select mission, segment
    from numbered
   where session_seq = max_seq and verdict = 'host_fault'
), tail_runs as materialized (
  select n.mission, n.session_seq, n.at_ms, n.task_id
    from numbered n
    join latest_per_mission l on l.mission = n.mission and l.segment = n.segment
   where n.verdict = 'host_fault'
), runs as (
  select t.mission,
         -- A gate/controller evidence-contract gap is an infrastructure
         -- mismatch, not a fleet host fault: it is named on its record but
         -- does not count toward the host-fault streak.
         count(*) filter (where coalesce(e.kind -> 'detail' -> 'record' ->> 'evidence', '')
                                <> 'gate_evidence_gap') as count,
         min(e.id) as first_event, max(e.id) as last_event,
         min(t.at_ms) as first_ms, max(t.at_ms) as last_ms,
         count(*) filter (where e.kind -> 'detail' -> 'record' ->> 'evidence' = 'main_red') as main_reds,
         count(*) filter (where e.kind -> 'detail' -> 'record' ->> 'evidence' is distinct from 'main_red'
                           and coalesce(e.kind -> 'detail' -> 'record' ->> 'evidence', '')
                               <> 'gate_evidence_gap') as other_host_faults,
         jsonb_agg(distinct t.task_id order by t.task_id) as task_ids
    from tail_runs t
    join spawn_events e on e.session_id = 'session_control' and e.session_seq = t.session_seq
   group by t.mission
  having count(*) filter (where coalesce(e.kind -> 'detail' -> 'record' ->> 'evidence', '')
                           <> 'gate_evidence_gap') > 0
)
select jsonb_build_object('streaks', coalesce((
  select jsonb_agg(jsonb_build_object(
           'mission', r.mission, 'count', r.count, 'first_event', r.first_event, 'last_event', r.last_event,
           'first_ms', r.first_ms, 'last_ms', r.last_ms, 'main_reds', r.main_reds,
           'other_host_faults', r.other_host_faults, 'task_ids', r.task_ids) order by r.mission)
    from runs r), '[]'::jsonb)) as payload";

// Nodes whose most recently finished gate/gate_shadow job is a plain host fault that failed the
// same scenario on the candidate AND on the base (`verdict_raw.on = 'candidate and base'`).
// That signature is a node/environment fault (the work is exonerated by the base run), so the
// alert routes the node to maintenance instead of counting it as a controller code defect.
// A validator defect is a scenario defect, not a host one, and is excluded. The alert stays
// open until the node's next finished gate is anything else (a judged verdict clears it) or,
// on a healthy non-degraded node, until the fault ages past 4 hours (preventing permanent
// starvation deadlocks when `gate_fault_strikes` routes subsequent gates to other nodes).
pub(crate) const NODE_GATE_HOST_FAULTS: &str = r"
with gate_jobs as (
  select j.job_id, j.node_id, j.task_id, j.mission_id, j.kind, j.finished_at_ms,
         spawn_jsonb_or_null(j.result ->> 'verdict_raw') as verdict
    from spawn_remote_jobs j
   where j.kind in ('gate', 'gate_shadow')
     and j.node_id is not null
     and j.finished_at_ms is not null
),
classified as (
  select *,
         (verdict ->> 'host_fault' = 'true'
          and verdict ->> 'on' = 'candidate and base'
          and coalesce(verdict ->> 'evidence', '') is distinct from 'validator_defect')
           as candidate_base_fault
    from gate_jobs
),
numbered as (
  select c.*,
         row_number() over (partition by node_id order by finished_at_ms desc, job_id desc) as rn
    from classified c
),
latest as (
  select * from numbered where rn = 1 and candidate_base_fault
),
recent as (
  select node_id,
         count(*) filter (where candidate_base_fault
                          and finished_at_ms >= spawn_now_ms() - 86_400_000) as faults_24h,
         coalesce(jsonb_agg(distinct nullif(verdict ->> 'scenario', '') order by nullif(verdict ->> 'scenario', ''))
                    filter (where candidate_base_fault
                             and finished_at_ms >= spawn_now_ms() - 86_400_000), '[]'::jsonb) as scenarios_24h
    from classified
   group by node_id
)
select jsonb_build_object('nodes', coalesce((
  select jsonb_agg(jsonb_build_object(
           'node', n.name,
           'node_id', l.node_id,
           'job_id', l.job_id,
           'job_kind', l.kind,
           'at_ms', l.finished_at_ms,
           'task_id', l.task_id,
           'mission_id', l.mission_id,
           'scenario', l.verdict ->> 'scenario',
           'runs', l.verdict ->> 'runs',
           'reason', l.verdict ->> 'reason',
           'faults_24h', coalesce(r.faults_24h, 0),
           'scenarios_24h', r.scenarios_24h,
           'gate_fault_strikes', n.gate_fault_strikes,
           'degraded', n.degraded) order by n.name)
    from latest l
    join spawn_node_state n on n.node_id = l.node_id
    left join recent r on r.node_id = l.node_id
   where l.finished_at_ms >= spawn_now_ms() - 14_400_000 or n.degraded
), '[]'::jsonb)) as payload";

pub(crate) const DEPLOYS: &str = concat!(
    "with bounds as (select ",
    xid_for!("$1"),
    " as after_xid, greatest($1::bigint, 0::bigint) as after_id, ",
    xid_for!("$2"),
    " as upto_xid, greatest($2::bigint, 0::bigint) as upto_id) \
     select coalesce(jsonb_agg(jsonb_build_object('event_id', x.id, 'at_ms', x.recorded_at_ms, 'record', x.record) \
       order by x.commit_xid, x.id), '[]'::jsonb) \
     from (select e.id, e.commit_xid, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record from spawn_events e, bounds b \
            where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
              and (e.commit_xid, e.id) > (b.after_xid, b.after_id) \
              and (($5::text is null and $2::bigint > 0::bigint and (e.commit_xid, e.id) <= (b.upto_xid, b.upto_id)) \
                   or ($5::text is not null and ",
    snapshot_visible_pred!("e.commit_xid", "$5"),
    ")) \
              and e.recorded_at_ms >= $3 and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished' \
            order by e.commit_xid, e.id limit $4) x"
);

pub(crate) const OBSERVATIONS: &str = r"
with latest as (
  select e.session_id, e.agent_id, e.id, e.recorded_at_ms,
         case when jsonb_typeof(e.kind -> 'detail' -> 'observation' -> 'evidence') = 'object'
              then jsonb_set(e.kind -> 'detail' -> 'observation', '{evidence}',
                             (e.kind -> 'detail' -> 'observation' -> 'evidence') - 'screen_tail'::text - 'task'::text)
              else e.kind -> 'detail' -> 'observation' end as observation
    from spawn_session_state s join spawn_events e on e.id = s.observation_event_id where s.observation_event_id is not null
), current as (
  select distinct on (e.session_id) e.session_id, e.id, e.event_name, e.kind from spawn_events e join latest l using (session_id)
   where (e.event_name = 'execution.started' or (e.event_name = 'execution.ended' and e.source = 'bridge')) order by e.session_id, e.id desc
)
select coalesce(jsonb_agg(jsonb_build_object(
      'session_id', o.session_id, 'agent_id', o.agent_id, 'event_id', o.id, 'at_ms', o.recorded_at_ms,
      'observation', o.observation, 'ended_event', o.ended_event, 'ended_cause', o.ended_cause,
      'execution_event', o.execution_event, 'progress_event', o.progress_event) order by o.session_id), '[]'::jsonb)
  from (select l.session_id, l.agent_id, l.id, l.recorded_at_ms, l.observation,
               case when x.event_name = 'execution.ended' then x.id end as ended_event,
               case when x.event_name = 'execution.ended' then x.kind -> 'detail' ->> 'cause' end as ended_cause,
               case when x.event_name = 'execution.started' then x.id end as execution_event,
               (select max(p.id) from spawn_events p where p.session_id = l.session_id and p.id > l.id
                   and (p.event_name in ('message.received', 'tool.started', 'tool.completed', 'turn.stopped', 'job.started', 'job.ended')
                        or (p.event_name = 'artifact.committed' and coalesce(p.kind -> 'detail' ->> 'reason', '') <> 'base_merged'))) as progress_event
          from latest l left join current x using (session_id) order by l.session_id) o";

pub(crate) const FAILED_COMMANDS: &str = "select coalesce(jsonb_agg(jsonb_build_object( \
    'command', c.id, 'agent_id', c.agent_id, 'session_id', c.session_id, 'principal', c.principal, \
    'action', c.action ->> 'type', 'key', c.idempotency_key, 'error', left(coalesce(c.error, ''), 300), \
    'finished_at_ms', c.finished_at_ms) order by c.id), '[]'::jsonb) \
    from spawn_commands c where c.succeeded = false and c.finished_at_ms > $1";

macro_rules! alerts_window {
    ($pred:literal) => {
        concat!(
            "select coalesce(jsonb_agg(jsonb_build_object( \
    'key', a.key, 'kind', a.kind, 'subject', a.subject, 'state', a.state, \
    'fired_event_id', a.fired_event_id, 'fired_at_ms', a.fired_at_ms, 'evidence', a.evidence, \
    'cleared_event_id', a.cleared_event_id, 'cleared_at_ms', a.cleared_at_ms, \
    'cleared_evidence', a.cleared_evidence, 'text', a.text, 'verdict', a.verdict, 'judged_at_ms', a.judged_at_ms, \
    'outcome', case when a.verdict is not null then a.verdict when a.state = 'cleared' then 'cleared' end, \
    'scored_at_ms', (select s.scored_at_ms from spawn_alert_scores s where s.key = a.key)) order by a.fired_at_ms, a.key), '[]'::jsonb) \
    from spawn_alerts a where ",
            $pred
        )
    };
}

pub(crate) const ALERTS: &str = alerts_window!(
    "a.state = 'open' or a.fired_at_ms >= $1::bigint or $1::bigint <= 0::bigint or a.cleared_at_ms >= $1::bigint"
);
pub(crate) const ACTIVE_ALERTS: &str = alerts_window!(
    "a.state = 'open' or (a.state <> 'cleared' and ($1::bigint <= 0::bigint or a.fired_at_ms >= $1::bigint))"
);

pub(crate) const NEEDS_JUDGED: &str = "select jsonb_build_object( \
    'fired', count(*), 'judged', count(a.verdict), 'right', count(*) filter (where a.verdict = 'right')) \
    from spawn_alerts a where not a.notice and a.fired_at_ms >= $1";

pub(crate) const TRANSITIONS: &str = "select coalesce(jsonb_agg(jsonb_build_object( \
    'transition', t.transition, 'key', t.key, 'kind', t.kind, 'subject', t.subject, \
    'event_id', t.event_id, 'at_ms', t.at_ms, 'evidence', t.evidence, 'notice', t.notice) order by t.event_id, t.transition), '[]'::jsonb) \
    from (select 'fired' as transition, a.key, a.kind, a.subject, a.fired_event_id as event_id, a.fired_at_ms as at_ms, a.evidence, a.notice \
            from spawn_alerts a where a.fired_event_id > $1 union all \
          select 'cleared', a.key, a.kind, a.subject, a.cleared_event_id, a.cleared_at_ms, coalesce(a.cleared_evidence, '{}'::jsonb), a.notice \
            from spawn_alerts a where a.cleared_event_id > $1) t limit $2";

pub(crate) const INTEGRATOR: &str = "select jsonb_build_object('now_ms', spawn_now_ms(), \
    'locked', exists (select 1 from pg_locks l where l.locktype = 'advisory' and l.granted \
        and l.database = (select d.oid from pg_database d where d.datname = current_database()) \
        and l.classid = $1::int4::oid and l.objid = hashtext(current_schema())::oid and l.objsubid = 2), \
    'waiting', coalesce((select jsonb_agg(jsonb_build_object('mission', m.id, 'task', k.id) order by k.id) \
        from mission_tasks k join mission_missions m on m.id = k.mission_id \
       where k.state = 'reported' and m.gate is not null and m.state in ('open', 'active') and m.halted is null \
         and not exists (select 1 from mission_source_holds h where h.source = m.sources ->> 0 and h.expires_ms > spawn_now_ms())), '[]'::jsonb))";

pub(crate) const CONTROLLERS: &str = "select jsonb_build_object('now_ms', spawn_now_ms(), \
    'missions', coalesce((select jsonb_agg(jsonb_build_object( \
        'mission', m.id, 'gate', m.gate, 'source', m.sources ->> 0, \
        'landed', (select spawn_commit_now(e.kind #>> '{detail,record,to}') from spawn_events e \
                    where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                      and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.moved' \
                      and e.kind #>> '{detail,record,source}' = m.sources ->> 0 order by e.session_seq desc limit 1)) order by m.id) \
        from mission_missions m where m.gate is not null and m.state in ('open', 'active') and m.halted is null \
         and exists (select 1 from mission_tasks k where k.mission_id = m.id and k.state = 'reported')), '[]'::jsonb))";

impl PostgresStore {
    /// Read the Bridge queue alongside both loop frontiers.
    pub fn loop_bridge_frontier(&self) -> Result<(crate::LoopWatermarks, bool), StoreError> {
        use crate::wake::{LOOP_WATERMARKS, NEXT_LEASE};
        let sql = format!("select w.*, ({NEXT_LEASE}) is null as empty from ({LOOP_WATERMARKS}) w");
        let row = self.query_one_watermark(&sql, &[])?;
        Ok((
            crate::LoopWatermarks {
                watermark: row.get("watermark"),
                dispatch_watermark: row.get("dispatch_watermark"),
                held: row.get("wm_held"),
            },
            row.get("empty"),
        ))
    }

    /// Open automated continue nudges grouped by session id.
    pub fn dispatch_continues(
        &self,
        sessions: &[&str],
    ) -> Result<std::collections::BTreeMap<String, Vec<i64>>, StoreError> {
        let mut grouped = std::collections::BTreeMap::<String, Vec<i64>>::new();
        for row in self.query(
            "select session_id, id from spawn_commands where session_id = any($1) \
             and state not in ('finished','failed','cancelled') and principal <> 'human' \
             and action ->> 'type' = 'input' and lower(btrim(coalesce(action ->> 'text', ''))) = 'continue' order by id",
            &[&sessions],
        )? {
            grouped.entry(row.get(0)).or_default().push(row.get(1));
        }
        Ok(grouped)
    }

    /// Read dispatch digest feeds, notice alerts, all open alerts, and stall clocks together.
    pub fn dispatch_alert_inputs(&self, notices: &[&str]) -> Result<[Value; 4], StoreError> {
        use crate::missions::{DISPATCH_RECORDS, STALL_FACTS};
        let sql = format!(
            "select ({DISPATCH_RECORDS}), ({ROWS_OF}), ({OPEN_ROWS_ARRAY}), ({STALL_FACTS})"
        );
        let row = self.query_one(&sql, &[&notices])?;
        Ok(std::array::from_fn(|index| row.get(index)))
    }

    /// Startup mirror, stall episodes, and alert ledger in one watermark snapshot.
    pub fn alert_startup(&self) -> Result<(Value, Value, Value), StoreError> {
        let sql = format!("select m.*, ({TASK_STALL_SINCE}), ({ROWS}) from ({MIRROR}) m");
        let row = self.query_one_watermark(&sql, &[])?;
        Ok((row.get("payload"), row.get(2), row.get(3)))
    }

    /// Session observations and failed commands after `since_ms`.
    pub fn alert_changes(&self, since_ms: i64) -> Result<(Value, Value), StoreError> {
        let row = self.query_one(
            &format!("select ({OBSERVATIONS}), ({FAILED_COMMANDS})"),
            &[&since_ms],
        )?;
        Ok((row.get(0), row.get(1)))
    }

    /// Periodic mission, gate, red-source, host-fault streak, and task activity readings.
    pub fn alert_periodic(&self, since_ms: i64, activity: bool) -> Result<[Value; 5], StoreError> {
        use crate::activity::TASK_ACTIVITY;
        let sql = format!(
            "select ({MISSION_SOURCES}), ({GATE_JOBS}), ({SOURCE_REDS}), ({HOST_FAULT_STREAKS}), \
             case when $2 then ({TASK_ACTIVITY}) else '{{}}'::jsonb end"
        );
        let row = self.query_one(&sql, &[&since_ms, &activity])?;
        Ok(std::array::from_fn(|index| row.get(index)))
    }

    fn alert_rows_array(
        &self,
        sql: &str,
        label: &str,
        kinds: &[&str],
    ) -> Result<Vec<Value>, StoreError> {
        match self.query_json(sql, &[&kinds])? {
            Value::Array(rows) => Ok(rows),
            other => Err(StoreError::Corrupt(format!(
                "{label} of {kinds:?} are not a list: {other}"
            ))),
        }
    }

    pg_methods! {
        /// Record an `alert.fired`, `alert.cleared`, or `alert.updated` control event.
        pub fn alert_record(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_alert_record($1)", &crate::control_mask::masked(record))
        }
        /// Database clock in epoch ms.
        pub fn now_ms(&self) -> Result<i64, StoreError> { query_scalar(NOW) }
        /// Open and active missions' sources.
        pub fn alert_mission_sources(&self) -> Result<Value, StoreError> { query_json(MISSION_SOURCES) }
        /// Open and active missions' gate directories and first sources.
        pub fn alert_mission_gates(&self) -> Result<Value, StoreError> { query_json(MISSION_GATES) }
        /// Every alert row and the newest transition's event id.
        pub fn alert_rows(&self) -> Result<Value, StoreError> { query_json(ROWS) }
        /// Open alert rows and the newest transition's event id across all alerts.
        pub fn open_alert_rows(&self) -> Result<Value, StoreError> { query_json(OPEN_ROWS) }
        /// Alert-family records since `since_ms`, optionally restricted to `snapshot`.
        pub fn alert_history_in_snapshot(&self, since_ms: i64, limit: i64, snapshot: Option<&str>) -> Result<Value, StoreError> {
            query_json(HISTORY, &since_ms, &limit, &snapshot)
        }
        /// One page of alert-family history strictly after `(cursor_commit, cursor_event)`.
        pub fn alert_history_page(&self, since_ms: i64, limit: i64, snapshot: Option<&str>, cursor_commit: &str, cursor_event: i64) -> Result<Value, StoreError> {
            query_json(HISTORY_PAGE, &since_ms, &limit, &snapshot, &cursor_commit, &cursor_event)
        }
        /// Current `revise`/`reported` episode entry time per task.
        pub fn alert_task_stall_since(&self) -> Result<Value, StoreError> { query_json(TASK_STALL_SINCE) }
        /// Live red-source ledger.
        pub fn alert_source_reds(&self) -> Result<Value, StoreError> { query_json(SOURCE_REDS) }
        /// Trailing consecutive `host_fault` gate run per mission.
        pub fn alert_host_fault_streaks(&self) -> Result<Value, StoreError> { query_json(HOST_FAULT_STREAKS) }

        /// Nodes whose latest finished gate failed the same scenario on candidate and base.
        pub fn alert_node_gate_host_faults(&self) -> Result<Value, StoreError> {
            query_json(NODE_GATE_HOST_FAULTS)
        }
        /// `deploy.finished` records in `(after, upto]` (or visible in `snapshot`) since `since_ms`.
        pub fn alert_deploys_in_snapshot(&self, after: i64, upto: i64, since_ms: i64, limit: i64, snapshot: Option<&str>) -> Result<Value, StoreError> {
            query_json(DEPLOYS, &after, &upto, &since_ms, &limit, &snapshot)
        }
        /// Every session's latest judgement.
        pub fn alert_observations(&self) -> Result<Value, StoreError> { query_json(OBSERVATIONS) }
        /// Messages read at `message_not_taken` alert startup.
        pub fn alert_messages_all(&self, bound_ms: i64, open: &[i64]) -> Result<Value, StoreError> {
            query_json(MESSAGES_ALL, &bound_ms, &open)
        }
        /// Incremental `message_not_taken` messages since `since_ms`.
        pub fn alert_messages_since(&self, bound_ms: i64, after: i64, due: &[i64], open: &[i64], since_ms: i64) -> Result<Value, StoreError> {
            query_json(MESSAGES_SINCE, &bound_ms, &after, &due, &open, &since_ms)
        }
        /// Commands that finished failed after `since_ms`.
        pub fn alert_failed_commands(&self, since_ms: i64) -> Result<Value, StoreError> { query_json(FAILED_COMMANDS, &since_ms) }
        /// Integrator lock status and waiting reported tasks.
        pub fn alert_integrator(&self) -> Result<Value, StoreError> { query_json(INTEGRATOR, &crate::missions::INTEGRATOR_LOCK_KEY) }
        /// Missions whose controller is compared with the owner's latest landing.
        pub fn alert_controllers(&self) -> Result<Value, StoreError> { query_json(CONTROLLERS) }
        /// Alerts visible in the window since `since_ms`.
        pub fn alerts(&self, since_ms: i64) -> Result<Value, StoreError> { query_json(ALERTS, &since_ms) }
        /// Active (non-cleared) alerts visible in the window since `since_ms`.
        pub fn active_alerts(&self, since_ms: i64) -> Result<Value, StoreError> { query_json(ACTIVE_ALERTS, &since_ms) }
        /// Remote gate jobs enqueued since `since_ms`.
        pub fn alert_gate_jobs(&self, since_ms: i64) -> Result<Value, StoreError> { query_json(GATE_JOBS, &since_ms) }
        /// Needs fired/judged/right counts since `since_ms`.
        pub fn needs_judged(&self, since_ms: i64) -> Result<Value, StoreError> { query_json(NEEDS_JUDGED, &since_ms) }
        /// Alert transitions recorded after `since`.
        pub fn alert_transitions(&self, since: i64, limit: i64) -> Result<Value, StoreError> { query_json(TRANSITIONS, &since, &limit) }
        /// Latest gated tasks, halted missions, and recent `self_heal.triggered` records since `since_ms`.
        pub fn self_heal_context(&self, since_ms: i64) -> Result<Value, StoreError> { query_json(SELF_HEAL_CONTEXT, &since_ms) }
    }

    /// Record an owner verdict on alert `key`.
    pub fn alert_judge(&self, key: &str, verdict: &str) -> Result<i64, StoreError> {
        self.alert_record(
            &serde_json::json!({"type": "alert.judged", "key": key, "verdict": verdict}),
        )
    }

    /// Newest committed frontier watermark and database clock.
    pub fn alert_clock_watermark(&self) -> Result<(crate::CommittedWatermark, i64), StoreError> {
        let row = self.query_one_watermark(CLOCK, &[])?;
        let commit_xid = crate::wake::parse_commit_xid(&row.get::<_, String>("xid"))?;
        Ok((
            crate::CommittedWatermark::new(commit_xid, row.get("id")),
            row.get("now_ms"),
        ))
    }

    /// Newest committed frontier event id and database clock.
    pub fn alert_clock(&self) -> Result<(i64, i64), StoreError> {
        self.alert_clock_watermark()
            .map(|(w, now)| (w.as_i64(), now))
    }

    /// Missions and tasks mirror snapshot for the alert loop.
    pub fn alert_mirror(&self) -> Result<Value, StoreError> {
        Ok(self.query_one_watermark(MIRROR, &[])?.get(0))
    }

    /// Alert rows matching `kinds`.
    pub fn alert_rows_of(&self, kinds: &[&str]) -> Result<Vec<Value>, StoreError> {
        self.alert_rows_array(ROWS_OF, "alert rows", kinds)
    }

    /// Open alert rows matching `kinds`.
    pub fn open_alert_rows_of(&self, kinds: &[&str]) -> Result<Vec<Value>, StoreError> {
        self.alert_rows_array(OPEN_ROWS_OF, "open alert rows", kinds)
    }

    /// Control records after `after`.
    pub fn alert_control(&self, after: i64, limit: i64) -> Result<Value, StoreError> {
        self.alert_control_excluding(after, limit, None)
    }

    /// Control records after `after`, optionally excluding `exclude_snapshot`.
    pub fn alert_control_excluding(
        &self,
        after: i64,
        limit: i64,
        exclude_snapshot: Option<&str>,
    ) -> Result<Value, StoreError> {
        Ok(self
            .query_one_watermark(CONTROL, &[&after, &limit, &exclude_snapshot])?
            .get(0))
    }

    /// Transcript archive events after `after`, oldest first.
    pub fn alert_archives(&self, after: i64) -> Result<Value, StoreError> {
        Ok(self.query_one_watermark(ARCHIVES, &[&after])?.get(0))
    }
}
