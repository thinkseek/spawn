//! What a delivered task's worker did since the task reached it (objective
//! 211, GitHub #63 part 1): between delivered and reported the board had no
//! signal, and a task 30 to 74 minutes in delivered could not be told
//! working from hung. The data is the worker's own session: its engine's
//! output since the task's delivery.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Every task in state `delivered`, keyed by task id: `{since_ms, at_ms,
/// event, tool_calls}`.
///
/// - `since_ms`: the time of its latest `task.delivered` record (a task sent
///   back and delivered again counts from the latest delivery).
/// - `at_ms`, `event`: its session's latest engine output after that record
///   (by event id), source `claude` as its transcript gives it:
///   `model.usage`, `tool.started`, `tool.completed`, `tool.failed`,
///   `turn.stopped`, `turn.failed`, `job.started`, `job.ended`; both null
///   when there is none. Never the Bridge's `screen.observed` (a pane stuck
///   on a spinner is refreshed as busy), the Observer's judgements or a
///   checkpoint, and never the engine's input: `message.received` (a prompt
///   reaching the engine) and `message.taken` (the engine taking a typed
///   command's marker) come at +0 s after every delivery as the brief
///   arrives, so a worker hung right after its brief would read as moved.
/// - `tool_calls`: its session's `tool.started` events (source `claude`)
///   after that record.
/// - A task delivered to a remote agent job (the record names its
///   `remote_job`, AR-5C) is busy by that job's own events too: its usage
///   (source `usage`) and its node's `agent.observed` entries under the
///   job's execution (`exec_<job_id>`) count toward `at_ms`/`event`, the entries of event
///   kind `tool_started` toward `tool_calls`. Its worker's session on this
///   host may hold nothing at all.
///
/// Bounded by the delivered tasks and their tool calls since delivery, never
/// by how long a session is: the delivery record through
/// `spawn_events_control_record`, the latest output as one backward step of
/// the `(session_id, event_name, id)` index per output name down to the
/// record's id, the calls as that index's range over the session's
/// `tool.started` from the record's id; a remote job's events through
/// `spawn_events_remote_execution`. Kept out of `MISSION_BOARD`: the
/// supervisor's login reads the board and may not read `spawn_events`.
pub(crate) const TASK_ACTIVITY: &str = r"
select coalesce(jsonb_object_agg(t.id::text, jsonb_build_object(
         'since_ms', d.recorded_at_ms, 'at_ms', o.recorded_at_ms, 'event', o.event_name,
         'tool_calls', c.calls + r.calls)), '{}'::jsonb)
  from mission_tasks t
 cross join lateral (
       select e.id, e.recorded_at_ms,
              e.kind -> 'detail' -> 'record' ->> 'remote_job' as remote_job
         from spawn_events e
        where e.session_id = 'session_control' and e.event_name = 'control.recorded'
          and e.kind -> 'detail' -> 'record' ->> 'id' = t.id::text
          and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
        order by e.session_seq desc
        limit 1) d
  left join lateral (
       select u.id, u.recorded_at_ms, u.event_name
         from (select l.id, l.recorded_at_ms, l.event_name
                 from unnest(array['model.usage', 'tool.started', 'tool.completed',
                                   'tool.failed', 'turn.stopped', 'turn.failed',
                                   'job.started', 'job.ended']) n(name)
                cross join lateral (
                      select e.id, e.recorded_at_ms, e.event_name
                        from spawn_events e
                       where e.session_id = t.session_id and e.event_name = n.name
                         and e.id > d.id and e.source = 'claude'
                       order by e.id desc
                       limit 1) l
               union all
               select x.id, x.recorded_at_ms, x.event_name
                 from (select e.id, e.recorded_at_ms, e.event_name
                         from spawn_events e
                        where e.execution_id = 'exec_' || d.remote_job and e.id > d.id
                          and (e.source = 'usage' or e.event_name = 'agent.observed')
                        order by e.id desc
                        limit 1) x) u
        order by u.id desc
        limit 1) o on true
 cross join lateral (
       select count(*) as calls
         from spawn_events e
        where e.session_id = t.session_id and e.event_name = 'tool.started'
          and e.id > d.id and e.source = 'claude') c
 cross join lateral (
       select count(*) as calls
         from spawn_events e
        where e.execution_id = 'exec_' || d.remote_job and e.id > d.id
          and (e.source = 'usage' or e.event_name = 'agent.observed')
          and e.event_name = 'agent.observed'
          and e.kind -> 'detail' ->> 'event_kind' = 'tool_started') r
 where t.state = 'delivered'";

/// Persisted `agent.observed` row read from `spawn_events`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedEventRow {
    /// Monotonic `spawn_events.id`.
    pub id: i64,
    /// UTC event recording timestamp in milliseconds.
    pub recorded_at_ms: i64,
    /// Associated execution id (`exec_agent-...`), when present.
    pub execution_id: Option<String>,
    /// Producer idempotency key (`source_event_id`), when present.
    pub source_event_id: Option<String>,
    /// Raw JSON `EventKind::AgentObserved` payload (`{ name, detail }`).
    pub kind: Value,
}

const RECENT_AGENT_OBSERVED: &str = r"
select id, recorded_at_ms, execution_id, source_event_id, kind from (
  select distinct on (u.id) u.id, u.recorded_at_ms, u.execution_id, u.source_event_id, u.kind from (
    (select e.id, e.recorded_at_ms, e.execution_id, e.source_event_id, e.kind from spawn_events e
      where $1::text is not null and e.execution_id = $1::text and e.event_name = 'agent.observed'
      order by e.id desc limit $3::bigint)
    union all
    (select e.id, e.recorded_at_ms, e.execution_id, e.source_event_id, e.kind from spawn_events e
      where $2::text is not null
        and e.session_id = 'session_term_'
            || coalesce(nullif(lower(regexp_replace(left($2::text, 16), '[^A-Za-z0-9_-]', '_', 'g')), ''), 'term')
            || '_' || left(encode(sha256(convert_to($2::text, 'UTF8')), 'hex'), 16)
        and e.event_name = 'agent.observed' and e.kind -> 'detail' ->> 'terminal_address' = $2::text
      order by e.id desc limit $3::bigint)
  ) u order by u.id desc limit $3::bigint
) recent order by id asc";

const LATEST_SESSION_REMOTE_EXECUTION: &str = r"
select execution_id from (
  (select e.execution_id, e.recorded_at_ms as at_ms from spawn_events e
    where e.session_id = $1 and e.execution_id like 'exec_agent-%' order by e.session_seq desc limit 1)
  union all
  (select 'exec_' || rj.job as execution_id, coalesce(t.delivered_at_ms, t.updated_at_ms, t.created_at_ms) as at_ms
     from mission_tasks t
    cross join lateral (
      select coalesce(spawn_task_remote_job(t.id),
        (select j.job_id from spawn_remote_jobs j where j.task_id = t.id and j.kind = 'agent'
          order by j.enqueued_at_ms desc limit 1)) as job) rj
    where t.session_id = $1 and rj.job is not null
    order by coalesce(t.delivered_at_ms, t.updated_at_ms, t.created_at_ms) desc, t.id desc limit 1)
) cand order by at_ms desc limit 1";

impl PostgresStore {
    /// What each delivered task's worker did since the task reached it
    /// (`TASK_ACTIVITY`), keyed by task id. Needs read access to
    /// `spawn_events` (the owner, the dashboard's reader).
    pub fn task_activity(&self) -> Result<Value, StoreError> {
        self.query_json(TASK_ACTIVITY, &[])
    }

    /// Fetch the newest `limit` persisted `agent.observed` rows matching
    /// `execution_id` and/or `terminal_address`, returned chronologically.
    pub fn recent_agent_observed(
        &self,
        execution_id: Option<&str>,
        terminal_address: Option<&str>,
        limit: i64,
    ) -> Result<Vec<ObservedEventRow>, StoreError> {
        if limit <= 0 || (execution_id.is_none() && terminal_address.is_none()) {
            return Ok(Vec::new());
        }
        let capped = limit.clamp(1, 1000);
        let rows = self.query(
            RECENT_AGENT_OBSERVED,
            &[&execution_id, &terminal_address, &capped],
        )?;
        Ok(rows
            .into_iter()
            .map(|r| ObservedEventRow {
                id: r.get(0),
                recorded_at_ms: r.get(1),
                execution_id: r.get(2),
                source_event_id: r.get(3),
                kind: r.get(4),
            })
            .collect())
    }

    /// Find the latest remote `exec_agent-...` execution linked to `session_id`.
    pub fn latest_session_remote_execution(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(self
            .query_opt(LATEST_SESSION_REMOTE_EXECUTION, &[&session_id])?
            .map(|row| row.get(0)))
    }
}
