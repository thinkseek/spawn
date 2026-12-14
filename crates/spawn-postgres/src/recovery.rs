//! Recovery reads: candidate sessions, wake signals, per-session recovery facts, and final model errors.

use serde_json::Value;
use spawn_core::id::SessionId;
use spawn_core::port::StoreError;

use crate::PostgresStore;

const RECENT_MS: i64 = 1_800_000;

pub(crate) const RECOVERY_SESSIONS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object('session_id', s.session_id, 'agent_id', s.agent_id) order by s.session_id), '[]'::jsonb)
  from spawn_agent_runtime s
 where s.remote_job_id is null
   and (s.agent_id like 'agent\_worker\_%' or s.agent_id like 'agent\_resident\_%' or s.session_id = 'session_supervisor')
   and (s.live or coalesce(s.ended_at_ms, s.started_at_ms) > spawn_now_ms() - $1
        or exists (select 1 from spawn_events r
                    where r.session_id = 'session_control' and r.event_name = 'control.recorded'
                      and r.kind -> 'detail' -> 'record' ->> 'type' = 'execution.interrupted'
                      and r.kind -> 'detail' -> 'record' ->> 'session_id' = s.session_id
                      and r.kind -> 'detail' -> 'record' ->> 'execution_id' = s.execution_id
                      and r.kind -> 'detail' -> 'record' ->> 'path' = 'wait'
                      and not exists (select 1 from spawn_events c
                                       where c.session_id = 'session_control' and c.event_name = 'control.recorded'
                                         and c.id > r.id and c.kind -> 'detail' -> 'record' ->> 'type' = 'execution.cleared'
                                         and c.kind -> 'detail' -> 'record' ->> 'execution_id' = s.execution_id)))";

pub(crate) const RECOVERY_SIGNALS: &str = r"
select exists (
  select 1 from spawn_events e
   where e.id > $1
     and (e.event_name in ('turn.failed', 'tool.failed', 'execution.ended')
          or (e.event_name = 'control.recorded'
              and e.kind -> 'detail' -> 'record' ->> 'type' in
                  ('execution.interrupted', 'execution.cleared', 'task.over_budget', 'host.loop_started'))))";

pub(crate) const RECOVERY_FACTS: &str = r"
with x as (
  select e.* from agent_executions e join agent_status s using (session_id, execution_id) where e.session_id = $1
), turns as (
  select coalesce(jsonb_agg(jsonb_build_object(
            'event_id', e.id, 'at_ms', e.recorded_at_ms, 'status', (e.kind -> 'detail' ->> 'status')::bigint,
            'kind', e.kind -> 'detail' ->> 'error_kind', 'text', e.kind -> 'detail' ->> 'error') order by e.id), '[]'::jsonb) as list
    from spawn_events e, x where e.session_id = $1 and e.execution_id = x.execution_id and e.event_name = 'turn.failed'
), tools as (
  select coalesce(jsonb_agg(jsonb_build_object(
            'event_id', e.id, 'at_ms', e.recorded_at_ms, 'text', e.kind -> 'detail' ->> 'error') order by e.id), '[]'::jsonb) as list
    from spawn_events e, x where e.session_id = $1 and e.execution_id = x.execution_id and e.event_name = 'tool.failed'
), progress as (
  select coalesce(max(e.id), 0) as last_id, coalesce(max(e.recorded_at_ms), 0) as last_at
    from spawn_events e, x where e.session_id = $1 and e.execution_id = x.execution_id
     and e.event_name in ('tool.started', 'tool.completed', 'turn.stopped')
), stops as (
  select coalesce(jsonb_agg(jsonb_build_object(
            'command_id', c.id, 'principal', c.principal, 'key', c.idempotency_key,
            'action', c.action ->> 'type', 'created_at_ms', c.created_at_ms,
            'succeeded', c.succeeded, 'error', c.error) order by c.id), '[]'::jsonb) as list
    from spawn_commands c, x where c.session_id = $1 and c.action ->> 'type' in ('stop', 'discard')
     and c.created_at_ms >= x.started_at_ms
), records as (
  select coalesce(jsonb_agg(jsonb_build_object(
            'event_id', e.id, 'at_ms', e.recorded_at_ms, 'record', e.kind -> 'detail' -> 'record') order by e.id), '[]'::jsonb) as list
    from spawn_events e, x
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' in ('execution.interrupted', 'execution.cleared')
     and e.kind -> 'detail' -> 'record' ->> 'execution_id' = x.execution_id
), commands as (
  select coalesce(jsonb_agg(jsonb_build_object(
            'id', c.id, 'key', c.idempotency_key, 'type', c.action ->> 'type', 'created_at_ms', c.created_at_ms,
            'finished_at_ms', c.finished_at_ms, 'succeeded', c.succeeded, 'error', c.error) order by c.id), '[]'::jsonb) as list
    from spawn_commands c, x where c.session_id = $1 and starts_with(c.idempotency_key, 'recover-')
), ex as (
  select e.execution_id, e.started_at_ms, e.ended_at_ms, e.duration_ms, e.command_id, coalesce(c.idempotency_key, '') as key
    from agent_executions e left join spawn_commands c on c.id = e.command_id where e.session_id = $1
), executions as (
  select coalesce(jsonb_agg(jsonb_build_object(
            'id', e.execution_id, 'started_at_ms', e.started_at_ms, 'ended_at_ms', e.ended_at_ms,
            'duration_ms', e.duration_ms, 'key', e.key,
            'progress', exists (select 1 from spawn_events p where p.session_id = $1 and p.execution_id = e.execution_id
                                   and p.event_name in ('tool.completed', 'turn.stopped')),
            'last_cause', (select r.kind -> 'detail' -> 'record' ->> 'cause' from spawn_events r
                            where r.session_id = 'session_control' and r.event_name = 'control.recorded'
                              and r.kind -> 'detail' -> 'record' ->> 'type' = 'execution.interrupted'
                              and r.kind -> 'detail' -> 'record' ->> 'execution_id' = e.execution_id
                            order by r.id desc limit 1))
            order by e.started_at_ms, e.execution_id), '[]'::jsonb) as list from ex e
)
select jsonb_build_object(
  'session_id', $1, 'agent_id', (select agent_id from x),
  'execution', (select jsonb_build_object(
                  'id', x.execution_id, 'engine', x.engine,
                  'model_label', case when x.engine <> 'claude' then x.launch ->> 'model' end,
                  'started_at_ms', x.started_at_ms, 'ended_at_ms', x.ended_at_ms, 'cause', x.cause,
                  'exit_code', x.exit_code, 'signal', x.signal, 'evidence', x.evidence,
                  'workspace', x.workspace, 'command_id', x.command_id,
                  'terminal_server', (select e.kind -> 'detail' -> 'server' from spawn_events e
                                       where e.session_id = $1 and e.execution_id = x.execution_id
                                         and e.event_name = 'execution.terminal_started' order by e.id desc limit 1),
                  'end_event_id', (select e.id from spawn_events e
                                    where e.session_id = $1 and e.execution_id = x.execution_id
                                      and e.event_name = 'execution.ended' and e.source = 'bridge' order by e.id limit 1)) from x),
  'native_session_id', (select e.kind -> 'detail' ->> 'native_session_id' from spawn_events e
                         where e.session_id = $1 and e.event_name = 'session.native_started' order by e.id desc limit 1),
  'turns', (select list from turns), 'failed_tools', (select list from tools),
  'progress', (select jsonb_build_object('event_id', last_id, 'at_ms', last_at) from progress),
  'stops', (select list from stops), 'records', (select list from records),
  'commands', (select list from commands), 'executions', (select list from executions),
  'over_budget', (select jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms, 'record', e.kind -> 'detail' -> 'record')
                    from spawn_events e join mission_tasks t on t.id = (e.kind -> 'detail' -> 'record' ->> 'id')::bigint
                   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                     and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.over_budget'
                     and t.session_id = $1 order by e.id desc limit 1),
  'head', (select e.kind -> 'detail' -> 'artifact' ->> 'commit' from spawn_events e
            where e.agent_id = (select agent_id from x) and e.event_name = 'artifact.committed' order by e.id desc limit 1))";

pub(crate) const LOOP_STARTED: &str = "select e.kind -> 'detail' -> 'record' \
    || jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms) from spawn_events e \
    where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
      and e.kind -> 'detail' -> 'record' ->> 'type' = 'host.loop_started' order by e.id desc limit 1";

pub(crate) const RECOVERED: &str = "select exists (select 1 from spawn_events r \
    join agent_status last on last.session_id = $1 and last.execution_id = r.kind -> 'detail' -> 'record' ->> 'execution_id' \
    where r.session_id = 'session_control' and r.event_name = 'control.recorded' \
      and r.kind -> 'detail' -> 'record' ->> 'type' = 'execution.interrupted' \
      and r.kind -> 'detail' -> 'record' ->> 'session_id' = $1)";

macro_rules! model_finals_body {
    () => {
        r"select coalesce(jsonb_agg(jsonb_build_object(
         'event_id', e.id, 'at_ms', e.recorded_at_ms,
         'session_id', x.r ->> 'session_id', 'agent_id', x.r ->> 'agent_id',
         'execution_id', x.r ->> 'execution_id', 'cause', x.r ->> 'cause',
         'status', x.r -> 'evidence' -> 'status', 'error', x.r -> 'evidence' -> 'error',
         'text', x.r -> 'evidence' -> 'text', 'retries', x.r -> 'evidence' -> 'retries')
         order by e.id), '[]'::jsonb)
  from spawn_events e
 cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'execution.interrupted'
   and x.r ->> 'path' = 'final' and x.r ->> 'cause' in ('model_error', 'model_unavailable')
   and not exists (select 1 from told where tag = (x.r ->> 'session_id') || ' model-' || (x.r ->> 'execution_id'))"
    };
}

pub(crate) use model_finals_body;

pub(crate) const MODEL_FINALS: &str = concat!(
    crate::missions::supervisor_told_cte!(),
    model_finals_body!()
);

impl PostgresStore {
    pg_methods! {
        /// Final model error records not yet told to the supervisor (`MODEL_FINALS`).
        pub fn model_finals(&self) -> Result<Value, StoreError> { query_json(MODEL_FINALS) }
        /// Candidate sessions inspected by recovery (`RECOVERY_SESSIONS`).
        pub fn recovery_sessions(&self) -> Result<Value, StoreError> { query_json(RECOVERY_SESSIONS, &RECENT_MS) }
        /// Whether any recovery-relevant event exists above `after` (`RECOVERY_SIGNALS`).
        pub fn recovery_signals(&self, after: i64) -> Result<bool, StoreError> { query_scalar(RECOVERY_SIGNALS, &after) }
        /// One session's recovery facts (`RECOVERY_FACTS`).
        pub fn recovery_facts(&self, session: &SessionId) -> Result<Value, StoreError> { query_json(RECOVERY_FACTS, &session.as_str()) }
        /// Latest `host.loop_started` record (`LOOP_STARTED`).
        pub fn loop_started(&self) -> Result<Option<Value>, StoreError> { query_opt_json(LOOP_STARTED) }
        /// Whether recovery recorded an interruption of `session`'s latest execution (`RECOVERED`).
        pub fn recovered(&self, session: &SessionId) -> Result<bool, StoreError> { query_scalar(RECOVERED, &session.as_str()) }
    }
}
