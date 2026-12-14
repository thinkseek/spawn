//! Alerts: the loop's `alert.fired` and `alert.cleared` records, folded into
//! `spawn_alerts` (docs/fleet-architecture.md, "Alerts"; docs/storage.md,
//! "Alerts").
//!
//! The loop computes each transition from records and readings and records it
//! through the owner-only `spawn_alert_record`; the store refuses a second
//! `alert.fired` for a key, an `alert.cleared` without its `alert.fired`, and
//! a second `alert.cleared`. An `alert.updated` (objective 219) sets an open
//! alert's `text` and `evidence` as its condition is now (its fire, state
//! and verdict unchanged), refused unless the key's alert is open, not a
//! notice, of that kind and subject, and the text is not empty. The reads below are the loop's way back after a
//! restart (its alerts and the facts it evaluates), and what
//! `spawn alerts --once`, `spawn alerts --follow` and `/api/alerts` show.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// The open and active missions' sources, for the `source_away` reading
/// (P12): `[{mission, sources}]`, by mission.
pub(crate) const MISSION_SOURCES: &str = "select coalesce(jsonb_agg(jsonb_build_object(
    'mission', id, 'sources', sources) order by id), '[]'::jsonb)
  from mission_missions where state in ('open', 'active')";

/// The open and active missions' gate directories and first sources: where a
/// `validator_defect`'s scenario is looked for (`gone` at a reading).
pub(crate) const MISSION_GATES: &str = "select coalesce(jsonb_agg(jsonb_build_object(
    'mission', id, 'gate', gate, 'source', sources ->> 0) order by id), '[]'::jsonb)
  from mission_missions where state in ('open', 'active')";

/// The remote gate jobs a task waits on (`spawn_remote_jobs`, kind `gate` or
/// `gate_shadow`), enqueued since `$1`: `[{task, job, state, enqueued_at_ms,
/// leased_at_ms, lease_expires_ms, timeout_ms}]`. A gate's verdict is a
/// `task.gated` record; while the job runs it writes none, so this ledger is
/// the only place the `task_gate_wait_stalled` watch can see a gate that is
/// underway (#742). `timeout_ms` is the grant's own `timeout_s` when the job
/// names one (a gate grants 7200 s): past it the run is over even if the
/// lease has not lapsed.
pub(crate) const GATE_JOBS: &str = "select coalesce(jsonb_agg(jsonb_build_object(
        'task', j.task_id, 'job', j.job_id, 'state', j.state,
        'node_id', j.node_id,
        'enqueued_at_ms', j.enqueued_at_ms,
        'leased_at_ms', j.leased_at_ms, 'lease_expires_ms', j.lease_expires_ms,
        'timeout_ms', case when jsonb_typeof(j.spec -> 'timeout_s') = 'number'
                           then (j.spec ->> 'timeout_s')::bigint * 1000 end)
      order by j.task_id, j.enqueued_at_ms), '[]'::jsonb)
  from spawn_remote_jobs j
 where j.kind in ('gate', 'gate_shadow')
   and j.task_id is not null
   and j.enqueued_at_ms >= $1";

/// Lower-bound `commit_xid` resolution for an arbitrary event-id cursor `$param`
/// under `commit_watermark_cte!()`, matching `event_log::READ_GLOBAL` and
/// `sessions::LOG_AFTER` so replay from a higher `id` with an earlier XID never
/// skips lower-`id` rows committed in later transactions.
macro_rules! xid_cursor_for {
    ($param:literal) => {
        concat!(
            "case
                when ",
            $param,
            "::bigint <= 0::bigint then '0'::xid8
                else coalesce(
                    (select w.commit_xid from spawn_events w where w.id = ",
            $param,
            "::bigint),
                    (select w.commit_xid
                       from spawn_events w
                      where w.id < ",
            $param,
            "::bigint
                        and w.commit_xid < wm.safe_xid
                      order by w.commit_xid desc, w.id desc
                      limit 1),
                    '0'::xid8
                )
            end"
        )
    };
}

/// The committed event frontier (`commit_watermark_cte!()` in `(commit_xid, id)`
/// order) and the database's clock, in one statement: an idle pass costs the
/// loop one statement (objective 023), while in-flight transactions hold back
/// the watermark so later commits on other sessions cannot jump past them.
pub(crate) const CLOCK: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    "
      select coalesce(top.commit_xid, '0'::xid8)::text as xid,
             coalesce(top.id, 0) as id,
             spawn_now_ms() as now_ms,
             wm.wm_raced
        from wm
        left join lateral (
            select commit_xid, id
              from spawn_events
             where commit_xid < wm.safe_xid
             order by commit_xid desc, id desc
             limit 1
        ) top on true"
);

/// For a typed message (`spawn_command_message`'s `typed`):
/// `read_since_typed`, how many transcript lines of its session the Bridge
/// recorded strictly after it was typed (events of source `claude`, read only
/// from the transcript; at most 100 counted). The event id orders lines that
/// share the typing's millisecond, through `spawn_events_claude_time`. Zero
/// means Spawn has read nothing of the transcript since, so the missing marker
/// says nothing of the agent; a positive count means the transcript moved,
/// which suppresses a new alert or clears an open one (issue #66 Part 1). The
/// count is read before the alert's bound too, so an already-moved transcript
/// suppresses the pending message at its first reading. An object to `||` onto
/// the message's row (empty for every other message), as `k` and `m` the
/// queries below name them.
macro_rules! read_since_typed {
    () => {
        r"
        || case when (m.message ->> 'typed')::boolean
                then jsonb_build_object('read_since_typed', (
                       select count(*) from (
                         select 1
                           from (select (m.message ->> 'typed_at_ms')::bigint as typed_at,
                                        coalesce((select min(t.id) from spawn_events t
                                                   where t.session_id = k.session_id
                                                     and t.source = 'bridge'
                                                     and t.source_event_id = 'cmd_' || k.id || ':typed'),
                                                 0) as typed_id) typing
                           cross join lateral (
                             select 1 from spawn_events e
                              where e.session_id = k.session_id and e.source = 'claude'
                                and e.recorded_at_ms >= typing.typed_at
                                and (e.recorded_at_ms > typing.typed_at
                                     or (e.recorded_at_ms = typing.typed_at
                                         and e.id > typing.typed_id))
                              limit 100) r) counted))
                else '{}'::jsonb end as row"
    };
}

/// The messages the `message_not_taken` alert reads (objective 045;
/// `spawn_command_message`), on the database's clock: `{now_ms, max_id,
/// messages}`, `max_id` the newest command read (or `$2`), `messages` each
/// read command that types a message, with its agent, session, action,
/// creation and `spawn_command_message`'s facts (`tracked`, `taken`,
/// `not_taken`, `due_ms`, `typed`, `ended`, `state`). `$1` the bound in
/// milliseconds (SPAWN_MESSAGE_TAKEN_SECS). This one reads what the step
/// needs when the log moved, a scan or two when nothing is new (objective
/// 023): the commands after `$2`; the pending messages `$3` that fell due;
/// and the open alerts' `$4` whose session recorded a `message.taken`, an
/// `execution.ended`, a `command.finished` (a cancel or failure) or a transcript event
/// (source `claude`) at or after `$5` (what clears one).
pub(crate) const MESSAGES_SINCE: &str = concat!(
    r#"
with fresh as (select k.* from spawn_commands k where k.id > $2),
candidates as (
  -- A session whose transcript never held a marker tracks nothing
  -- (`spawn_command_message`): its new commands are not read further.
  select k.* from fresh k
   where exists (select 1 from spawn_events e
                  where e.session_id = k.session_id and e.event_name = 'message.taken')
  union
  select k.* from spawn_commands k where cardinality($3::bigint[]) > 0 and k.id = any($3)
  union
  select k.* from spawn_commands k
   where cardinality($4::bigint[]) > 0 and k.id = any($4)
     and (exists (select 1 from spawn_events e
                   where e.session_id = k.session_id
                     and e.event_name in ('message.taken', 'execution.ended', 'command.finished')
                     and e.recorded_at_ms >= $5)
          or exists (select 1 from spawn_events e
                      where e.session_id = k.session_id and e.source = 'claude'
                        and e.recorded_at_ms >= $5)))
select jsonb_build_object(
  'now_ms', spawn_now_ms(),
  'max_id', greatest($2, coalesce((select max(id) from fresh), $2)),
  'messages', coalesce((select jsonb_agg(x.row order by x.id) from (
      select k.id, jsonb_build_object(
               'command_id', k.id, 'agent_id', k.agent_id, 'session_id', k.session_id,
               'action', k.action ->> 'type', 'created_at_ms', k.created_at_ms) || m.message
"#,
    read_since_typed!(),
    r#"
        from candidates k
        cross join lateral (
          select spawn_command_message(k.id, k.session_id, k.action, k.state, k.succeeded,
                                       k.created_at_ms, k.finished_at_ms, $1,
                                       (select spawn_messages_marked_from()),
                                       spawn_now_ms()) as message) m
       where m.message is not null) x), '[]'::jsonb))"#
);

/// [`MESSAGES_SINCE`] as the step's start reads them: every command that
/// can be a message not taken (each live session's commands from its
/// execution's own start on: an input typed into that execution came after
/// it, one before it was typed into an execution that ended or failed; and
/// every unfinished command), with those of `$2` (the open alerts'), and the
/// newest command id.
pub(crate) const MESSAGES_ALL: &str = concat!(
    r#"
with live as (
  select l.session_id, l.from_command
    from spawn_session_state t
    cross join lateral (
      select s.session_id, (s.kind -> 'detail' ->> 'command_id')::bigint as from_command,
             s.execution_id
        from spawn_events s
       where s.session_id = t.session_id and s.event_name = 'execution.started'
       order by s.id desc limit 1) l
   where not exists (select 1 from spawn_events x
                      where x.session_id = l.session_id and x.event_name = 'execution.ended'
                        and x.source = 'bridge' and x.execution_id = l.execution_id)),
candidates as (
  select k.* from spawn_commands k join live l
      on k.session_id = l.session_id and k.id >= l.from_command
  union
  select k.* from spawn_commands k where k.state not in ('finished', 'failed', 'cancelled')
  union
  select k.* from spawn_commands k where k.id = any($2))
select jsonb_build_object(
  'now_ms', spawn_now_ms(),
  'max_id', coalesce((select max(id) from spawn_commands), 0),
  'messages', coalesce((select jsonb_agg(x.row order by x.id) from (
      select k.id, jsonb_build_object(
               'command_id', k.id, 'agent_id', k.agent_id, 'session_id', k.session_id,
               'action', k.action ->> 'type', 'created_at_ms', k.created_at_ms) || m.message
"#,
    read_since_typed!(),
    r#"
        from candidates k
        cross join lateral (
          select spawn_command_message(k.id, k.session_id, k.action, k.state, k.succeeded,
                                       k.created_at_ms, k.finished_at_ms, $1,
                                       (select spawn_messages_marked_from()),
                                       spawn_now_ms()) as message) m
       where m.message is not null) x), '[]'::jsonb))"#
);

/// The database's clock alone, the one every bound is measured by.
pub(crate) const NOW: &str = "select spawn_now_ms()";

/// The missions and tasks the loop compares a record against, with what a
/// task's delivery bound needs (its `task.assigned` record, and whether its
/// agent holds a delivered or reported task).
///
/// SQL predicate evaluating `pg_visible_in_snapshot($xid, snap)` against a
/// textual `pg_current_snapshot()::text` (`"xmin:xmax:xip1,xip2,..."`) bound
/// as parameter `$param`.
macro_rules! snapshot_visible_pred {
    ($xid:literal, $param:literal) => {
        concat!(
            "((",
            $xid,
            "::text)::numeric < nullif(split_part(",
            $param,
            ", ':', 1), '')::numeric or ((",
            $xid,
            "::text)::numeric < nullif(split_part(",
            $param,
            ", ':', 2), '')::numeric and (nullif(split_part(",
            $param,
            ", ':', 3), '') is null or not (",
            $xid,
            "::text = any(string_to_array(nullif(split_part(",
            $param,
            ", ':', 3), ''), ','))))))"
        )
    };
}

/// `watermark` / `watermark_xid` and `clock` / `clock_xid` report the same
/// snapshot's strict `< wm.safe_xid` frontier in `(commit_xid, id)` order.
/// `snapshot` / `snapshot_xmax` export `pg_current_snapshot()` from that exact
/// statement snapshot so callers can replay only records visible in `MIRROR`'s
/// snapshot at start and later exclude them in [`CONTROL`] without skipping
/// earlier-XID concurrent control writers that commit afterwards.
pub(crate) const MIRROR: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    r", clock_top as (
  select e.commit_xid, e.id
    from spawn_events e, wm
   where e.commit_xid < wm.safe_xid
   order by e.commit_xid desc, e.id desc
   limit 1
)
select jsonb_build_object(
  'now_ms', spawn_now_ms(),
  'watermark', coalesce((select c.id from clock_top c), 0),
  'watermark_xid', coalesce((select c.commit_xid from clock_top c), '0'::xid8)::text,
  'clock', coalesce((select c.id from clock_top c), 0),
  'clock_xid', coalesce((select c.commit_xid from clock_top c), '0'::xid8)::text,
  'snapshot', pg_current_snapshot()::text,
  'snapshot_xmax', pg_snapshot_xmax(pg_current_snapshot())::text,
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
        'id', m.id, 'state', m.state, 'halted', m.halted, 'accept', m.accept,
        'gated', m.gate is not null, 'gate_rejections', m.gate_rejections,
        'gate_rejection_objective', m.gate_rejection_objective,
        'gate_aborts', m.gate_aborts, 'gate_room_escalated', m.gate_room_escalated,
        'closed_event', (select max(e.id) from spawn_events e
                          where e.session_id = 'session_control'
                            and e.event_name = 'control.recorded'
                            and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.closed'
                            and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text),
        -- It takes its work from an objective backlog, and, when it is not
        -- closed and has tasks but none in work, the record that ended its
        -- last one (objective 058, `mission_idle`).
        'backlog', jsonb_typeof(m.objectives) = 'object',
        -- The owner's pause it is in (objective 099): no `mission_idle`
        -- while it lasts, and its unpause starts the idle time again.
        'paused', m.pause_event is not null,
        'idle', case when m.state in ('open', 'active')
                          and jsonb_typeof(m.objectives) = 'object'
                          and exists (select 1 from mission_tasks k where k.mission_id = m.id)
                          and not exists (select 1 from mission_tasks k
                                           where k.mission_id = m.id
                                             and k.state not in ('landed', 'accepted', 'cancelled'))
                     then (select jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms)
                             from spawn_events e
                            where e.session_id = 'session_control'
                              and e.event_name = 'control.recorded'
                              and ((e.kind -> 'detail' -> 'record' ->> 'type'
                                      in ('task.landed', 'task.cancelled', 'task.aborted',
                                          'task.over_budget', 'task.reviewed', 'task.gated')
                                    and e.kind -> 'detail' -> 'record' ->> 'id'
                                      in (select k.id::text from mission_tasks k
                                           where k.mission_id = m.id))
                                or (e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.unpaused'
                                    and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text))
                            order by e.id desc limit 1) end)
      order by m.id) from mission_missions m), '[]'::jsonb),
  'tasks', coalesce((select jsonb_agg(jsonb_build_object(
        'id', k.id, 'mission', k.mission_id, 'state', k.state, 'agent_id', k.agent_id,
        'session_id', k.session_id, 'objective', k.objective, 'revisions', k.revisions,
        'assigned_event', (select max(e.id) from spawn_events e
                            where e.session_id = 'session_control'
                              and e.event_name = 'control.recorded'
                              and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
                              and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text),
        'assigned_at_ms', (select max(e.recorded_at_ms) from spawn_events e
                            where e.session_id = 'session_control'
                              and e.event_name = 'control.recorded'
                              and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
                              and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text),
        'agent_free', not exists (select 1 from mission_tasks o
                                   where o.agent_id = k.agent_id
                                     and o.state in ('delivered', 'reported')),
        -- A task the load-sensitive bound parked: the `task.gated` record
        -- that parked it (`task_parked`), read only for such a task.
        'parked', case when k.gate_parked_pushed is not null then
            (select jsonb_build_object('event_id', e.id,
                                       'record', e.kind -> 'detail' -> 'record')
               from spawn_events e
              where e.session_id = 'session_control'
                and e.event_name = 'control.recorded'
                and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
                and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
                and e.kind -> 'detail' -> 'record' ->> 'evidence' = 'load_sensitive_parked'
              order by e.id desc limit 1) end)
      order by k.id) from mission_tasks k), '[]'::jsonb)) as payload,
  wm.wm_raced
  from wm"
);

/// SQL: one alert row `a` of `spawn_alerts` as a JSON object, aggregated in
/// the order the alerts were fired (the `jsonb_agg` argument of `ROWS` and
/// `ROWS_OF`).
macro_rules! alert_rows {
    () => {
        r"jsonb_build_object(
        'key', a.key, 'kind', a.kind, 'subject', a.subject, 'state', a.state,
        'notice', a.notice, 'text', a.text, 'evidence', a.evidence,
        'fired_event_id', a.fired_event_id, 'fired_at_ms', a.fired_at_ms,
        'cleared_event_id', a.cleared_event_id, 'cleared_at_ms', a.cleared_at_ms,
        'cleared_evidence', a.cleared_evidence)
      order by a.fired_at_ms, a.key"
    };
}

/// Every alert row, and the newest transition event id: the loop reads its
/// alerts back after a restart, and fires nothing twice.
pub(crate) const ROWS: &str = concat!(
    r"
select jsonb_build_object(
  'cursor', coalesce((select greatest(coalesce(max(fired_event_id), 0),
                                      coalesce(max(cleared_event_id), 0))
                        from spawn_alerts), 0),
  'rows', coalesce((select jsonb_agg(",
    alert_rows!(),
    r") from spawn_alerts a), '[]'::jsonb))"
);

/// The alert rows of the kinds `$1` names, each and in the order `ROWS`
/// gives them: what a reader of a few kinds reads, not every alert ever
/// fired.
pub(crate) const ROWS_OF: &str = concat!(
    r"
select coalesce(jsonb_agg(",
    alert_rows!(),
    r"), '[]'::jsonb) from spawn_alerts a where a.kind = any($1)"
);

/// The open alert rows of the kinds `$1` names, each and in the order
/// `ROWS` gives them: read by the dispatcher to route open operational
/// alerts to `agent_supervisor` without scanning cleared history.
pub(crate) const OPEN_ROWS_OF: &str = concat!(
    r"
select coalesce(jsonb_agg(",
    alert_rows!(),
    r"), '[]'::jsonb) from spawn_alerts a where a.state = 'open' and a.kind = any($1)"
);

/// The committed control records after `$1` (in `(commit_xid, id)` order) below
/// the `xid8` watermark, at most `$2`, optionally excluding transactions already
/// visible in the textual snapshot `$3` (`pg_current_snapshot()::text`): what
/// the loop has not looked at yet. `next` / `next_xid` mark the batch's last row
/// (or `$1` when empty), and `watermark` / `watermark_xid` record this query's
/// own snapshot frontier so the caller never replays records committed between
/// `CLOCK` and `CONTROL`.
pub(crate) const CONTROL: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    r", top as (
  select coalesce(t.commit_xid, '0'::xid8) as commit_xid,
         coalesce(t.id, 0::bigint) as id
    from wm
    left join lateral (
        select e.commit_xid, e.id
          from spawn_events e
         where e.commit_xid < wm.safe_xid
         order by e.commit_xid desc, e.id desc
         limit 1
    ) t on true
), pos as (
  select ",
    xid_cursor_for!("$1"),
    r" as after_xid,
         greatest($1::bigint, 0::bigint) as after_id
    from wm
), batch as (
  select e.commit_xid, e.id, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record
    from spawn_events e, wm, pos
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.commit_xid < wm.safe_xid
     and (e.commit_xid, e.id) > (pos.after_xid, pos.after_id)
     and ($3::text is null or not ",
    snapshot_visible_pred!("e.commit_xid", "$3"),
    r")
   order by e.commit_xid, e.id limit $2
), last_row as (
  select b.commit_xid, b.id
    from batch b
   order by b.commit_xid desc, b.id desc
   limit 1
)
select jsonb_build_object(
          'next', coalesce((select l.id from last_row l), $1),
          'next_xid', coalesce((select l.commit_xid from last_row l), pos.after_xid)::text,
          'watermark', top.id,
          'watermark_xid', top.commit_xid::text,
          'records', coalesce((
              select jsonb_agg(jsonb_build_object(
                    'event_id', b.id, 'commit_xid', b.commit_xid::text,
                    'at_ms', b.recorded_at_ms, 'record', b.record)
                  order by b.commit_xid, b.id)
                from batch b
          ), '[]'::jsonb)) as payload,
       wm.wm_raced
  from wm, pos, top"
);

/// The transcript archive's committed events after `$1` in `(commit_xid, id)`
/// order strictly below the `xid8` watermark (objective 193, `archive_failed`).
pub(crate) const ARCHIVES: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    r", pos as (
  select ",
    xid_cursor_for!("$1"),
    r" as after_xid,
         greatest($1::bigint, 0::bigint) as after_id
    from wm
)
select coalesce((
         select jsonb_agg(jsonb_build_object(
                  'event_id', e.id, 'name', e.event_name, 'agent_id', e.agent_id,
                  'session_id', e.session_id, 'at_ms', e.recorded_at_ms,
                  'native', e.kind -> 'detail' ->> 'native',
                  'reason', e.kind -> 'detail' ->> 'reason')
                order by e.commit_xid, e.id)
           from spawn_events e
          where e.event_name in ('archive.failed', 'archive.resumed')
            and e.commit_xid < wm.safe_xid
            and (e.commit_xid, e.id) > (pos.after_xid, pos.after_id)
       ), '[]'::jsonb) as payload,
       wm.wm_raced
  from wm, pos"
);

/// The alert-family record types both history reads keep. One list, so a type
/// added to the first page is on every later page too. `concat!` only accepts
/// a literal or a macro that expands to one, the same way
/// [`snapshot_visible_pred`] does.
macro_rules! history_record_types {
    () => {
        "('mission.halted', 'mission.resumed', 'source.moved', 'admission.waiting', 'admission.admitted',
              'backup.dumped', 'backup.bundled', 'backup.verified',
              'backup.drilled.controllers', 'backup.drilled.missions',
              'backup.drilled.transcripts', 'backup.drilled.sync',
              'execution.interrupted', 'execution.cleared', 'host.judge')"
    };
}

/// The records the alert conditions read, newest last in `(commit_xid, id)` order,
/// since `$1`, at most `$2`, optionally restricted to transactions visible in
/// the textual snapshot `$3` (`pg_current_snapshot()::text`): the ones objectives
/// 028, 029, 031 and 033 define, and the halt and resume, so a loop that
/// restarted still knows what is pending. The first page of a startup replay;
/// later pages are [`HISTORY_PAGE`].
pub(crate) const HISTORY: &str = concat!(
    r"
select coalesce(jsonb_agg(jsonb_build_object(
      'event_id', x.id, 'commit_xid', x.commit_xid::text,
      'at_ms', x.recorded_at_ms, 'record', x.record)
    order by x.commit_xid, x.id), '[]'::jsonb)
from (select e.id, e.commit_xid, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record
        from spawn_events e
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.recorded_at_ms >= $1
         and ($3::text is null or ",
    snapshot_visible_pred!("e.commit_xid", "$3"),
    r")
         and e.kind -> 'detail' -> 'record' ->> 'type' in ",
    history_record_types!(),
    r"
       order by e.commit_xid, e.id
       limit $2) x"
);

/// One page of [`HISTORY`] strictly after the keyset cursor `($4, $5)` in
/// `(commit_xid, id)` order. PostgreSQL 16 `xid8` is an unsigned 64-bit
/// monotonic transaction id; casting it `::text::numeric` compares it against
/// the decimal text of the cursor parameter in the same unsigned 64-bit total
/// order as `CommittedWatermark`'s `u64` `commit_xid`. A caller pages by
/// feeding the previous page's last `(commit_xid, id)` until a page returns
/// fewer than `$2` rows, all inside one fixed snapshot `$3`.
pub(crate) const HISTORY_PAGE: &str = concat!(
    r"
select coalesce(jsonb_agg(jsonb_build_object(
      'event_id', x.id, 'commit_xid', x.commit_xid::text,
      'at_ms', x.recorded_at_ms, 'record', x.record)
    order by x.commit_xid, x.id), '[]'::jsonb)
from (select e.id, e.commit_xid, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record
        from spawn_events e
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.recorded_at_ms >= $1
         and ($3::text is null or ",
    snapshot_visible_pred!("e.commit_xid", "$3"),
    r")
         and (e.commit_xid::text::numeric, e.id) > ($4::text::numeric, $5::bigint)
         and e.kind -> 'detail' -> 'record' ->> 'type' in ",
    history_record_types!(),
    r"
       order by e.commit_xid, e.id
       limit $2) x"
);

/// The entry time of each task's current `revise`/`reported` episode
/// (`TASK_STALL_SINCE`), reconstructed for a restarted alerts loop.
/// [`MIRROR`] carries only the folded current state with no entry time, and
/// [`HISTORY`] replays only alert-family record types (its revision guard
/// would also skip an old task record against the folded revision count), so
/// the two stall bounds in `alerts/tasks.rs` rebuild their `since` fields
/// from the control stream here. The state mapping mirrors
/// `tasks.rs::task_state_after`; a *run* is a maximal contiguous stretch of
/// one mapped state per task (unmapped records such as `host_fault` are
/// invisible, exactly as in the fold), and the start of the run matching the
/// task's folded current state is the timestamp the live fold assigned when
/// that state was entered — same-state repeats do not re-time the episode.
pub(crate) const TASK_STALL_SINCE: &str = r"
with ev as (
  select e.id as event_id,
         e.recorded_at_ms as at_ms,
         e.kind -> 'detail' -> 'record' ->> 'id' as task_id,
         case
           when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned' then 'assigned'
           when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered' then 'delivered'
           when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported' then 'reported'
           when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' then case
             e.kind -> 'detail' -> 'record' ->> 'verdict'
             when 'accepted' then 'landing'
             when 'rejected' then 'revise'
             when 'conflict' then 'revise'
             when 'incompatible' then 'revise'
             when 'stale' then case when m.accept = 'gate' then 'reported' else 'accepted' end
             else null
           end
           when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reviewed' then case
             when e.kind -> 'detail' -> 'record' ->> 'accepted' = 'true' then 'accepted'
             else 'revise'
           end
           when e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed' then 'landed'
           when e.kind -> 'detail' -> 'record' ->> 'type' in
                ('task.aborted', 'task.over_budget', 'task.cancelled') then 'cancelled'
           else null
         end as state
    from spawn_events e
    join mission_tasks k on k.id::text = e.kind -> 'detail' -> 'record' ->> 'id'
    join mission_missions m on m.id = k.mission_id
   where e.session_id = 'session_control'
     and e.event_name = 'control.recorded'
     -- Only tasks currently sitting in one of the two watched states are
     -- reconstructed; every mapped record of such a task still feeds the
     -- run numbering below.
     and k.state in ('revise', 'reported')
),
tr as (
  select task_id, state, at_ms, event_id,
         lag(state) over (partition by task_id order by event_id) as prev_state
    from ev
   where state is not null
),
runs as (
  select task_id, state, at_ms, event_id,
         sum(case when prev_state is null or prev_state <> state then 1 else 0 end)
           over (partition by task_id order by event_id
                 rows between unbounded preceding and current row) as run_no
    from tr
),
current_run as (
  select k.id as task_id,
         k.state as current_state,
         max(r.run_no) filter (where r.state = k.state) as run_no
    from mission_tasks k
    left join runs r on r.task_id = k.id::text
   where k.state in ('revise', 'reported')
   group by k.id, k.state
)
select coalesce(jsonb_agg(jsonb_build_object(
         'task_id', c.task_id,
         'state', c.current_state,
         -- The run's first record in event order is the state-entry record
         -- the live fold timed with `note_stall_entry` (it feeds the
         -- record's `at_ms`); `min(at_ms)` could pick a later event whose
         -- recorded clock lagged, disagreeing with the in-memory fold.
         'since_ms', (select r.at_ms from runs r
                       where r.task_id = c.task_id::text
                         and r.run_no = c.run_no
                         and r.state = c.current_state
                       order by r.event_id asc
                       limit 1))
       order by c.task_id), '[]'::jsonb) as payload
  from current_run c";

/// The live `mission_source_reds` ledger (`SOURCE_REDS`): one reading row
/// per red episode — the real identity is `(source, scenario)`, so a source
/// red on several gate scenarios returns one row per scenario. The fold keeps
/// the first red record's `since_ms`/`event` for each episode while later red
/// records for the same episode move `main`/`failures`/`red_ms`, and
/// `source.main_green` deletes the matching `(source, scenario)` row — so
/// this read is restart-safe and needs no watermark. The source-level probe
/// accounting (`probed_ms`, `probed_candidates`) lives in
/// `mission_source_red_probes`, keyed by source, and is joined onto every
/// scenario row (the alert evidence carries `probed_ms`; the candidate
/// ledger feeds the GATED red model).
/// `failure_count` stays exact (the incident row carried 21 failures);
/// `failure_names` is bounded to the first five test names in SQL (ordinality
/// keeps the slice in array order) and the alert step bounds the line further
/// to three, never dumping the messages; `failure_classes` is the distinct
/// class list in first-occurrence order, also via ordinality so the alert
/// evidence is deterministic across reads.
/// `missions` lists the missions whose `sources` array names this source, so
/// the alert can cross-reference the spinning work.
pub(crate) const SOURCE_REDS: &str = r"
select jsonb_build_object('reds', coalesce((
  select jsonb_agg(jsonb_build_object(
           'source', r.source,
           'event', r.event,
           'main', r.main,
           'scenario', r.scenario,
           'since_ms', r.since_ms,
           'red_ms', r.red_ms,
           'probed_ms', p.probed_ms,
           'failure_count', jsonb_array_length(r.failures),
           'failure_names', (
             select coalesce(jsonb_agg(top5.name order by top5.ord), '[]'::jsonb)
               from (
                 select bounded.elem ->> 'test' as name, bounded.ord as ord
                   from jsonb_array_elements(r.failures) with ordinality
                        as bounded(elem, ord)
                  order by bounded.ord
                  limit 5
               ) top5),
           'failure_classes', (
             select coalesce(jsonb_agg(topc.cls order by topc.ord), '[]'::jsonb)
               from (
                 select bounded.elem ->> 'class' as cls,
                        min(bounded.ord) as ord
                   from jsonb_array_elements(r.failures) with ordinality
                        as bounded(elem, ord)
                  group by bounded.elem ->> 'class'
               ) topc),
           'tasks', r.tasks,
           'missions', coalesce((
             select jsonb_agg(m.id order by m.id)
               from mission_missions m
              where m.sources @> jsonb_build_array(r.source)), '[]'::jsonb)
         ) order by r.since_ms, r.source, r.scenario)
    from mission_source_reds r
    left join mission_source_red_probes p on p.source = r.source
), '[]'::jsonb)) as payload";

/// The current trailing run of consecutive `task.gated` `host_fault`
/// verdicts per mission (`HOST_FAULT_STREAKS`), reconstructed from the
/// control stream the same way the fold numbers gate history. A run is the
/// maximal suffix of a mission's gate verdicts ending at its newest
/// `task.gated`; any other verdict (`accepted`, `rejected`, `aborted`, …)
/// breaks it via the running segment counter. The red-main path records
/// `evidence = 'main_red'` as a `host_fault` verdict but increments no
/// mission counter: plain `gate_host_faults` counts toward no halt (the
/// `HALT_AFTER = 3` halt applies only to rejections/aborts), and the
/// `main_red` path drives neither backoff escalation nor the base-
/// disagreement alert — the 2026-12-01 incident had 19 such verdicts in a
/// row with no alert — so they are counted here and split out as
/// `main_reds` vs `other_host_faults`. Only missions still `open`/`active`
/// enter the `gated` CTE (the state filter is applied there, before
/// windowing, so a closed mission's history is never segmented); a
/// finished/dropped mission's run vanishes and its open alert clears. The
/// threshold is applied by the alert step from
/// `Settings.host_fault_streak` (a hardcoded default of 5, no env knob), so
/// the read returns every trailing run with its exact count and stable run
/// identity (`first_event`).
pub(crate) const HOST_FAULT_STREAKS: &str = r"
with gated as (
  select e.id as event_id,
         e.recorded_at_ms as at_ms,
         k.mission_id as mission,
         e.kind -> 'detail' -> 'record' ->> 'id' as task_id,
         e.kind -> 'detail' -> 'record' ->> 'verdict' as verdict,
         e.kind -> 'detail' -> 'record' ->> 'evidence' as evidence
    from spawn_events e
    join mission_tasks k
      on k.id::text = e.kind -> 'detail' -> 'record' ->> 'id'
    join mission_missions m
      on m.id = k.mission_id
   where e.session_id = 'session_control'
     and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
     and m.state in ('open', 'active')
),
numbered as (
  select g.*,
         sum(case when g.verdict is distinct from 'host_fault' then 1 else 0 end)
           over (partition by g.mission order by g.event_id
                 rows between unbounded preceding and current row) as segment
    from gated g
),
runs as (
  select mission, segment,
         count(*) as count,
         min(event_id) as first_event,
         max(event_id) as last_event,
         min(at_ms) as first_ms,
         max(at_ms) as last_ms,
         count(*) filter (where evidence = 'main_red') as main_reds,
         count(*) filter (where evidence is distinct from 'main_red') as other_host_faults,
         jsonb_agg(distinct task_id order by task_id) as task_ids
    from numbered
   where verdict = 'host_fault'
   group by mission, segment
)
select jsonb_build_object('streaks', coalesce((
  select jsonb_agg(jsonb_build_object(
           'mission', r.mission,
           'count', r.count,
           'first_event', r.first_event,
           'last_event', r.last_event,
           'first_ms', r.first_ms,
           'last_ms', r.last_ms,
           'main_reds', r.main_reds,
           'other_host_faults', r.other_host_faults,
           'task_ids', r.task_ids
         ) order by r.mission)
    from runs r
   where r.last_event = (select max(g.event_id) from gated g where g.mission = r.mission)
), '[]'::jsonb)) as payload";

/// The deploys' `deploy.finished` records after the event `$1` and up to
/// `$2` (or visible in textual snapshot `$5` when non-null) in
/// `(commit_xid, id)` order, recorded since `$3`, at most `$4`: what a restarted
/// loop replays for `deploy_failed`. [`HISTORY`] does not list them: the step
/// reads them from the last deploy record its `deploy_failed` alerts name
/// (`$1`), not from a time, so a failure that fired nothing while one was open
/// is not a new occurrence at every restart. A deploy restarts the loop and
/// only then records how it ended (deploy/deploy.sh), so its record is often
/// at or below the new loop's watermark, where no check feeds it.
pub(crate) const DEPLOYS: &str = concat!(
    r"
with bounds as (
  select
    case
      when $1::bigint <= 0::bigint then '0'::xid8
      else coalesce(
        (select w.commit_xid from spawn_events w where w.id = $1::bigint),
        (select w.commit_xid from spawn_events w where w.id < $1::bigint
          order by w.commit_xid desc, w.id desc limit 1),
        '0'::xid8
      )
    end as after_xid,
    greatest($1::bigint, 0::bigint) as after_id,
    case
      when $2::bigint <= 0::bigint then '0'::xid8
      else coalesce(
        (select w.commit_xid from spawn_events w where w.id = $2::bigint),
        (select w.commit_xid from spawn_events w where w.id < $2::bigint
          order by w.commit_xid desc, w.id desc limit 1),
        '0'::xid8
      )
    end as upto_xid,
    greatest($2::bigint, 0::bigint) as upto_id
)
select coalesce(jsonb_agg(jsonb_build_object(
      'event_id', x.id, 'at_ms', x.recorded_at_ms, 'record', x.record)
    order by x.commit_xid, x.id), '[]'::jsonb)
from (select e.id, e.commit_xid, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as record
        from spawn_events e, bounds b
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and (e.commit_xid, e.id) > (b.after_xid, b.after_id)
         and (
           ($5::text is null and $2::bigint > 0::bigint
             and (e.commit_xid, e.id) <= (b.upto_xid, b.upto_id))
           or ($5::text is not null and ",
    snapshot_visible_pred!("e.commit_xid", "$5"),
    r")
         )
         and e.recorded_at_ms >= $3
         and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished'
       order by e.commit_xid, e.id
       limit $4) x"
);

/// Every session's latest judgement, with its execution's end when the
/// session's current execution has ended (an end clears a stuck alert,
/// whatever its cause). The Observer keeps the latest judgement covering
/// the latest fact; the alert reads the same one.
///
/// The end is the session's latest `execution.started` or `execution.ended`
/// when that is an end, not an end after the latest judgement: the Observer
/// judges once more after every end (a rules judgement with no `stuck`), so
/// an end is never after the latest judgement of a session that ended. A
/// later `execution.started` (a resume) means the end is not current. Only
/// the Bridge's `execution.ended` is an end, as the store's own fold has it
/// (schema.sql: "a runner's exit report is no end"): a runner's late report
/// of an older execution, after the resume's start, would otherwise read a
/// live session as ended.
///
/// `execution_event` is the current execution's start (its
/// `execution.started` id) while it has not ended: a judged `agent_stuck`
/// holds its session for that execution only (issue #80), so a fresh
/// execution (a restart) is a new stretch even when no pass read the end
/// between them.
///
/// Two reads of the log whatever the number of sessions: the judgements,
/// and each session's latest start or end, joined once. (The live log's ten
/// judgements cost 21 scans a pass read as correlated subqueries, one per
/// judgement and one per end.)
///
/// The judgement's `evidence` comes without the session's `screen_tail`
/// and `task`, which the model was shown: they are most of a judgement's
/// bytes, this is read every pass the log moves, and the alert reads only
/// the evidence's durations (`progress_ms`, `quiet_ms`).
pub(crate) const OBSERVATIONS: &str = r"
with latest as (
  select e.session_id, e.agent_id, e.id, e.recorded_at_ms,
         case when jsonb_typeof(e.kind -> 'detail' -> 'observation' -> 'evidence') = 'object'
              then jsonb_set(e.kind -> 'detail' -> 'observation', '{evidence}',
                             (e.kind -> 'detail' -> 'observation' -> 'evidence')
                               - 'screen_tail'::text - 'task'::text)
              else e.kind -> 'detail' -> 'observation' end as observation
    from spawn_session_state s
    join spawn_events e on e.id = s.observation_event_id
   where s.observation_event_id is not null),
current as (
  select distinct on (e.session_id) e.session_id, e.id, e.event_name, e.kind
    from spawn_events e
    join latest l using (session_id)
   where (e.event_name = 'execution.started'
          or (e.event_name = 'execution.ended' and e.source = 'bridge'))
   order by e.session_id, e.id desc)
select coalesce(jsonb_agg(jsonb_build_object(
      'session_id', o.session_id, 'agent_id', o.agent_id, 'event_id', o.id,
      'at_ms', o.recorded_at_ms, 'observation', o.observation,
      'ended_event', o.ended_event, 'ended_cause', o.ended_cause,
      'execution_event', o.execution_event,
      'progress_event', o.progress_event)
    order by o.session_id), '[]'::jsonb)
from (select l.session_id, l.agent_id, l.id, l.recorded_at_ms, l.observation,
             case when x.event_name = 'execution.ended' then x.id end as ended_event,
             case when x.event_name = 'execution.ended'
                  then x.kind -> 'detail' ->> 'cause' end as ended_cause,
             case when x.event_name = 'execution.started' then x.id end as execution_event,
             (select max(p.id) from spawn_events p
               where p.session_id = l.session_id
                 and p.id > l.id
                 and (p.event_name in ('message.received', 'tool.started', 'tool.completed',
                                       'turn.stopped', 'job.started', 'job.ended')
                      or (p.event_name = 'artifact.committed'
                          and coalesce(p.kind -> 'detail' ->> 'reason', '') <> 'base_merged'))) as progress_event
        from latest l
        left join current x using (session_id)
       order by l.session_id) o";

/// Which of the sessions `$1` recorded, after the event `$2` (the same
/// position in its array: the judgement its judged `agent_stuck` fired
/// on), a judgement that ended its stuck stretch: a score under `$3`, or a
/// rules judgement with no score (issue #80, review 519-a F1). Read once
/// when the loop starts, for the stretches it rebuilds from the alert rows:
/// a hold that ended is not written anywhere, so a judged row stays its
/// session's newest after its stretch ended, while the loop ran or not.
/// The index on `(session_id, event_name, id)` finds each session's
/// judgements after its alert's.
pub(crate) const STUCK_ENDED: &str = r"
select coalesce(jsonb_agg(h.session_id order by h.session_id), '[]'::jsonb)
from unnest($1::text[], $2::bigint[]) h(session_id, after)
where exists (
  select 1 from spawn_events e
   where e.session_id = h.session_id and e.event_name = 'observation.recorded'
     and e.id > h.after
     and case when jsonb_typeof(e.kind -> 'detail' -> 'observation' -> 'stuck') = 'number'
              then (e.kind -> 'detail' -> 'observation' ->> 'stuck')::float8 < $3
              else e.kind -> 'detail' -> 'observation' ->> 'judge' = 'rules' end)";

/// Commands that finished failed after `$1`, oldest first: a notice each,
/// an owner's note excepted (the alert step skips those).
pub(crate) const FAILED_COMMANDS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
      'command', c.id, 'agent_id', c.agent_id, 'session_id', c.session_id,
      'principal', c.principal, 'action', c.action ->> 'type',
      'key', c.idempotency_key, 'error', left(coalesce(c.error, ''), 300),
      'finished_at_ms', c.finished_at_ms)
    order by c.id), '[]'::jsonb)
from spawn_commands c
where c.succeeded = false and c.finished_at_ms > $1";

/// The alerts the windows show: every open one, and every one fired or
/// cleared since `$1` (a notice is news within the window only). Each row's
/// `outcome` (objective 092): null while open (and for a notice), the
/// owner's verdict (`right`, `false`, `stale`, `duplicate`) when judged,
/// else `cleared` when its condition cleared it.
pub(crate) const ALERTS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
      'key', a.key, 'kind', a.kind, 'subject', a.subject, 'state', a.state,
      'fired_event_id', a.fired_event_id, 'fired_at_ms', a.fired_at_ms,
      'evidence', a.evidence,
      'cleared_event_id', a.cleared_event_id, 'cleared_at_ms', a.cleared_at_ms,
      'cleared_evidence', a.cleared_evidence, 'text', a.text,
      'verdict', a.verdict, 'judged_at_ms', a.judged_at_ms,
      'outcome', case when a.verdict is not null then a.verdict
                      when a.state = 'cleared' then 'cleared' end,
      'scored_at_ms', (select s.scored_at_ms from spawn_alert_scores s where s.key = a.key))
    order by a.fired_at_ms, a.key), '[]'::jsonb)
from spawn_alerts a
where a.state = 'open' or a.fired_at_ms >= $1
   or coalesce(a.cleared_at_ms, 0) >= $1";

/// The needs (alerts, never notices) fired at or after `$1`, through
/// `spawn_alerts_time` (objective 148): how many fired, how many the owner
/// judged and how many of those right. What "Needs you is right" is read
/// from; a clearing is never counted.
pub(crate) const NEEDS_JUDGED: &str = r"
select jsonb_build_object(
      'fired', count(*),
      'judged', count(a.verdict),
      'right', count(*) filter (where a.verdict = 'right'))
from spawn_alerts a
where not a.notice and a.fired_at_ms >= $1";

/// The transitions recorded after event `$1`, oldest first, at most `$2`:
/// what `spawn alerts --follow` prints as they are recorded.
pub(crate) const TRANSITIONS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
      'transition', t.transition, 'key', t.key, 'kind', t.kind, 'subject', t.subject,
      'event_id', t.event_id, 'at_ms', t.at_ms, 'evidence', t.evidence, 'notice', t.notice)
    order by t.event_id, t.transition), '[]'::jsonb)
from (select 'fired' as transition, a.key, a.kind, a.subject,
             a.fired_event_id as event_id, a.fired_at_ms as at_ms,
             a.evidence, a.notice
        from spawn_alerts a where a.fired_event_id > $1
      union all
      select 'cleared', a.key, a.kind, a.subject,
             a.cleared_event_id, a.cleared_at_ms,
             coalesce(a.cleared_evidence, '{}'::jsonb), a.notice
        from spawn_alerts a where a.cleared_event_id > $1) t
limit $2";

/// Whether an integrator runs, and the work that waits for one: `locked`,
/// some backend holds the integrator's advisory lock on this store
/// (`integrator_try_lock`: the two-key form, `$1` and the schema's
/// `hashtext`, in this database); `waiting`, every reported task of a gated
/// mission that is open or active, not halted, and whose source no owner
/// holds now (a deploy restarting the integrator holds it, and so does an
/// owner's push). pg_locks is no table: a reading with no waiting work
/// scans nothing but the tasks' index.
pub(crate) const INTEGRATOR: &str = r"
select jsonb_build_object(
  'now_ms', spawn_now_ms(),
  'locked', exists (select 1 from pg_locks l
                     where l.locktype = 'advisory' and l.granted
                       and l.database = (select d.oid from pg_database d
                                          where d.datname = current_database())
                       and l.classid = $1::int4::oid
                       and l.objid = hashtext(current_schema())::oid
                       and l.objsubid = 2),
  'waiting', coalesce((select jsonb_agg(jsonb_build_object('mission', m.id, 'task', k.id)
                                        order by k.id)
                         from mission_tasks k
                         join mission_missions m on m.id = k.mission_id
                        where k.state = 'reported' and m.gate is not null
                          and m.state in ('open', 'active') and m.halted is null
                          and not exists (select 1 from mission_source_holds h
                                           where h.source = m.sources ->> 0
                                             and h.expires_ms > spawn_now_ms())),
                      '[]'::jsonb))";

/// The missions the `controller_behind` alert reads (P22), on the
/// database's clock: `{now_ms, missions}`, each gated mission open or
/// active and not halted that has a reported task, with its gate, its
/// first source (the one it lands on: `sources ->> 0`, as the integrator's
/// `gated_missions` reads it, so the alert and the wait judge one source)
/// and the owner's latest landing on
/// that source (`landed`: the latest `source.moved` record's `to`, read
/// through the commit map (objective 173), or null).
pub(crate) const CONTROLLERS: &str = r"
select jsonb_build_object(
  'now_ms', spawn_now_ms(),
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
                                 'mission', m.id, 'gate', m.gate, 'source', m.sources ->> 0,
                                 'landed', (select spawn_commit_now(
                                                       e.kind #>> '{detail,record,to}')
                                              from spawn_events e
                                             where e.session_id = 'session_control'
                                               and e.event_name = 'control.recorded'
                                               and e.kind -> 'detail' -> 'record' ->> 'type'
                                                   = 'source.moved'
                                               and e.kind #>> '{detail,record,source}'
                                                   = m.sources ->> 0
                                             order by e.session_seq desc limit 1))
                                 order by m.id)
                          from mission_missions m
                         where m.gate is not null and m.state in ('open', 'active')
                           and m.halted is null
                           and exists (select 1 from mission_tasks k
                                        where k.mission_id = m.id and k.state = 'reported')),
                       '[]'::jsonb))";

impl PostgresStore {
    /// Read the Bridge queue alongside both loop frontiers. An empty queue
    /// followed by an empty claim needs no lease scan. A later submission
    /// advances the dispatch watermark, even across a held frontier.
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

    /// Open automated continue nudges, in command order within each session.
    pub fn dispatch_continues(
        &self,
        sessions: &[&str],
    ) -> Result<std::collections::BTreeMap<String, Vec<i64>>, StoreError> {
        let mut grouped = std::collections::BTreeMap::<String, Vec<i64>>::new();
        for row in self.query(
            "select session_id, id from spawn_commands
              where session_id = any($1) and state not in ('finished','failed','cancelled')
                and principal <> 'human' and action ->> 'type' = 'input'
                and lower(btrim(coalesce(action ->> 'text', ''))) = 'continue'
              order by id",
            &[&sessions],
        )? {
            grouped.entry(row.get(0)).or_default().push(row.get(1));
        }
        Ok(grouped)
    }

    /// Read the dispatch digest feeds, both alert sets and stall clocks
    /// together, after any delivery/reconciliation writes.
    pub fn dispatch_alert_inputs(
        &self,
        notices: &[&str],
        operational: &[&str],
    ) -> Result<[Value; 4], StoreError> {
        use crate::missions::{DISPATCH_RECORDS, STALL_FACTS};
        let open = OPEN_ROWS_OF.replace("$1", "$2");
        let sql = format!("select ({DISPATCH_RECORDS}), ({ROWS_OF}), ({open}), ({STALL_FACTS})");
        let row = self.query_one(&sql, &[&notices, &operational])?;
        Ok(std::array::from_fn(|index| row.get(index)))
    }

    /// The startup mirror, stall episodes and alert ledger share its snapshot.
    pub fn alert_startup(&self) -> Result<(Value, Value, Value), StoreError> {
        let sql = format!("select m.*, ({TASK_STALL_SINCE}), ({ROWS}) from ({MIRROR}) m");
        let row = self.query_one_watermark(&sql, &[])?;
        Ok((row.get("payload"), row.get(2), row.get(3)))
    }

    /// Both inputs read after folding control records, before advancing the cursor.
    pub fn alert_changes(&self, since_ms: i64) -> Result<(Value, Value), StoreError> {
        let sql = format!("select ({OBSERVATIONS}), ({FAILED_COMMANDS})");
        let row = self.query_one(&sql, &[&since_ms])?;
        Ok((row.get(0), row.get(1)))
    }

    /// The periodic mission, gate and task readings. The caller retries
    /// individually on failure so one unavailable feed cannot hide another.
    pub fn alert_periodic(&self, since_ms: i64, activity: bool) -> Result<[Value; 5], StoreError> {
        use crate::activity::TASK_ACTIVITY;
        let sql = format!(
            "select ({MISSION_SOURCES}), ({GATE_JOBS}), ({SOURCE_REDS}),
            ({HOST_FAULT_STREAKS}), case when $2 then ({TASK_ACTIVITY}) else '{{}}'::jsonb end"
        );
        let row = self.query_one(&sql, &[&since_ms, &activity])?;
        Ok(std::array::from_fn(|index| row.get(index)))
    }

    /// Record an `alert.fired`, `alert.cleared` or `alert.updated` record
    /// (owner only). Returns the event's id; a second `fired` for a key, a
    /// `cleared` without its `fired`, a second `cleared`, and an `updated`
    /// of anything but an open alert of its kind and subject are refused.
    pub fn alert_record(&self, record: &Value) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select spawn_alert_record($1)",
                &[&crate::control_mask::masked(record)],
            )?
            .get(0))
    }

    /// The owner's judgement of the alert `key` (`spawn alert judge`,
    /// objective 092): an `alert.judged` record `{key, verdict}` through
    /// `spawn_alert_record` (owner only). `verdict` is `right` (a real need,
    /// objective 148), `false`, `stale` or `duplicate`; another verdict, a
    /// key no alert has, a notice and an alert judged already are refused
    /// and write nothing. `right` changes nothing else (an open alert stays
    /// open); every other verdict clears an open alert. Returns the event's
    /// id.
    pub fn alert_judge(&self, key: &str, verdict: &str) -> Result<i64, StoreError> {
        self.alert_record(&serde_json::json!({
            "type": "alert.judged", "key": key, "verdict": verdict,
        }))
    }

    /// The newest committed frontier event (`CommittedWatermark`) and the
    /// database's clock, in one statement (`CLOCK`).
    pub fn alert_clock_watermark(&self) -> Result<(crate::CommittedWatermark, i64), StoreError> {
        let row = self.query_one_watermark(CLOCK, &[])?;
        let xid: String = row.get("xid");
        let commit_xid = crate::wake::parse_commit_xid(&xid)?;
        Ok((
            crate::CommittedWatermark::new(commit_xid, row.get("id")),
            row.get("now_ms"),
        ))
    }

    /// The newest committed frontier event id and the database's clock, in
    /// one statement (`CLOCK`).
    pub fn alert_clock(&self) -> Result<(i64, i64), StoreError> {
        self.alert_clock_watermark()
            .map(|(watermark, now)| (watermark.as_i64(), now))
    }

    /// The database's clock in epoch ms (`NOW`).
    pub fn now_ms(&self) -> Result<i64, StoreError> {
        Ok(self.query_one(NOW, &[])?.get(0))
    }

    /// The open and active missions' sources (`MISSION_SOURCES`).
    pub fn alert_mission_sources(&self) -> Result<Value, StoreError> {
        self.query_json(MISSION_SOURCES, &[])
    }

    /// The open and active missions' gate directories and first sources
    /// (`MISSION_GATES`).
    pub fn alert_mission_gates(&self) -> Result<Value, StoreError> {
        self.query_json(MISSION_GATES, &[])
    }

    /// The missions and tasks the loop compares records against (`MIRROR`).
    pub fn alert_mirror(&self) -> Result<Value, StoreError> {
        Ok(self.query_one_watermark(MIRROR, &[])?.get(0))
    }

    /// Every alert row and the newest transition's event id (`ROWS`).
    pub fn alert_rows(&self) -> Result<Value, StoreError> {
        self.query_json(ROWS, &[])
    }

    /// The alert rows of `kinds` only, as [`Self::alert_rows`] gives each
    /// (`ROWS_OF`).
    pub fn alert_rows_of(&self, kinds: &[&str]) -> Result<Vec<Value>, StoreError> {
        match self.query_json(ROWS_OF, &[&kinds])? {
            Value::Array(rows) => Ok(rows),
            other => Err(StoreError::Corrupt(format!(
                "alert rows of {kinds:?} are not a list: {other}"
            ))),
        }
    }

    /// The open alert rows of `kinds` only, as [`Self::alert_rows`] gives each
    /// (`OPEN_ROWS_OF`).
    pub fn open_alert_rows_of(&self, kinds: &[&str]) -> Result<Vec<Value>, StoreError> {
        match self.query_json(OPEN_ROWS_OF, &[&kinds])? {
            Value::Array(rows) => Ok(rows),
            other => Err(StoreError::Corrupt(format!(
                "open alert rows of {kinds:?} are not a list: {other}"
            ))),
        }
    }

    /// The control records after `after` (`CONTROL`).
    pub fn alert_control(&self, after: i64, limit: i64) -> Result<Value, StoreError> {
        self.alert_control_excluding(after, limit, None)
    }

    /// The control records after `after` (`CONTROL`), optionally excluding
    /// transactions already visible in `exclude_snapshot` (`pg_current_snapshot()::text`).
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

    /// The alert-family records since `since_ms` (`HISTORY`).
    pub fn alert_history(&self, since_ms: i64, limit: i64) -> Result<Value, StoreError> {
        self.alert_history_in_snapshot(since_ms, limit, None)
    }

    /// The alert-family records since `since_ms` (`HISTORY`), optionally
    /// restricted to transactions visible in `snapshot` (`pg_current_snapshot()::text`).
    pub fn alert_history_in_snapshot(
        &self,
        since_ms: i64,
        limit: i64,
        snapshot: Option<&str>,
    ) -> Result<Value, StoreError> {
        self.query_json(HISTORY, &[&since_ms, &limit, &snapshot])
    }

    /// One page of alert-family history strictly after `(cursor_commit, cursor_event)`
    /// in `(commit_xid, id)` order ([`HISTORY_PAGE`]), under the same window,
    /// limit and snapshot as [`Self::alert_history_in_snapshot`]. `cursor_commit`
    /// is the previous page's last `commit_xid` as decimal text (`"0"` with
    /// `cursor_event` `0` is the unpaged first slice). `xid8` is compared as
    /// `numeric`, matching [`crate::CommittedWatermark`]'s `u64` order.
    pub fn alert_history_page(
        &self,
        since_ms: i64,
        limit: i64,
        snapshot: Option<&str>,
        cursor_commit: &str,
        cursor_event: i64,
    ) -> Result<Value, StoreError> {
        self.query_json(
            HISTORY_PAGE,
            &[&since_ms, &limit, &snapshot, &cursor_commit, &cursor_event],
        )
    }

    /// The current `revise`/`reported` episode entry time per task
    /// (`TASK_STALL_SINCE`), so a restarted alerts loop times stalls that
    /// were already in progress instead of waiting for a new record.
    pub fn alert_task_stall_since(&self) -> Result<Value, StoreError> {
        self.query_json(TASK_STALL_SINCE, &[])
    }

    /// The live red-source ledger (`SOURCE_REDS`): one row per red
    /// `(source, scenario)` episode, feeding the `source_main_red` alert
    /// (one alert per episode); the source-level probe ledger is joined.
    pub fn alert_source_reds(&self) -> Result<Value, StoreError> {
        self.query_json(SOURCE_REDS, &[])
    }

    /// The current trailing consecutive `host_fault` gate run per mission
    /// (`HOST_FAULT_STREAKS`), feeding the `host_fault_streak` alert; the
    /// threshold is applied by the caller.
    pub fn alert_host_fault_streaks(&self) -> Result<Value, StoreError> {
        self.query_json(HOST_FAULT_STREAKS, &[])
    }

    /// The `deploy.finished` records after the event `after` and up to
    /// `upto`, recorded since `since_ms` (`DEPLOYS`).
    pub fn alert_deploys(
        &self,
        after: i64,
        upto: i64,
        since_ms: i64,
        limit: i64,
    ) -> Result<Value, StoreError> {
        self.alert_deploys_in_snapshot(after, upto, since_ms, limit, None)
    }

    /// The `deploy.finished` records after the event `after` and up to
    /// `upto` (or visible in `snapshot` when provided), recorded since
    /// `since_ms` (`DEPLOYS`).
    pub fn alert_deploys_in_snapshot(
        &self,
        after: i64,
        upto: i64,
        since_ms: i64,
        limit: i64,
        snapshot: Option<&str>,
    ) -> Result<Value, StoreError> {
        self.query_json(DEPLOYS, &[&after, &upto, &since_ms, &limit, &snapshot])
    }

    /// The transcript archive's events after the event id `after`, oldest
    /// first (`ARCHIVES`).
    pub fn alert_archives(&self, after: i64) -> Result<Value, StoreError> {
        Ok(self.query_one_watermark(ARCHIVES, &[&after])?.get(0))
    }

    /// Every session's latest judgement (`OBSERVATIONS`).
    pub fn alert_observations(&self) -> Result<Value, StoreError> {
        self.query_json(OBSERVATIONS, &[])
    }

    /// Which of `sessions` ended their stuck stretch after the judgement
    /// `after` names for each (`STUCK_ENDED`), a score under `likely`.
    pub fn alert_stuck_ended(
        &self,
        sessions: &[String],
        after: &[i64],
        likely: f64,
    ) -> Result<Value, StoreError> {
        self.query_json(STUCK_ENDED, &[&sessions, &after, &likely])
    }

    /// The messages the `message_not_taken` alert's start reads
    /// (`MESSAGES_ALL`): `bound_ms` is SPAWN_MESSAGE_TAKEN_SECS, `open` the
    /// commands of the open alerts.
    pub fn alert_messages_all(&self, bound_ms: i64, open: &[i64]) -> Result<Value, StoreError> {
        self.query_json(MESSAGES_ALL, &[&bound_ms, &open])
    }

    /// The messages of the commands after `after`, of the pending `due`
    /// ones, and of the `open` alerts' whose session took a message, ended an
    /// execution or recorded a transcript event at or after `since_ms`
    /// (`MESSAGES_SINCE`).
    pub fn alert_messages_since(
        &self,
        bound_ms: i64,
        after: i64,
        due: &[i64],
        open: &[i64],
        since_ms: i64,
    ) -> Result<Value, StoreError> {
        self.query_json(MESSAGES_SINCE, &[&bound_ms, &after, &due, &open, &since_ms])
    }

    /// Commands that finished failed after `since_ms` (`FAILED_COMMANDS`).
    pub fn alert_failed_commands(&self, since_ms: i64) -> Result<Value, StoreError> {
        self.query_json(FAILED_COMMANDS, &[&since_ms])
    }

    /// Whether an integrator holds its lock, and the reported work that
    /// waits for one (`INTEGRATOR`).
    pub fn alert_integrator(&self) -> Result<Value, StoreError> {
        self.query_json(INTEGRATOR, &[&crate::missions::INTEGRATOR_LOCK_KEY])
    }

    /// The missions whose controller the `controller_behind` alert
    /// compares with the owner's latest landing (`CONTROLLERS`).
    pub fn alert_controllers(&self) -> Result<Value, StoreError> {
        self.query_json(CONTROLLERS, &[])
    }

    /// The alerts the window shows (`ALERTS`).
    pub fn alerts(&self, since_ms: i64) -> Result<Value, StoreError> {
        self.query_json(ALERTS, &[&since_ms])
    }

    /// The remote gate jobs enqueued since `since_ms` (`GATE_JOBS`): what a
    /// running gate looks like to the `task_gate_wait_stalled` watch.
    pub fn alert_gate_jobs(&self, since_ms: i64) -> Result<Value, StoreError> {
        self.query_json(GATE_JOBS, &[&since_ms])
    }

    /// The needs fired since `since_ms`: `{fired, judged, right}`
    /// (`NEEDS_JUDGED`, objective 148).
    pub fn needs_judged(&self, since_ms: i64) -> Result<Value, StoreError> {
        self.query_json(NEEDS_JUDGED, &[&since_ms])
    }

    /// The transitions recorded after event `since` (`TRANSITIONS`).
    pub fn alert_transitions(&self, since: i64, limit: i64) -> Result<Value, StoreError> {
        self.query_json(TRANSITIONS, &[&since, &limit])
    }
}
