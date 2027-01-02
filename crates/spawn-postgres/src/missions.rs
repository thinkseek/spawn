//! Missions, tasks and residents (docs/fleet-architecture.md §3.2), and

use std::collections::BTreeMap;

use serde_json::{Value, json};
use spawn_core::control::{
    CompatControlRecord, ControlRecord, EpisodeOutcome, ReplayState, TaskEpisode,
};
use spawn_core::port::StoreError;

use crate::{PostgresStore, backend};

/// Attribution and cryptographic signature metadata for `spawn_task_review`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewAttribution<'a> {
    /// Reviewer identity (`by`).
    pub by: &'a str,
    /// Expected sealed `handoff_digest` (`sha256:<hex>`) on latest `task.reported`.
    pub handoff_digest: Option<&'a str>,
    /// Unpadded base64url Ed25519 signature over canonical `AttestationStatement`.
    pub attestation_signature: Option<&'a str>,
}

/// The typed session_control stream, (session_seq, recorded_at_ms,
pub type ControlRecordStream = (Vec<(i64, i64, ControlRecord)>, Value);

pub(crate) fn masked(text: &str) -> String {
    spawn_core::redact::redact(text)
}

pub(crate) fn masked_strings(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(masked(text)),
        Value::Array(items) => Value::Array(items.iter().map(masked_strings).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), masked_strings(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

pub(crate) use crate::control_mask::{RESTART_REASON_BYTES, masked_reason};

const REASON_CHARS: usize = 500;
const PUSH_REASON_CHARS: usize = 2000;

macro_rules! delivery_tasks_body {
    () => {
        r"
select coalesce(jsonb_agg(row_to_json(t) order by t.id), '[]'::jsonb)
from (
  select k.id, k.mission_id, k.kind, k.agent_id, k.session_id, k.brief, k.state,
         k.revisions, k.review_note, k.delivered_at_ms, k.model, k.reissue_of,
         k.reassign_of, k.pinned,
         k.preset_id, coalesce(k.engine, gp.engine_label) as preset_engine,
         coalesce(k.model_label, gp.model_label) as preset_model_label,
         (select o.session_id from mission_tasks o where o.id = k.reassign_of)
           as reassign_from_session,
         (select n.id from mission_tasks n where n.reassign_of = k.id order by n.id limit 1)
           as reassigned_as,
         (select n.session_id from mission_tasks n where n.reassign_of = k.id order by n.id limit 1)
           as reassigned_to_session,
         case when k.state = 'delivered' then
           (select jsonb_build_object(
                     'n', (e.kind -> 'detail' -> 'record' ->> 'n')::bigint,
                     'execution_id', e.kind -> 'detail' -> 'record' ->> 'execution_id',
                     'by', e.kind -> 'detail' -> 'record' ->> 'by',
                     'reason', e.kind -> 'detail' -> 'record' ->> 'reason')
              from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted'
               and e.kind -> 'detail' -> 'record' ->> 'task' = k.id::text
             order by e.session_seq desc limit 1)
         end as restart,
         case when k.delivered_at_ms is not null then spawn_task_remote_job(k.id) end
             as remote_job,
         case when k.reassign_of is not null then spawn_task_remote_job(k.reassign_of) end
             as reassign_from_job,
         case when k.reissue_of is not null then
           (select e.kind -> 'detail' -> 'record' -> 'attempts' from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'
               and e.kind -> 'detail' -> 'record' ->> 'id' = k.reissue_of::text
             order by e.session_seq desc limit 1)
         end as reissued_attempts,
         (select jsonb_build_object(
                   'revision', c.revision, 'digest', c.digest, 'contract', c.contract,
                   'prior_bundle',
                   (select p.contract -> 'context' ->> 'bundle'
                      from coord_contracts p join mission_tasks pk on pk.id = p.task
                     where pk.session_id = k.session_id
                       and (p.task < c.task or (p.task = c.task and p.revision < c.revision))
                     order by p.task desc, p.revision desc limit 1))
            from coord_contracts c where c.task = k.id
           order by c.revision desc limit 1) as contract,
         m.text as mission_text,
         m.gate is not null as gated,
         m.state as mission_state,
         m.halted is not null as mission_halted,
         coalesce(k.placement, m.objectives ->> 'placement', 'local') as placement,
         r.charter, r.name as resident
    from mission_tasks k
    join mission_missions m on m.id = k.mission_id
    left join mission_residents r on r.agent_id = k.agent_id
    left join grading_presets gp on gp.preset_id = k.preset_id
   where k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
      or (k.state = 'accepted' and m.gate is not null)
      or (k.state in ('accepted', 'cancelled', 'landed') and k.kind = 'ephemeral'
          and (k.updated_at_ms > spawn_now_ms() - 86400000
               or exists (select 1 from agent_status s
                           where s.session_id = k.session_id and s.live)))
) t"
    };
}

pub(crate) const DELIVERY_TASKS: &str = delivery_tasks_body!();

macro_rules! latest_source_moved_body {
    () => {
        r"
select coalesce((select jsonb_build_object('id', e.id, 'at_ms', e.recorded_at_ms)
                   from spawn_events e
                  where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                    and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'
                  order by e.session_seq desc limit 1), 'null'::jsonb)"
    };
}

pub(crate) const SOURCE_OWNER_LANDED: &str = r"
select spawn_commit_now(e.kind #>> '{detail,record,to}')
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'
   and e.kind #>> '{detail,record,source}' = $1
 order by e.session_seq desc limit 1";

macro_rules! owner_requests_pending {
    () => {
        r"owner as (
  select e.id, e.session_seq, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as r
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type'
         in ('source.push_requested', 'source.push_refused', 'source.moved')
), pending as (
  select q.id, q.session_seq, q.recorded_at_ms, q.r
    from owner q
   where q.r ->> 'type' = 'source.push_requested'
     and not exists (select 1 from owner o
                      where o.r ->> 'type' in ('source.push_refused', 'source.moved')
                        and o.r ->> 'request' = q.id::text)
)"
    };
}

pub(crate) const MAIN_LANDING: &str = concat!(
    r#"
with on_source as (
  select e.session_seq as seq, e.id as event, e.recorded_at_ms as at_ms,
         e.kind #>> '{detail,record,type}' as type,
         spawn_commit_now(e.kind #>> '{detail,record,to}') as moved_to,
         e.kind #>> '{detail,record,type}' = 'task.landed'
           or e.kind #>> '{detail,record,verdict}' = 'accepted' as accepted,
         case when e.kind #>> '{detail,record,type}' = 'task.landed'
              then e.kind #> '{detail,record,id}' end as task,
         e.kind #> '{detail,record,request}' as request
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' in ('task.landed', 'source.moved',
                                                       'deploy.finished')
     and e.kind -> 'detail' -> 'record' ->> 'type' <> 'deploy.finished'
     and case when e.kind #>> '{detail,record,type}' = 'source.moved'
              then e.kind #>> '{detail,record,source}' = $1
              else jsonb_typeof(e.kind #> '{detail,record,id}') = 'number'
                   and exists (select 1
                                 from mission_tasks t
                                 join mission_missions m on m.id = t.mission_id
                                where t.id = (e.kind #>> '{detail,record,id}')::numeric::bigint
                                  and m.sources ->> 0 = $1)
         end
), anchor as (
  select max(seq) as seq from on_source where moved_to = spawn_commit_now($3::text)
), "#,
    owner_requests_pending!(),
    r#"
select jsonb_build_object(
  'now_ms', spawn_now_ms(),
  'landing', (select jsonb_build_object('record', o.type, 'event', o.event, 'at_ms', o.at_ms,
                                        'task', o.task, 'request', o.request)
                from on_source o
               where o.moved_to = $2 and o.accepted
               order by o.seq desc limit 1),
  'first_undeployed_ms', (select min(o.at_ms)
                            from on_source o, anchor a
                           where o.seq > a.seq and o.accepted),
  'last_deploy', (select jsonb_build_object('ok', e.kind #> '{detail,record,ok}',
                                            'head', e.kind #>> '{detail,record,head}',
                                            'by', e.kind #>> '{detail,record,by}',
                                            'event', e.id, 'at_ms', e.recorded_at_ms)
                    from spawn_events e
                   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                     and e.kind -> 'detail' -> 'record' ->> 'type' in ('task.landed',
                                                                       'source.moved',
                                                                       'deploy.finished')
                     and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished'
                   order by e.session_seq desc limit 1),
  'hold', (select jsonb_build_object('hold', h.hold, 'by', h.by, 'reason', h.reason,
                                     'main', h.main, 'expires_ms', h.expires_ms)
             from mission_source_holds h
            where h.source = $1),
  'owner_requests', (select coalesce(jsonb_agg(jsonb_build_object('request', q.id,
                                                                  'commit',
                                                                  coalesce(spawn_commit_now(q.r ->> 'commit'),
                                                                           q.r ->> 'commit'),
                                                                  'at_ms', q.recorded_at_ms)
                                               order by q.session_seq), '[]'::jsonb)
                       from pending q
                      where q.r ->> 'source' = $1),
  'judging', (select count(*)
                from mission_tasks t
                join mission_missions m on m.id = t.mission_id
               where t.state in ('reported', 'accepted', 'landing')
                 and m.gate is not null
                 and (t.state <> 'reported' or m.accept = 'gate')
                 and m.sources ->> 0 = $1))"#
);

macro_rules! mission_pauses_body {
    () => {
        r"
with paused as materialized (
  select m.id, m.pause_event, m.unpause_event, m.unpause_at_ms, m.objectives ->> 'resident' as resident
    from mission_missions m
   where m.state in ('open', 'active')
     and (m.pause_event is not null or m.unpause_event is not null)
),
workers as (
  select p.id, r.agent_id, r.session_id
    from paused p join mission_residents r on r.name = p.resident and r.state = 'approved'
  union
  select p.id, k.agent_id, k.session_id
    from paused p join mission_tasks k on k.mission_id = p.id and k.state = 'delivered'
)
select coalesce(jsonb_agg(jsonb_build_object(
         'id', p.id, 'pause_event', p.pause_event, 'unpause_event', p.unpause_event,
         'unpause_at_ms', p.unpause_at_ms,
         'sessions', coalesce((
           select jsonb_agg(jsonb_build_object(
                    'agent_id', w.agent_id, 'session_id', w.session_id,
                    'started_at_ms', last.started_at_ms,
                    'final', exists (
                      select 1 from spawn_events r
                       where r.session_id = 'session_control' and r.event_name = 'control.recorded'
                         and r.kind -> 'detail' -> 'record' ->> 'type' = 'execution.interrupted'
                         and r.kind -> 'detail' -> 'record' ->> 'session_id' = w.session_id
                         and r.kind -> 'detail' -> 'record' ->> 'execution_id' = last.execution_id
                         and r.kind -> 'detail' -> 'record' ->> 'path' = 'final'),
                    'resumed', p.unpause_event is not null and exists (
                      select 1 from spawn_commands c
                       where c.principal = 'spawn-dispatch' and c.session_id = w.session_id
                         and c.idempotency_key = format('unpause-%s-%s-%s', p.id, p.unpause_event,
                                                        w.session_id)
                         and c.succeeded is true))
                  order by w.session_id)
             from workers w
             left join lateral (
               select x.execution_id, x.started_at_ms from agent_executions x
                where x.session_id = w.session_id
                order by x.started_at_ms desc, x.execution_id desc limit 1) last on true
            where w.id = p.id), '[]'::jsonb))
       order by p.id), '[]'::jsonb)
  from paused p"
    };
}

macro_rules! cancelled_deliveries_body {
    () => {
        r"
with latest as materialized (
  select k.id, k.mission_id, k.agent_id, k.session_id, r.name
    from mission_tasks k
    join mission_residents r on r.agent_id = k.agent_id and r.state <> 'retired'
   where k.state = 'cancelled' and k.kind = 'resident' and k.delivered_at_ms is not null
     and not exists (select 1 from mission_tasks later
                      where later.session_id = k.session_id and later.id <> k.id
                        and later.delivered_at_ms is not null
                        and (later.delivered_at_ms, later.id) > (k.delivered_at_ms, k.id))
)
select coalesce(jsonb_agg(row_to_json(t) order by t.id), '[]'::jsonb)
from (
  select k.id, k.mission_id, k.agent_id, k.session_id, k.name as resident,
         coalesce(spawn_commit_now(start.commit), start.commit) as start,
         coalesce(spawn_commit_now(aside.commit), aside.commit) as set_aside,
         exists (select 1 from spawn_commands c
                  where c.session_id = k.session_id and c.principal = 'spawn-dispatch'
                    and c.idempotency_key like 'cancel-notice-' || k.id || '-%') as told,
         last.type as closed_by, last.reason, last.yield_reason,
         coalesce(last.yielded, false) as yielded,
         (select n.id from mission_tasks n where n.reassign_of = k.id order by n.id limit 1)
           as reassigned_as,
         (select n.session_id from mission_tasks n where n.reassign_of = k.id order by n.id limit 1)
           as reassigned_to_session
    from latest k
    left join lateral (
      select e.id, (e.kind -> 'detail' -> 'record' ->> 'command_id')::bigint as command_id
        from spawn_events e
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
         and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
       order by e.session_seq limit 1) first on true
    left join lateral (
      select e.id from spawn_events e
       where e.session_id = k.session_id and e.event_name = 'command.accepted'
         and (e.kind -> 'detail' ->> 'command_id')::bigint = first.command_id
       order by e.id limit 1) accepted on true
    left join lateral (
      select e.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
        from spawn_events e
       where e.session_id = k.session_id and e.event_name = 'artifact.committed'
         and coalesce(e.kind -> 'detail' ->> 'reason', '') <> 'set_aside'
         and (e.id < coalesce(accepted.id, first.id)
              or (e.kind -> 'detail' ->> 'reason' = 'base_merged' and e.id < first.id))
       order by e.id desc limit 1) start on true
    left join lateral (
      select e.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
        from spawn_events e
       where e.session_id = k.session_id and e.event_name = 'artifact.committed'
         and e.source_event_id = 'set-aside:' || k.id
       order by e.id desc limit 1) aside on true
    left join lateral (
      select e.kind -> 'detail' -> 'record' ->> 'type' as type,
             e.kind -> 'detail' -> 'record' ->> 'reason' as reason,
             e.kind -> 'detail' -> 'record' ->> 'yield_reason' as yield_reason,
             coalesce(e.kind -> 'detail' -> 'record' ->> 'yielded', '') = 'true' as yielded
        from spawn_events e
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
         and e.kind -> 'detail' -> 'record' ->> 'type' like 'task.%'
       order by e.session_seq desc limit 1) last on true
   where first.id is not null
     and not spawn_task_is_remote_delivery(k.id)
) t"
    };
}

pub(crate) const STALL_FACTS: &str = r"
with now as (select spawn_now_ms() as ms),
open as (
  select k.id, k.mission_id, k.kind, k.session_id, k.state, k.revisions,
         m.gate is not null as gated, coalesce(m.accept, 'review') as accept,
         m.halted is not null as halted, m.sources ->> 0 as source,
         exists (select 1 from mission_source_holds h where h.source = m.sources ->> 0) as held
    from mission_tasks k
    join mission_missions m on m.id = k.mission_id
   where k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
      or (k.state = 'accepted' and m.gate is not null)
      or (k.state in ('accepted', 'cancelled', 'landed') and k.kind = 'ephemeral'
          and exists (select 1 from agent_status s where s.session_id = k.session_id and s.live))
)
select jsonb_build_object(
  'now_ms', (select ms from now),
  'tasks', coalesce((select jsonb_agg(jsonb_build_object(
      'id', o.id, 'mission_id', o.mission_id, 'kind', o.kind, 'session_id', o.session_id,
      'state', o.state, 'revisions', o.revisions, 'gated', o.gated, 'accept', o.accept,
      'halted', o.halted, 'record', rec.record, 'stale', st.stale,
      'held', o.state = 'landing' and o.held, 'hold_end', he.record) order by o.id)
    from open o
    left join lateral (
      select jsonb_build_object('id', e.id, 'type', x.r ->> 'type', 'at_ms', e.recorded_at_ms,
                                'age_ms', (select ms from now) - e.recorded_at_ms,
                                'remote_job', rj.job,
                                'remote_state', (select j.state from spawn_remote_jobs j
                                                  where j.job_id = rj.job)) as record
        from spawn_events e
       cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
       -- Resolve the task's current agent job even when the chosen terminal record
       -- (task.cancelled / task.aborted / task.landed) does not itself name it, so the
       -- stall detector can tell a remote lease being fenced from a local retire command.
       cross join lateral (select spawn_task_remote_job(o.id) as job) rj
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.kind -> 'detail' -> 'record' ->> 'id' = o.id::text
         and case o.state
               when 'assigned' then x.r ->> 'type' = 'task.assigned'
               when 'revise' then (x.r ->> 'type' = 'task.reviewed' and x.r ->> 'accepted' = 'false')
                               or (x.r ->> 'type' = 'task.gated'
                                   and x.r ->> 'verdict' in ('rejected', 'conflict', 'incompatible'))
               when 'delivered' then x.r ->> 'type' = 'task.delivered'
               when 'reported' then x.r ->> 'type' = 'task.reported'
               when 'accepted' then x.r ->> 'type' = 'task.reviewed' and x.r ->> 'accepted' = 'true'
               when 'landing' then x.r ->> 'type' = 'task.gated' and x.r ->> 'verdict' = 'accepted'
               when 'landed' then x.r ->> 'type' = 'task.landed'
               when 'cancelled' then x.r ->> 'type' in ('task.cancelled', 'task.aborted')
               else false
             end
       order by e.session_seq desc limit 1) rec on true
    left join lateral (
      select jsonb_build_object('id', e.id, 'reason', e.kind -> 'detail' -> 'record' ->> 'reason',
                                'at_ms', e.recorded_at_ms,
                                'age_ms', (select ms from now) - e.recorded_at_ms) as stale
        from spawn_events e
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.kind -> 'detail' -> 'record' ->> 'id' = o.id::text
         and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
         and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'stale'
       order by e.session_seq desc limit 1) st on true
    left join lateral (
      select jsonb_build_object('id', e.id, 'type', e.kind -> 'detail' -> 'record' ->> 'type',
                                'at_ms', e.recorded_at_ms,
                                'age_ms', (select ms from now) - e.recorded_at_ms) as record
        from spawn_events e
       where o.state = 'landing'
         and e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.kind -> 'detail' -> 'record' ->> 'type' in ('source.released', 'source.hold_expired')
         and e.kind -> 'detail' -> 'record' ->> 'source' = o.source
       order by e.session_seq desc limit 1) he on true), '[]'::jsonb),
  'verdicts', coalesce((select jsonb_agg(jsonb_build_object(
      'mission_id', v.mission_id, 'id', e.id, 'verdict', v.verdict,
      'task', v.task_id::text, 'at_ms', v.recorded_at_ms,
      'age_ms', (select ms from now) - v.recorded_at_ms) order by v.mission_id)
    from (
      select distinct on (k.mission_id) k.mission_id, f.session_seq,
             f.verdict, f.task_id, f.recorded_at_ms
        from mission_tasks k
        join mission_task_stage_facts f
          on f.task_id = k.id and f.event_type = 'task.gated'
       where k.mission_id in (select mission_id from open
                               where gated and state in ('reported', 'accepted'))
         and f.verdict <> 'stale'
       order by k.mission_id, f.session_seq desc) v
    join spawn_events e
      on e.session_id = 'session_control' and e.session_seq = v.session_seq), '[]'::jsonb),
  'sessions', coalesce((select jsonb_agg(jsonb_build_object(
      'session_id', s.session_id, 'seq', f.session_seq, 'event_name', f.event_name,
      'at_ms', f.recorded_at_ms, 'age_ms', (select ms from now) - f.recorded_at_ms)
      order by s.session_id)
    from (select distinct session_id from open where state = 'delivered') s
    left join lateral (
      select e.session_seq, e.event_name, e.recorded_at_ms from spawn_events e
       where e.session_id = s.session_id and e.source <> 'observer'
         and e.event_name not in ('artifact.committed', 'artifact.branch_recreated',
                                'merge.conflicted', 'message.acted',
                                'archive.failed', 'archive.resumed')
         and coalesce(e.kind -> 'detail' ->> 'step', '') <> 'waiting'
       order by e.session_seq desc limit 1) f on true), '[]'::jsonb),
  'halted', coalesce((select jsonb_agg(jsonb_build_object(
      'mission_id', m.id, 'reason', m.halted, 'record', h.record, 'tasks', t.ids) order by m.id)
    from mission_missions m
    join lateral (
      select jsonb_agg(o.id order by o.id) as ids from open o
       where o.mission_id = m.id and o.state not in ('cancelled', 'landed')
         and not (o.state = 'accepted' and not o.gated)) t on t.ids is not null
    left join lateral (
      select jsonb_build_object('id', e.id, 'type', 'mission.halted', 'at_ms', e.recorded_at_ms,
                                'age_ms', (select ms from now) - e.recorded_at_ms) as record
        from spawn_events e
       where e.session_id = 'session_control' and e.event_name = 'control.recorded'
         and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text
         and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.halted'
       order by e.session_seq desc limit 1) h on true
   where m.halted is not null), '[]'::jsonb)
)";

macro_rules! supervisor_told_cte {
    () => {
        r"
with told as materialized (
  select distinct tag
    from spawn_commands d
   cross join lateral jsonb_array_elements_text(
           case when jsonb_typeof(d.action -> 'tags') = 'array'
                then d.action -> 'tags' else '[]'::jsonb end) tag
   where d.session_id = 'session_supervisor' and d.principal = 'spawn-dispatch' and d.succeeded
)
"
    };
}

pub(crate) use supervisor_told_cte;

macro_rules! mission_news_body {
    () => {
        r"select jsonb_build_object(
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
                 'id', m.id, 'text', left(m.text, 400), 'origin', m.origin) order by m.id)
               from mission_missions m where m.state = 'open'), '[]'::jsonb),
  'reports', coalesce((select jsonb_agg(jsonb_build_object(
                 'id', k.id, 'mission_id', k.mission_id, 'kind', k.kind,
                 'session_id', k.session_id, 'revisions', k.revisions,
                 'report', left(k.report, 600),
                 'handoff', (select jsonb_build_object('digest', l.r ->> 'handoff_digest',
                                                       'outcome', l.r -> 'handoff' -> 'outcome')
                               from (select e.kind -> 'detail' -> 'record' as r
                                       from spawn_events e
                                      where e.session_id = 'session_control'
                                        and e.event_name = 'control.recorded'
                                        and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
                                        and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
                                      order by e.session_seq desc limit 1) l
                              where l.r ? 'handoff_digest')) order by k.id)
               from mission_tasks k join mission_missions m on m.id = k.mission_id
              where k.state = 'reported'
                and not (m.gate is not null and m.accept = 'gate')), '[]'::jsonb),
  'approved', coalesce((select jsonb_agg(jsonb_build_object('name', r.name) order by r.name)
               from mission_residents r
              where r.state = 'approved'
                and not exists (select 1 from told
                                 where tag = r.session_id || ' approved-' || r.name)), '[]'::jsonb),
  'human', coalesce((select jsonb_agg(jsonb_build_object(
                 'command_id', c.id, 'session_id', c.session_id,
                 'action', c.action ->> 'type',
                 'text', left(coalesce(c.action ->> 'text', c.action ->> 'prompt', c.action ->> 'type'), 200),
                 'succeeded', c.succeeded, 'error', left(c.error, 300))
                 order by c.id)
               from spawn_commands c
              where c.principal = 'human'
                and (c.agent_id like 'agent\_worker\_%' or c.agent_id like 'agent\_resident\_%')
                and c.state = 'finished'
                and not exists (select 1 from told
                                 where tag = c.session_id || ' human-' || c.id)), '[]'::jsonb)
)"
    };
}

macro_rules! active_holds {
    () => {
        r"coalesce((select jsonb_agg(jsonb_build_object(
      'source', h.source, 'hold', h.hold, 'main', h.main, 'by', h.by, 'reason', h.reason,
      'held_at_ms', h.held_at_ms, 'expires_ms', h.expires_ms,
      'waiting', coalesce((select jsonb_agg(k.id order by k.id) from mission_tasks k
                            where k.state = 'landing' and k.held_by = h.hold), '[]'::jsonb))
      order by h.source)
    from mission_source_holds h), '[]'::jsonb)"
    };
}

macro_rules! mission_tasks_ctes {
    ($missions_cte:expr) => {
        mission_tasks_ctes!(
            $missions_cte,
            "'review_note', k.review_note, 'report', k.report,",
            " || s.binding"
        )
    };
    ($missions_cte:expr, $texts:literal) => {
        mission_tasks_ctes!($missions_cte, $texts, "")
    };
    ($missions_cte:expr, $texts:literal, $stage_binding:literal) => {
        concat!(
            "with board_missions as materialized (",
            $missions_cte,
            r#"), board_tasks as materialized (
  select k.* from mission_tasks k
   where k.mission_id in (select id from board_missions)
), task_stages as materialized (
  select s.task_id,
         coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
           'stage', substr(s.event_type, 6), 'verdict', s.verdict, 'at_ms', s.recorded_at_ms,
           'took_ms', s.recorded_at_ms - s.previous_ms))"#,
            $stage_binding,
            r#" order by s.session_seq), '[]'::jsonb) as stages
    from (select task_id, event_type, verdict, binding, recorded_at_ms, session_seq,
                 lag(recorded_at_ms) over (partition by task_id order by session_seq) as previous_ms
            from mission_task_stage_facts
           where task_id in (select id from board_tasks)) s
   group by s.task_id
), task_models as materialized (
  select task_id, models
    from spawn_task_models_bulk(coalesce((select array_agg(id) from board_tasks), '{}'::bigint[]))
), tasks_by_mission as materialized (
  select k.mission_id,
         coalesce(jsonb_agg(jsonb_build_object(
           'id', k.id, 'kind', k.kind, 'agent_id', k.agent_id,
           'session_id', k.session_id, 'brief', left(k.brief, 600),
           'state', k.state, 'revisions', k.revisions,
           "#,
            $texts,
            r#"
           'candidate', k.candidate, 'objective', k.objective, 'metric', k.metric,
           'model', k.model, 'stages', coalesce(ts.stages, '[]'::jsonb),
           'held_by', k.held_by,
           'parked', case when k.gate_parked_pushed is not null then
               jsonb_build_object('pushed', k.gate_parked_pushed,
                                  'scenarios', k.gate_load_sensitive_scenarios) end,
           'difficulty', case k.difficulty when 1 then 'l1' when 2 then 'l2' when 3 then 'l3' end,
           'routed_difficulty', case g.routed_rank when 1 then 'l1' when 2 then 'l2' when 3 then 'l3' end,
           'preset_id', k.preset_id,
           'first_preset_id', k.first_preset_id,
           'quality_rejections', k.quality_rejections,
           'tier_role', case g.tier_rank when 1 then 'mechanical-offload' when 2 then 'mainline' when 3 then 'top-decision' end,
           'engine_label', coalesce(nullif(gp.engine_label, ''), nullif(k.engine, '')),
           'model_label', coalesce(nullif(gp.model_label, ''), nullif(k.model_label, '')),
           'execution_profile', gp.execution_profile,
           'rework_step_up', case when k.quality_rejections > 0
                                    or k.first_preset_id is distinct from k.preset_id
                                    or g.routed_rank <> k.difficulty then
               jsonb_build_object(
                   'quality_rejections', k.quality_rejections,
                   'from_difficulty', case k.difficulty when 1 then 'l1' when 2 then 'l2' when 3 then 'l3' end,
                   'routed_difficulty', case g.routed_rank when 1 then 'l1' when 2 then 'l2' when 3 then 'l3' end,
                   'stepped_up', g.routed_rank <> k.difficulty,
                   'first_preset_id', k.first_preset_id,
                   'preset_id', k.preset_id) end,
           'created_by', k.created_by, 'created_at_ms', k.created_at_ms,
           'updated_at_ms', k.updated_at_ms) || coalesce(tm.models, '{}'::jsonb) order by k.id), '[]'::jsonb) as tasks
    from board_tasks k
    left join task_stages ts on ts.task_id = k.id
    left join task_models tm on tm.task_id = k.id
    left join grading_presets gp on gp.preset_id = k.preset_id
    cross join lateral (
      select r.routed_rank,
             coalesce(
               case when gp.state in ('active', 'demoted')
                    then coalesce(gp.locked_grade, gp.calibrated_grade) end,
               r.routed_rank) as tier_rank
        from (select case when k.difficulty = 1 and k.quality_rejections >= 3 then 3
                          when k.difficulty = 1 and k.quality_rejections >= 1 then 2
                          when k.difficulty = 2 and k.quality_rejections >= 2 then 3
                          else k.difficulty end as routed_rank) r
    ) g
   group by k.mission_id
)"#
        )
    };
}

macro_rules! mission_board_select {
    () => {
        r"select m.id, m.text, m.origin, m.sources, m.state, m.summary,
             m.gate, m.accept, m.budget, m.baseline, m.halted, m.objectives, m.node_labels,
             case when m.halted is not null then jsonb_build_object(
                 'event', m.halt_event, 'reason', m.halted, 'at_ms', m.halt_at_ms,
                 'gone', m.halt_gone) end as halt,
             case when m.pause_event is not null then jsonb_build_object(
                 'at_ms', m.pause_at_ms, 'event_id', m.pause_event,
                 'reason', m.pause_reason) end as paused,
             (select h.hold from mission_source_holds h where h.source = m.sources ->> 0) as hold,
             coalesce((select jsonb_agg(jsonb_build_object(
                 'objective', o.objective, 'by', o.by, 'reason', o.reason,
                 'caller', o.caller, 'at_ms', o.at_ms) order by o.at_ms, o.event)
               from mission_retired_objectives o where o.mission_id = m.id), '[]'::jsonb)
               as retired,
             m.created_at_ms, m.updated_at_ms,
             coalesce(tm.tasks, '[]'::jsonb) as tasks
        from board_missions m
        left join tasks_by_mission tm on tm.mission_id = m.id"
    };
}

macro_rules! mission_board_sql {
    ($($ctes:expr),+ $(,)?) => {
        concat!(
            mission_tasks_ctes!($($ctes),+),
            r"
select jsonb_build_object(
  'holds', ",
            active_holds!(),
            r",
  'missions', coalesce((select jsonb_agg(row_to_json(x) order by x.id desc) from (
      ",
            mission_board_select!(),
            r"
       order by m.id desc) x), '[]'::jsonb),
  'residents', coalesce((select jsonb_agg(row_to_json(r) order by r.name) from (
      select name, agent_id, session_id, charter, state, proposed_by, approved_by,
             created_at_ms, updated_at_ms from mission_residents) r), '[]'::jsonb)
)"
        )
    };
}

pub(crate) const MISSION_BOARD: &str =
    mission_board_sql!("select * from mission_missions order by id desc limit $1");

pub(crate) const MISSION_BOARD_SUMMARY: &str = mission_board_sql!(
    "select * from mission_missions order by id desc limit $1",
    "'review_note', left(k.review_note, 600), 'report', left(k.report, 600),"
);

/// Mission `id` + `sources` only, without task/stage/model board aggregation.
pub(crate) const MISSION_SUMMARY_META: &str = r"
select jsonb_build_object(
  'missions', coalesce(jsonb_agg(jsonb_build_object('id', m.id, 'sources', m.sources) order by m.id desc), '[]'::jsonb))
  from (select id, sources from mission_missions order by id desc limit $1) m";

pub(crate) const HALTED_MISSIONS: &str = r"
select jsonb_build_object(
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
      'id', m.id, 'state', m.state,
      'halt', jsonb_build_object('event', m.halt_event, 'reason', m.halted, 'at_ms', m.halt_at_ms),
      'paused', null) order by m.id desc)
    from (select id, state, halted, halt_event, halt_at_ms, pause_event
            from mission_missions order by id desc limit $1) m
   where m.state in ('open', 'active') and m.halted is not null and m.pause_event is null), '[]'::jsonb))";

pub(crate) const MISSION_BY_ID: &str = concat!(
    mission_tasks_ctes!("select * from mission_missions where id = $1"),
    "\nselect row_to_json(x) from (\n      ",
    mission_board_select!(),
    "\n) x"
);

pub(crate) const MISSION_LOOP_HEALTH: &str = r"
select (
  select jsonb_build_object(
    'now_ms', spawn_now_ms(),
    'mission_id', m.id,
    'state', m.state,
    'paused', m.pause_event is not null,
    'halted', m.halted,
    'gate_aborts_total', m.gate_aborts,
    'gate_host_faults_total', m.gate_host_faults,
    'gate_rejections_total', m.gate_rejections,
    'task_states', coalesce((
      select jsonb_object_agg(s.state, s.cnt)
        from (select k.state, count(*)::bigint as cnt
                from mission_tasks k
               where k.mission_id = m.id
               group by k.state) s
    ), '{}'::jsonb),
    'waiting_tasks', coalesce((
      select jsonb_agg(jsonb_build_object(
               'id', k.id,
               'state', k.state,
               'since_ms', coalesce(k.updated_at_ms, k.created_at_ms))
               order by coalesce(k.updated_at_ms, k.created_at_ms) asc, k.id asc)
        from mission_tasks k
       where k.mission_id = m.id
         and k.state in ('assigned', 'delivered', 'reported', 'revise', 'accepted', 'landing')
    ), '[]'::jsonb),
    'recent_gate_counts', (
      select jsonb_build_object(
        'window_ms', 3600000,
        'aborts', count(*) filter (where f.verdict = 'aborted')::bigint,
        'host_faults', count(*) filter (where f.verdict = 'host_fault')::bigint,
        'rejections', count(*) filter (where f.verdict = 'rejected')::bigint
      )
      from mission_task_stage_facts f
      join mission_tasks k on k.id = f.task_id
     where k.mission_id = m.id
       and f.event_type = 'task.gated'
       and f.recorded_at_ms >= spawn_now_ms() - 3600000
    ),
    'active_gate_job', (
      select jsonb_build_object(
        'job_id', j.job_id,
        'task_id', j.task_id,
        'state', j.state,
        'node', j.node_id,
        'started_at_ms', coalesce(j.leased_at_ms, j.enqueued_at_ms)
      )
      from spawn_remote_jobs j
     where j.mission_id = m.id
       and j.kind = 'gate'
       and j.finished_at_ms is null
       and j.state in ('queued', 'leased', 'result_pending')
     order by coalesce(j.leased_at_ms, j.enqueued_at_ms) asc, j.job_id asc
     limit 1
    ),
    'last_landed', (
      select jsonb_build_object(
        'commit', e.kind #>> '{detail,record,to}',
        'task_id', k.id,
        'at_ms', e.recorded_at_ms
      )
      from mission_task_stage_facts f
      join mission_tasks k on k.id = f.task_id
      join spawn_events e on e.session_id = 'session_control'
       and e.event_name = 'control.recorded'
       and e.session_seq = f.session_seq
     where k.mission_id = m.id
       and f.event_type = 'task.landed'
     order by f.session_seq desc
     limit 1
    ),
    'main_red', (
      select jsonb_build_object(
        'scenario', r.scenario,
        'main', r.main,
        'since_ms', r.since_ms,
        'last_red_ms', r.red_ms
      )
      from mission_source_reds r
     where r.source = m.sources ->> 0
     order by r.red_ms desc, r.since_ms desc, r.scenario asc
     limit 1
    )
  )
  from mission_missions m
  where m.id = $1
)";

pub(crate) const TASK_LABEL_FACTS: &str = r"
select jsonb_build_object(
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
      'id', m.id, 'text', m.text, 'sources', m.sources, 'state', m.state,
      'gate', m.gate, 'accept', m.accept,
      'tasks', (select jsonb_agg(jsonb_build_object(
          'id', k.id, 'kind', k.kind, 'agent_id', k.agent_id, 'session_id', k.session_id,
          'brief', left(k.brief, 600), 'state', k.state, 'objective', k.objective)
          order by k.id)
        from mission_tasks k where k.mission_id = m.id and k.id = any($1)))
      order by m.id desc)
    from mission_missions m
   where m.id = any($2)
      or exists (select 1 from mission_tasks k where k.mission_id = m.id and k.id = any($1))),
   '[]'::jsonb))";

pub(crate) const LABEL_FACTS: &str = r"
with named as (
  select distinct on (k.session_id) k.id
    from mission_tasks k
   where k.session_id is not null
   order by k.session_id, k.id desc
), shown as (
  select k.* from mission_tasks k join mission_missions m on m.id = k.mission_id
   where k.id in (select id from named)
      or k.state not in ('landed', 'cancelled', 'accepted')
      or (k.state = 'accepted' and m.gate is not null)
)
select jsonb_build_object(
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
      'id', m.id, 'text', left(m.text, 400), 'sources', m.sources, 'state', m.state,
      'gate', m.gate, 'accept', m.accept, 'objectives', m.objectives,
      'tasks', coalesce((select jsonb_agg(jsonb_build_object(
          'id', k.id, 'kind', k.kind, 'agent_id', k.agent_id, 'session_id', k.session_id,
          'brief', left(k.brief, 600), 'state', k.state, 'objective', k.objective,
          'created_at_ms', k.created_at_ms, 'updated_at_ms', k.updated_at_ms) order by k.id)
        from shown k where k.mission_id = m.id), '[]'::jsonb)) order by m.id desc)
    from mission_missions m), '[]'::jsonb),
  'residents', coalesce((select jsonb_agg(jsonb_build_object(
      'name', r.name, 'agent_id', r.agent_id, 'session_id', r.session_id, 'state', r.state)
      order by r.name)
    from mission_residents r), '[]'::jsonb),
  'inputs', coalesce((select jsonb_agg(jsonb_build_object(
      'session_id', c.session_id, 'principal', c.principal,
      'text', left(coalesce(c.action ->> 'text', c.action ->> 'prompt', ''), 600),
      'created_at_ms', c.created_at_ms) order by c.session_id)
    from (select distinct on (d.session_id) d.*
            from spawn_commands d
           where d.session_id = 'session_supervisor'
              or d.session_id in (select session_id from mission_residents)
           order by d.session_id, d.id desc) c), '[]'::jsonb)
)";

pub(crate) const SOURCE_HOLDS: &str = concat!(
    r"
select jsonb_build_object('now_ms', spawn_now_ms(), 'holds', ",
    active_holds!(),
    ")"
);

macro_rules! hold_expiries_body {
    () => {
        r"select coalesce(jsonb_agg(jsonb_build_object(
         'event_id', e.id, 'at_ms', e.recorded_at_ms, 'source', x.r ->> 'source',
         'hold', x.r -> 'hold', 'expires_ms', x.r -> 'expires_ms',
         'reason', held.r ->> 'reason', 'held_at_ms', held.at_ms, 'bound_s', held.r -> 'bound_s',
         'main', held.r ->> 'main',
         'waiting', coalesce((
            select jsonb_agg(jsonb_build_object('task', w.id::bigint, 'mission', k.mission_id)
                             order by w.n)
              from jsonb_array_elements_text(
                     case when jsonb_typeof(x.r -> 'waiting') = 'array'
                          then x.r -> 'waiting' else '[]'::jsonb end) with ordinality w(id, n)
              left join mission_tasks k on k.id = w.id::bigint), '[]'::jsonb))
         order by e.session_seq), '[]'::jsonb)
  from spawn_events e
 cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
  left join lateral (
    select h.kind -> 'detail' -> 'record' as r, h.recorded_at_ms as at_ms
      from spawn_events h
     where h.id = (x.r ->> 'hold')::bigint and h.session_id = 'session_control') held on true
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' in ('source.released', 'source.hold_expired')
   and x.r ->> 'type' = 'source.hold_expired'
   and not exists (select 1 from told where tag = 'missions source-hold-expired-' || e.id)"
    };
}

pub(crate) const HOLD_EXPIRIES: &str = concat!(supervisor_told_cte!(), hold_expiries_body!());

pub(crate) const OBJECTIVE_LANDINGS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object('objective', x.objective, 'metric', x.metric)
                          || case when x.retired then jsonb_build_object('retired', true)
                                  else '{}'::jsonb end
                          order by x.at_ms desc, x.id desc), '[]'::jsonb)
  from (
   select k.objective, k.metric, false as retired, k.updated_at_ms as at_ms, k.id
     from mission_tasks k
    where k.mission_id = $1 and k.state = 'landed' and k.objective is not null
   union all
   select (e.kind -> 'detail' -> 'record' ->> 'objective')::integer, null, false,
          e.recorded_at_ms, e.id
     from spawn_events e
    where e.session_id = 'session_control' and e.event_name = 'control.recorded'
      and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved'
      and e.kind -> 'detail' -> 'record' ->> 'id' = $1::text
   union all
   select substring(split_part(ltrim(k.brief, E' \t\r\n'), E'\n', 1) from
                    '(?:^|[[:space:]#])Objective[[:space:]]+0*([1-9][0-9]{0,8})(?:[[:space:]:—-]|$)')::integer,
          null, false, k.updated_at_ms, k.id
     from mission_tasks k
    where k.mission_id = $1 and k.state = 'landed' and k.objective is null
      and split_part(ltrim(k.brief, E' \t\r\n'), E'\n', 1)
          ~ '(?:^|[[:space:]#])Objective[[:space:]]+0*([1-9][0-9]{0,8})(?:[[:space:]:—-]|$)'
   union all
   select o.objective, null, true, o.at_ms, o.event
     from mission_retired_objectives o
    where o.mission_id = $1) x";

macro_rules! objective_outcomes_agg {
    () => {
        r"jsonb_agg(jsonb_build_object(
         'seq', o.seq, 'type', o.r ->> 'type', 'task', k.id, 'objective', k.objective,
         'verdict', o.r ->> 'verdict', 'merge', o.r ->> 'merge',
         'measure', o.r ->> 'measure', 'yielded', o.r -> 'yielded',
         'event_id', o.event_id, 'at_ms', o.at_ms,
         'continues', (o.r ->> 'continues')::bigint, 'chain', o.r -> 'chain',
         'branch', o.r ->> 'branch', 'commit', o.r ->> 'commit', 'diff', o.r ->> 'diff',
         'tool_calls', o.r -> 'tool_calls', 'budget', o.r -> 'budget',
         'reason', o.r ->> 'reason')
         order by o.seq)"
    };
}

macro_rules! objective_outcomes_from {
    ($filter:literal) => {
        concat!(
            r"
  from mission_tasks k
 cross join lateral (
   select e.id as event_id, e.recorded_at_ms as at_ms, e.session_seq as seq,
          e.kind -> 'detail' -> 'record' as r
     from spawn_events e
    where e.session_id = 'session_control' and e.event_name = 'control.recorded'
      and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
   offset 0) o
 where ",
            $filter,
            r" and k.objective is not null
   and (o.r ->> 'type' in ('task.gated', 'task.aborted', 'task.over_budget')
        or (o.r ->> 'type' = 'task.cancelled' and o.r ->> 'yielded' = 'true'))"
        )
    };
}

pub(crate) const OBJECTIVE_OUTCOMES: &str = concat!(
    "select coalesce(",
    objective_outcomes_agg!(),
    ", '[]'::jsonb)",
    objective_outcomes_from!("k.mission_id = $1"),
);

pub(crate) const OBJECTIVE_OUTCOMES_FOR: &str = concat!(
    "select coalesce(jsonb_object_agg(x.mission_id::text, x.outcomes), '{}'::jsonb) from (\
       select k.mission_id, ",
    objective_outcomes_agg!(),
    " as outcomes",
    objective_outcomes_from!("k.mission_id = any($1)"),
    " group by k.mission_id) x",
);

macro_rules! objective_yields_body {
    () => {
        r"
select coalesce(jsonb_agg(jsonb_build_object(
         'event_id', x.id, 'at_ms', x.at_ms, 'id', k.id,
         'mission', k.mission_id, 'objective', x.r -> 'objective',
         'failures', x.r -> 'failures', 'limit', x.r -> 'limit',
         'reason', coalesce(x.r ->> 'yield_reason', x.r ->> 'reason'))
         order by x.seq), '[]'::jsonb)
  from mission_tasks k
 cross join lateral (
   select e.id, e.recorded_at_ms as at_ms, e.session_seq as seq,
          e.kind -> 'detail' -> 'record' as r
     from spawn_events e
    where e.session_id = 'session_control' and e.event_name = 'control.recorded'
      and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
      and e.kind -> 'detail' -> 'record' ->> 'type' in ('task.cancelled', 'task.aborted')
   offset 0) x
 where k.state = 'cancelled' and k.objective is not null
   and x.r ->> 'yielded' = 'true'
   and not exists (select 1 from told where tag = 'missions objective-yielded-' || x.id)"
    };
}

pub(crate) const OBJECTIVE_YIELDS: &str = concat!(supervisor_told_cte!(), objective_yields_body!());

macro_rules! objective_solved_news_body {
    () => {
        r"
select coalesce(jsonb_agg(
         ((e.kind -> 'detail' -> 'record') - 'log'::text)
           || jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms,
                                 'mission', (e.kind -> 'detail' -> 'record' ->> 'id')::bigint)
         order by e.session_seq), '[]'::jsonb)
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved'
   and not exists (select 1 from told where tag = 'missions objective-solved-' || e.id)"
    };
}

pub(crate) const OBJECTIVE_SOLVED_NEWS: &str =
    concat!(supervisor_told_cte!(), objective_solved_news_body!());

pub(crate) const OBJECTIVE_HISTORY: &str = r"
select coalesce(jsonb_agg(z.h order by z.seq desc), '[]'::jsonb)
  from (select e.session_seq as seq,
               jsonb_build_object('task', (r ->> 'id')::bigint, 'verdict', r ->> 'verdict',
                                  'reason', r ->> 'reason', 'metric', r ->> 'metric',
                                  'stage_progress', r -> 'stage_progress',
                                  'progress_delta', r -> 'progress_delta',
                                  'at_ms', e.recorded_at_ms) as h
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and r ->> 'type' = 'task.gated' and r ->> 'verdict' in ('accepted', 'rejected', 'incompatible', 'aborted')
           and (r ->> 'id')::bigint in (select id from mission_tasks
                                         where mission_id = $1 and objective = $2)
         order by e.session_seq desc
         limit $3) z";

pub(crate) const OBJECTIVE_PRIOR_WORK: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'task', k.id, 'branch', c.branch, 'commit', coalesce(spawn_commit_now(c.commit), c.commit),
         'outcome', o.outcome,
         'reason', o.reason, 'report', k.report) order by k.id desc), '[]'::jsonb)
  from (select id, session_id, report, created_at_ms from mission_tasks
         where mission_id = $1 and objective = $2 and state = 'cancelled'
         order by id desc limit $3) k
  left join lateral (
    select a.kind -> 'detail' -> 'artifact' ->> 'branch' as branch,
           a.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
      from spawn_events a
     where a.session_id = k.session_id and a.event_name = 'artifact.committed'
       and a.recorded_at_ms >= k.created_at_ms
       and a.recorded_at_ms < coalesce((select min(n.created_at_ms) from mission_tasks n
                                         where n.session_id = k.session_id
                                           and n.created_at_ms > k.created_at_ms),
                                        9223372036854775807)
       and a.kind -> 'detail' ->> 'reason' is distinct from 'set_aside'
     order by a.id desc limit 1) c on true
  left join lateral (
    select case x.r ->> 'type'
             when 'task.gated' then x.r ->> 'verdict'
             when 'task.aborted' then 'aborted'
             else case when x.r ->> 'yielded' = 'true' then 'yielded' else 'cancelled' end
           end as outcome,
           x.r ->> 'reason' as reason
      from (select e.session_seq as seq, e.kind -> 'detail' -> 'record' as r
              from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'id' = k.id::text
            offset 0) x
     where x.r ->> 'type' in ('task.gated', 'task.aborted', 'task.cancelled')
     order by x.seq desc limit 1) o on true";

pub(crate) const TASK_HOST_FAULTS: &str = r"
select count(*)
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'id' = $1
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
   and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault'
   and e.kind -> 'detail' -> 'record' ->> 'revision' = $2
   and e.kind -> 'detail' -> 'record' ->> 'base' = $3
   and coalesce(e.kind -> 'detail' -> 'record' -> 'fact' ->> 'on', '') not in ('base', 'candidate and base', 'main', 'test server')
   and not (coalesce(e.kind -> 'detail' -> 'record' -> 'fact' ->> 'on', '') = 'sandbox'
            and coalesce(e.kind -> 'detail' -> 'record' -> 'fact' ->> 'tree', '') <> 'candidate')
   and coalesce(e.kind -> 'detail' -> 'record' ->> 'evidence', '') not in
       ('base_disagrees', 'cannot_judge', 'main_red', 'load_sensitive', 'load_sensitive_parked',
        'gate_evidence_gap')";

pub(crate) const OBJECTIVE_FORK: &str = r"
select coalesce((
  select jsonb_build_object('task', p.id, 'commit', coalesce(spawn_commit_now(c.commit), c.commit))
         || case when p.id = k.reassign_of then jsonb_build_object('reassign', true)
                 else '{}'::jsonb end
    from mission_tasks k
    join mission_tasks p on p.mission_id = k.mission_id
                        and (p.id = k.reassign_of or p.objective = k.objective)
                        and p.id < k.id and p.state = 'cancelled'
   cross join lateral (
     select least(
              coalesce((select min(n.created_at_ms) from mission_tasks n
                         where n.session_id = p.session_id
                           and n.created_at_ms > p.created_at_ms),
                       9223372036854775807),
              coalesce((select min(a.recorded_at_ms) from spawn_events a
                         where a.session_id = p.session_id
                           and a.event_name = 'artifact.committed'
                           and a.source_event_id = 'set-aside:' || p.id),
                       9223372036854775807)) as until) w
   cross join lateral (
     select a.kind -> 'detail' -> 'artifact' ->> 'commit' as commit
       from spawn_events a
      where a.session_id = p.session_id and a.event_name = 'artifact.committed'
        and a.recorded_at_ms >= p.created_at_ms and a.recorded_at_ms < w.until
        and a.kind -> 'detail' ->> 'reason' is distinct from 'set_aside'
      order by a.id desc limit 1) c
   where k.id = $1 and k.kind = 'ephemeral'
     and (k.objective is not null or k.reassign_of is not null)
     and exists (select 1 from spawn_events a
                  where a.session_id = p.session_id and a.event_name = 'artifact.committed'
                    and a.recorded_at_ms >= p.created_at_ms and a.recorded_at_ms < w.until
                    and a.kind -> 'detail' ->> 'reason'
                        in ('tool_completed', 'turn_stopped', 'execution_ended'))
   order by (p.id = k.reassign_of) is true desc, p.id desc limit 1), 'null'::jsonb)";

pub(crate) const SESSION_LINKS: &str = r"
with execs as (
  select e.execution_id, e.command_id,
         lag(e.execution_id) over (order by e.started_at_ms, e.execution_id) as prev_execution_id
    from agent_executions e
   where e.session_id = $1
)
select jsonb_build_object(
  'restart_of', (
    select coalesce(jsonb_object_agg(e.execution_id, coalesce(r.execution_id, e.prev_execution_id)),
                    '{}'::jsonb)
      from execs e
      join spawn_commands c on c.id = e.command_id
       and c.principal = 'spawn-dispatch' and c.idempotency_key ~ '^restart-[0-9]+-[0-9]+$'
      left join lateral (
        select x.kind -> 'detail' -> 'record' ->> 'execution_id' as execution_id
          from spawn_events x
         where x.session_id = 'session_control' and x.event_name = 'control.recorded'
           and x.kind -> 'detail' -> 'record' ->> 'type' = 'task.restarted'
           and x.kind -> 'detail' -> 'record' ->> 'task' = split_part(c.idempotency_key, '-', 2)
           and x.kind -> 'detail' -> 'record' ->> 'n' = split_part(c.idempotency_key, '-', 3)
         order by x.session_seq desc limit 1) r on true),
  'reassigned_to', (
    select jsonb_build_object('task', n.id, 'session_id', n.session_id)
      from mission_tasks o join mission_tasks n on n.reassign_of = o.id
     where o.session_id = $1
     order by n.id desc limit 1),
  'reassigned_from', (
    select jsonb_build_object('task', o.id, 'session_id', o.session_id)
      from mission_tasks n join mission_tasks o on o.id = n.reassign_of
     where n.session_id = $1
     order by n.id desc limit 1))";

pub(crate) const GATED: &str = r"
select coalesce(jsonb_agg(row_to_json(x) order by x.id), '[]'::jsonb)
from (
  select m.id, m.state, m.gate, m.accept, m.budget, mb.now as baseline,
         m.halted, m.halt_at_ms, m.scenario_floor,
         m.scenario_names, spawn_now_ms() as now_ms, m.pause_event is not null as paused,
         m.gate_rejections, m.gate_aborts, m.gate_abort_due_ms,
         m.auto_resume_count, m.last_auto_resume_ms,
         m.gate_room_task, m.gate_room_since_ms,
         m.gate_room_last_ms,
         m.gate_room_waits, m.gate_room_escalated, m.gate_host_faults, m.gate_host_task,
         m.gate_host_due_ms, m.gate_base_disagrees, m.gate_rejection_objective,
         m.objectives, m.node_labels, m.sources ->> 0 as source,
         (select h.hold from mission_source_holds h where h.source = m.sources ->> 0) as hold,
         (select jsonb_build_object('main', coalesce(rm.now, pick.main),
                                    'scenario', pick.scenario,
                                    'since_ms', pick.since_ms,
                                    'latest_ms', agg.last_red_ms,
                                    'probed_ms', p.probed_ms,
                                    'probed_candidates', coalesce(p.probed_candidates, '[]'::jsonb))
            from lateral (
              -- The episodes on THIS mission's baseline main, commit-mapped
              -- through the same inlined rows lateral the rest of GATED uses
              -- (objective 190: the plan reads the map's primary key, no
              -- plpgsql call per episode), and exactly the set the
              -- `source.main_probe` due guard filters on; a null baseline
              -- (fixtures / a baseline the map dropped) keeps the
              -- source-wide set. The representative is the newest red, not
              -- the oldest: an old stuck episode on a previous main must not
              -- name the scenario the integrator runs for the current red.
              select r.*,
                     row_number() over (order by r.red_ms desc,
                                               r.since_ms desc,
                                               r.scenario asc) as pick_rn
                from mission_source_reds r
                cross join lateral spawn_commit_now_rows(r.main) rmap
               where r.source = m.sources ->> 0
                 and (m.baseline is null
                      or coalesce(rmap.now, r.main) = coalesce(mb.now, m.baseline))
            ) pick
            cross join lateral spawn_commit_now_rows(pick.main) rm
            cross join lateral (
              -- The SAME filtered set as the pick, with the same per-episode
              -- mapping: the due guard anchors the interval on
              -- max(r.red_ms) across all commit-mapped episodes, so the
              -- client's red_holds math must project that same max (R2 P1:
              -- an oldest-row `red_ms` made a 70-minute check-tests episode
              -- outrank a 30-minute check-web one and the client declared
              -- every pass due while the server guard refused the probe as
              -- not due).
              select max(r2.red_ms) as last_red_ms
                from mission_source_reds r2
                cross join lateral spawn_commit_now_rows(r2.main) amap
               where r2.source = m.sources ->> 0
                 and (m.baseline is null
                      or coalesce(amap.now, r2.main) = coalesce(mb.now, m.baseline))
            ) agg
            left join mission_source_red_probes p on p.source = pick.source
           where pick.pick_rn = 1) as red,
         (select max(e.recorded_at_ms) from spawn_events e
           where e.session_id = 'session_control' and e.event_name = 'control.recorded'
             and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.configured'
             and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text) as configured_ms,
         coalesce(t.tasks, '[]'::jsonb) as tasks
    from mission_missions m
    cross join lateral spawn_commit_now_rows(m.baseline) mb
    left join lateral (
      select jsonb_agg(jsonb_build_object(
               'id', k.id, 'agent_id', k.agent_id,
               'session_id', k.session_id, 'state', k.state,
               'base', kb.now,
               'candidate', kc.now, 'scenario', k.scenario,
               'delivered_at_ms', k.delivered_at_ms, 'objective', k.objective,
               'revisions', k.revisions, 'brief', k.brief, 'report', k.report,
               'updated_at_ms', k.updated_at_ms, 'held_by', k.held_by,
               'continues', k.continues,
               'gate_load_sensitive_pushed',
               coalesce(kl.now, k.gate_load_sensitive_pushed),
               'gate_load_sensitive_scenarios', k.gate_load_sensitive_scenarios,
               'gate_parked_pushed', coalesce(kp.now, k.gate_parked_pushed),
               'unsealed', kq.digest is not null and kq.digest is distinct from k.report_contract)
               order by k.id) as tasks
        from mission_tasks k
        left join mission_residents r on r.agent_id = k.agent_id
        cross join lateral spawn_commit_now_rows(k.base) kb
        cross join lateral spawn_commit_now_rows(k.candidate) kc
        cross join lateral spawn_commit_now_rows(k.gate_load_sensitive_pushed) kl
        cross join lateral spawn_commit_now_rows(k.gate_parked_pushed) kp
        left join lateral (select c.digest from coord_contracts c where c.task = k.id
                            order by c.revision desc limit 1) kq on true
       where k.mission_id = m.id
         and k.state not in ('cancelled', 'landed')
         and spawn_task_may_continue(k.state, m.state, true, r.state)) t on true
   where m.gate is not null
     and (m.state in ('open', 'active') or t.tasks is not null)
) x";

pub(crate) const SOURCE_REDS_FOR_SOURCE: &str = r"
select coalesce(jsonb_agg(row_to_json(x) order by scenario), '[]'::jsonb)
from (
  select source, scenario, main, since_ms, red_ms
    from mission_source_reds
   where source = $1
) x";

macro_rules! control_news_sql {
    ($item:expr, $join:expr, $where_extra:expr) => {
        concat!(
            "select coalesce(jsonb_agg(",
            $item,
            " order by e.session_seq), '[]'::jsonb)\n  from spawn_events e\n \
             cross join lateral (select e.kind -> 'detail' -> 'record' as r) x",
            $join,
            "\n where e.session_id = 'session_control' and e.event_name = 'control.recorded'\n   and ",
            $where_extra
        )
    };
}

macro_rules! task_news_sql {
    ($rec:literal, $where_extra:literal) => {
        control_news_sql!(
            concat!(
                $rec,
                " || jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms, 'mission', k.mission_id)"
            ),
            "\n  left join mission_tasks k on k.id = (r ->> 'id')::bigint",
            $where_extra
        )
    };
}

macro_rules! plain_news_sql {
    ($where_extra:literal) => {
        control_news_sql!(
            "r || jsonb_build_object('event_id', e.id, 'at_ms', e.recorded_at_ms)",
            "",
            $where_extra
        )
    };
}

macro_rules! def_told_query {
    ($body:ident, $name:ident, task $rec:literal, $where:literal) => {
        macro_rules! $body {
            () => {
                task_news_sql!($rec, $where)
            };
        }
        pub(crate) const $name: &str = concat!(supervisor_told_cte!(), $body!());
    };
    ($body:ident, $name:ident, plain, $where:literal) => {
        macro_rules! $body {
            () => {
                plain_news_sql!($where)
            };
        }
        pub(crate) const $name: &str = concat!(supervisor_told_cte!(), $body!());
    };
}

def_told_query!(
    gate_room_escalations_body,
    GATE_ROOM_ESCALATIONS,
    task "r",
    "e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
   and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'no_room'
   and e.kind -> 'detail' -> 'record' ->> 'escalate' = 'true'
   and (not exists (select 1 from told where tag = 'host gate-room-' || e.id)
        or exists (select 1 from mission_missions m
                    where m.id = k.mission_id and m.gate_room_escalated
                      and m.gate_room_task = (r ->> 'id')::bigint
                      and m.gate_room_since_ms <= e.recorded_at_ms))"
);

def_told_query!(
    gate_host_fault_escalations_body,
    GATE_HOST_FAULT_ESCALATIONS,
    task "(r - 'log')",
    "e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
   and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault'
   and e.kind -> 'detail' -> 'record' ->> 'escalate' = 'true'
   and not exists (select 1 from told where tag = 'host gate-host-fault-' || e.id)"
);

def_told_query!(
    main_red_news_body,
    MAIN_RED_NEWS,
    plain,
    "e.kind -> 'detail' -> 'record' ->> 'type' in ('source.main_red', 'source.main_green')
   and ((r ->> 'type' = 'source.main_red' and r ->> 'alert' = 'true'
         and not exists (select 1 from told where tag = 'host main-red-' || e.id))
        or (r ->> 'type' = 'source.main_green'
            and not exists (select 1 from told where tag = 'host main-green-' || e.id)))"
);

def_told_query!(
    source_away_news_body,
    SOURCE_AWAY_NEWS,
    plain,
    "e.kind -> 'detail' -> 'record' ->> 'type' in ('alert.fired', 'alert.cleared')
   and r ->> 'kind' = 'source_away'
   and ((r ->> 'type' = 'alert.fired'
         and not exists (select 1 from told where tag = 'host source-away-' || e.id))
        or (r ->> 'type' = 'alert.cleared'
            and not exists (select 1 from told where tag = 'host source-back-' || e.id)))"
);

def_told_query!(
    gate_base_disagrees_alerts_body,
    GATE_BASE_DISAGREES_ALERTS,
    task "(r - 'log')",
    "e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
   and e.kind -> 'detail' -> 'record' ->> 'verdict' = 'host_fault'
   and e.kind -> 'detail' -> 'record' ->> 'evidence' = 'base_disagrees'
   and e.kind -> 'detail' -> 'record' ->> 'alert' = 'true'
   and not exists (select 1 from told where tag = 'host gate-base-disagrees-' || e.id)"
);

def_told_query!(
    over_budget_escalations_body,
    OVER_BUDGET_ESCALATIONS,
    task "r",
    "e.kind -> 'detail' -> 'record' ->> 'type' = 'task.over_budget'
   and e.kind -> 'detail' -> 'record' ->> 'chain' = 'true'
   and not exists (select 1 from told where tag = 'host over-budget-' || e.id)"
);

def_told_query!(
    drain_expiries_body,
    DRAIN_EXPIRIES,
    plain,
    "e.kind -> 'detail' -> 'record' ->> 'type' = 'integrator.drain_expired'
   and not exists (select 1 from told where tag = 'host integrator-drain-expired-' || e.id)"
);

pub(crate) const LAST_GATES: &str = r"
select coalesce(jsonb_object_agg(z.task, z.gate), '{}'::jsonb)
  from (select distinct on (f.task_id) f.task_id::text as task,
               jsonb_build_object('verdict', f.verdict, 'reason', f.reason,
                                  'metric', f.metric, 'candidate', f.candidate,
                                  'at_ms', f.recorded_at_ms)
               || f.binding as gate
          from mission_task_stage_facts f
         where f.event_type = 'task.gated'
         order by f.task_id, f.session_seq desc) z";

macro_rules! objective_backlogs_body {
    () => {
        r"
select coalesce(jsonb_agg(jsonb_build_object('mission', m.id,
                                             'backlog', m.objectives ->> 'backlog')
                          order by m.id), '[]'::jsonb)
  from mission_missions m
 where m.objectives ->> 'backlog' is not null and m.state in ('open', 'active')"
    };
}

pub(crate) const OBJECTIVE_BACKLOGS: &str = objective_backlogs_body!();

macro_rules! mission_task_chain {
    () => {
        r"'landed_seq', case when k.state = 'landed' then (
                       select max(f.session_seq)
                         from mission_task_stage_facts f
                        where f.task_id = k.id and f.event_type = 'task.landed'
                     ) end,
                     'chain', case when exists (select 1 from coord_contracts c where c.task = k.id) then (
                       select jsonb_build_object(
                                'contract_digest', ch.contract_digest,
                                'base_commit', ch.base_commit,
                                'handoff_digest', rp.handoff_digest,
                                'commit', rp.commit,
                                'touched', coalesce(rp.touched, '[]'::jsonb),
                                'gate_verdict', gt.gate_verdict,
                                'gate_verifier', gt.gate_verifier,
                                'verifier_digest', gt.verifier_digest,
                                'gate_signed', coalesce(gt.gate_signed, false),
                                'review_by', rv.review_by,
                                'review_signed', coalesce(rv.review_signed, false))
                         from (select c.digest as contract_digest,
                                      c.contract -> 'base' ->> 'commit' as base_commit
                                 from coord_contracts c
                                where c.task = k.id
                                order by c.revision desc limit 1) ch
                         left join lateral (
                           select f.session_seq as reported_seq,
                                  f.chain ->> 'handoff_digest' as handoff_digest,
                                  f.chain ->> 'commit' as commit,
                                  f.chain -> 'touched' as touched
                             from mission_task_stage_facts f
                            where f.task_id = k.id
                              and f.event_type = 'task.reported'
                              and f.chain ->> 'contract' = ch.contract_digest
                            order by f.session_seq desc limit 1) rp on true
                         left join lateral (
                           select f.verdict as gate_verdict,
                                  f.chain ->> 'verifier' as gate_verifier,
                                  f.chain ->> 'verifier_digest' as verifier_digest,
                                  coalesce((f.chain ->> 'signed')::boolean, false) as gate_signed
                             from mission_task_stage_facts f
                            where rp.handoff_digest is not null
                              and f.task_id = k.id
                              and f.session_seq > rp.reported_seq
                              and f.event_type = 'task.gated'
                              and f.verdict = 'accepted'
                              and f.chain ->> 'handoff_digest' = rp.handoff_digest
                            order by f.session_seq desc limit 1) gt on true
                         left join lateral (
                           select f.chain ->> 'by' as review_by,
                                  coalesce((f.chain ->> 'signed')::boolean, false) as review_signed
                             from mission_task_stage_facts f
                            where rp.handoff_digest is not null
                              and f.task_id = k.id
                              and f.session_seq > rp.reported_seq
                              and f.event_type = 'task.reviewed'
                              and f.verdict = 'accepted'
                              and f.chain ->> 'handoff_digest' = rp.handoff_digest
                            order by f.session_seq desc limit 1) rv on true
                     ) end"
    };
}

macro_rules! mission_rows {
    ($missions:literal $(, $feature_fields:literal)?) => {
        concat!(
            r"
select coalesce(jsonb_agg(row_to_json(x) order by x.id), '[]'::jsonb)
from (
  select m.id, m.text, m.state, m.sources, m.gate, m.accept, m.budget, m.baseline, m.halted,
         m.scenario_floor, m.gate_rejections, m.gate_aborts, m.objectives,
         m.created_at_ms, m.updated_at_ms,
         (select max(e.recorded_at_ms) from spawn_events e
           where e.session_id = 'session_control' and e.event_name = 'control.recorded'
             and e.kind -> 'detail' -> 'record' ->> 'type' = 'mission.configured'
             and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text) as configured_ms,
         coalesce((select jsonb_agg(jsonb_build_object(
                     'event', e.id,
                     'objective', (e.kind -> 'detail' -> 'record' ->> 'objective')::integer,
                     'task', (e.kind -> 'detail' -> 'record' ->> 'task')::bigint,
                     'base', e.kind -> 'detail' -> 'record' ->> 'base',
                     'at_ms', e.recorded_at_ms) order by e.session_seq, e.id)
                     from spawn_events e
                    where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                      and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.solved'
                      and e.kind -> 'detail' -> 'record' ->> 'id' = m.id::text), '[]'::jsonb)
           as solved_on_base,
         coalesce((select jsonb_agg(jsonb_build_object(
                     'objective', o.objective, 'by', o.by, 'reason', o.reason,
                     'caller', o.caller, 'at_ms', o.at_ms) order by o.at_ms, o.event)
                     from mission_retired_objectives o where o.mission_id = m.id), '[]'::jsonb)
           as retired,
         (select jsonb_build_object('name', r.name, 'agent_id', r.agent_id,
                                    'session_id', r.session_id, 'state', r.state)
            from mission_residents r where r.name = m.objectives ->> 'resident') as resident,
         coalesce((select jsonb_agg(jsonb_build_object(
                     'id', k.id, 'kind', k.kind, 'agent_id', k.agent_id,
                     'session_id', k.session_id, 'state', k.state, 'revisions', k.revisions,
                     'objective', k.objective, 'candidate', k.candidate, 'base', k.base,
                     'metric', k.metric, 'scenario', k.scenario,
                     'brief', left(k.brief, 600), 'review_note', left(k.review_note, 2000),
                     'created_by', k.created_by, 'created_at_ms', k.created_at_ms,
                     'delivered_at_ms', k.delivered_at_ms, 'updated_at_ms', k.updated_at_ms,
                     ",
            mission_task_chain!(),
            $($feature_fields,)?
            r",
                     'gates', coalesce((
                        select jsonb_agg(jsonb_build_object(
                                 'verdict', f.verdict, 'reason', f.reason,
                                 'metric', f.metric, 'candidate', f.candidate,
                                 'at_ms', f.recorded_at_ms) order by f.session_seq)
                          from mission_task_stage_facts f
                         where f.task_id = k.id and f.event_type = 'task.gated'), '[]'::jsonb))
                     order by k.id desc)
                   from mission_tasks k where k.mission_id = m.id), '[]'::jsonb) as tasks
    from mission_missions m
   where ",
            $missions,
            "\n) x"
        )
    };
}

pub(crate) const OBJECTIVE_MISSIONS: &str =
    mission_rows!("m.objectives is not null and m.state in ('open', 'active')");

pub(crate) const OBJECTIVE_MISSION_HEADERS: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'id', m.id, 'text', m.text, 'objectives', m.objectives) order by m.id), '[]'::jsonb)
  from mission_missions m
 where m.objectives is not null and m.state in ('open', 'active')";

pub(crate) const FEATURE_MISSIONS_FOR: &str = mission_rows!(
    "(m.objectives is not null or jsonb_array_length(m.sources) > 0) \
     and m.state in ('open', 'active') \
     and ($1::bigint is null or m.id = $1::bigint)",
    r",
                     'contract_goal', (select c.contract ->> 'goal' from coord_contracts c
                                        where c.task = k.id order by c.revision desc limit 1),
                     'landed_commit', case when k.state = 'landed' then (
                       select e.kind #>> '{detail,record,to}'
                         from spawn_events e where e.session_id = 'session_control'
                          and e.event_name = 'control.recorded'
                          and e.session_seq = (select max(f.session_seq) from mission_task_stage_facts f
                             where f.task_id = k.id and f.event_type = 'task.landed')) end,
                     'gate_gap', case when k.state = 'reported' then (
                       select jsonb_build_object('event', e.id, 'missing', r ->> 'missing_evidence', 'at_ms', e.recorded_at_ms)
                         from spawn_events e cross join lateral (select e.kind #> '{detail,record}' as r) x
                        where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                          and e.session_seq = (select max(f.session_seq) from mission_task_stage_facts f
                             where f.task_id = k.id and f.event_type in ('task.gated','task.reported'))
                          and r ->> 'type' = 'task.gated' and r ->> 'verdict' = 'host_fault'
                          and r ->> 'revision' = k.revisions::text and r ->> 'evidence' = 'gate_evidence_gap') end"
);

pub(crate) const SOURCE_MISSIONS: &str = concat!(
    r"
select coalesce(jsonb_agg(row_to_json(x) order by x.id), '[]'::jsonb)
from (
  select m.id, m.sources,
         coalesce((select jsonb_agg(jsonb_build_object(
                     'id', k.id,
                     'state', k.state,
                     'objective', k.objective,
                     'base', k.base,
                     'candidate', k.candidate,
                     'updated_at_ms', k.updated_at_ms,
                     ",
    mission_task_chain!(),
    r"
                     )
                     order by k.id desc)
                   from mission_tasks k
                  where k.mission_id = m.id and k.state = 'landed'), '[]'::jsonb) as tasks
    from mission_missions m
   where m.sources ->> 0 = any($1)
     and not (m.id = any($2))
) x"
);

pub(crate) const SOURCE_MOVED_TRANSITIONS: &str = r"
select coalesce(jsonb_object_agg(s, edges), '{}') from (
  select r ->> 'source' as s, jsonb_agg(jsonb_build_object('session_seq', e.session_seq,
           'from', r ->> 'from', 'to', r ->> 'to') order by e.session_seq) as edges
    from spawn_events e, lateral (select e.kind -> 'detail' -> 'record' as r) x
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'
     and r ->> 'source' = any($1) and r ->> 'from' <> '' and r ->> 'to' <> ''
   group by 1) g";

/// One recorded `source.moved` of a source's main, `from` to `to`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct SourceMovedEdge {
    /// The record's place in `session_control`.
    pub session_seq: i64,
    /// Main before the move.
    pub from: String,
    /// Main after the move.
    pub to: String,
}

pub(crate) const OBJECTIVE_TASK: &str = r"
select (select jsonb_build_object(
          'id', k.id, 'mission_id', k.mission_id, 'kind', k.kind, 'agent_id', k.agent_id,
          'session_id', k.session_id, 'state', k.state, 'revisions', k.revisions,
          'objective', k.objective, 'candidate', k.candidate, 'base', k.base,
          'metric', k.metric, 'scenario', k.scenario, 'brief', k.brief,
          'review_note', k.review_note, 'report', k.report, 'gate_log', k.gate_log,
          'created_by', k.created_by, 'created_at_ms', k.created_at_ms,
          'delivered_at_ms', k.delivered_at_ms, 'updated_at_ms', k.updated_at_ms,
          'gates', coalesce((
             select jsonb_agg(jsonb_build_object(
                      'verdict', r ->> 'verdict', 'reason', r ->> 'reason',
                      'metric', r ->> 'metric', 'candidate', r ->> 'candidate',
                      'log', r ->> 'log', 'at_ms', e.recorded_at_ms) order by e.session_seq)
               from spawn_events e
              cross join lateral (select e.kind -> 'detail' -> 'record' as r) g
              where e.session_id = 'session_control'
                and e.event_name = 'control.recorded'
                and r ->> 'type' = 'task.gated'
                and r ->> 'id' = k.id::text), '[]'::jsonb))
          from mission_tasks k where k.id = $1)";

pub(crate) const TASK_TEXTS: &str = r"
select (select jsonb_build_object(
          'id', k.id, 'mission_id', k.mission_id, 'brief', k.brief, 'report', k.report,
          'review_note', k.review_note, 'updated_at_ms', k.updated_at_ms)
          from mission_tasks k where k.id = $1)";

pub(crate) const INTEGRATOR_LOCK_KEY: i32 = 1_399_957_336;

const INTEGRATOR_LOCK_HOLDER: &str = r"
select jsonb_build_object(
         'pid', l.pid, 'name', coalesce(a.application_name, ''),
         'connected_ms', (extract(epoch from a.backend_start) * 1000)::bigint)
  from pg_locks l
  left join pg_stat_activity a on a.pid = l.pid
 where l.locktype = 'advisory' and l.granted
   and l.database = (select d.oid from pg_database d where d.datname = current_database())
   and l.classid = $1::int4::oid
   and l.objid = hashtext(current_schema())::oid
   and l.objsubid = 2
 limit 1";

const INTEGRATOR_HOLDS_LOCK: &str = r"
select exists (
  select 1 from pg_locks l
   where l.locktype = 'advisory' and l.granted and l.pid = pg_backend_pid()
     and l.database = (select d.oid from pg_database d where d.datname = current_database())
     and l.classid = $1::int4::oid
     and l.objid = hashtext(current_schema())::oid
     and l.objsubid = 2)";

pub(crate) const SESSION_ACTIVITY: &str = "select id, recorded_at_ms, event_name,
                        coalesce(kind -> 'detail' ->> 'tool_use_id',
                                 kind -> 'detail' ->> 'job_id')
                   from spawn_events
                  where session_id = $1
                    and session_seq > coalesce((select max(session_seq) from spawn_events
                                                 where session_id = $1
                                                   and recorded_at_ms <= $2), 0)
                    and recorded_at_ms > $2
                    and event_name not in ('screen.observed', 'observation.recorded')
                  order by session_seq";

pub(crate) const FLEET_ALIVE: &str = "select coalesce(sum(least(greatest(gap, 0), $3)), 0)::bigint
                   from (select recorded_at_ms - lag(recorded_at_ms) over (order by id) as gap
                           from spawn_events
                          where id between $1 and $2) gaps";

pub(crate) const OVERRUN_AT: &str = "select recorded_at_ms from spawn_events
                   where session_id = 'session_control' and event_name = 'control.recorded'
                     and kind -> 'detail' -> 'record' ->> 'type' = 'task.over_budget'
                     and kind -> 'detail' -> 'record' ->> 'id' = $1
                   order by id desc limit 1";

pub(crate) const LATEST_CHECKPOINT: &str = "select coalesce(spawn_commit_now(kind -> 'detail' -> 'artifact' ->> 'commit'), kind -> 'detail' -> 'artifact' ->> 'commit')
                   from spawn_events
                  where agent_id = $1 and event_name = 'artifact.committed'
                  order by id desc limit 1";

pub(crate) const CHECKPOINT_AT: &str = "select jsonb_build_object(
                   'commit', coalesce(spawn_commit_now(kind -> 'detail' -> 'artifact' ->> 'commit'), kind -> 'detail' -> 'artifact' ->> 'commit'),
                   'at_ms', recorded_at_ms)
                   from spawn_events
                  where agent_id = $1 and event_name = 'artifact.committed'
                  order by id desc limit 1";

pub(crate) const REPORTED_COMMIT: &str = "select coalesce(spawn_commit_now(kind -> 'detail' -> 'record' ->> 'commit'), kind -> 'detail' -> 'record' ->> 'commit')
                   from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
                    and kind -> 'detail' -> 'record' ->> 'id' = $1
                  order by id desc limit 1";

pub(crate) const RESIDENTS_TO_KEEP: &str = "select r.agent_id, r.session_id, r.charter,
                        exists (select 1 from mission_missions m
                                 where m.state in ('open', 'active')
                                   and m.objectives ->> 'resident' = r.name
                                   and m.objectives ->> 'placement' = 'remote') as remote
                   from mission_residents r
                  where r.state = 'approved'
                    and exists (select 1 from spawn_events e
                                 where e.session_id = r.session_id
                                   and e.event_name = 'execution.started')
                  order by r.name";

macro_rules! resident_roster_body {
    () => {
        r"
select coalesce(jsonb_agg(jsonb_build_object('name', name, 'agent_id', agent_id,
                                             'session_id', session_id, 'state', state,
                                             'pool', pool) order by name), '[]'::jsonb)
  from mission_residents"
    };
}

pub(crate) const RESIDENT_ROSTER: &str = resident_roster_body!();

pub(crate) const DISPATCH_RECORDS: &str = concat!(
    supervisor_told_cte!(),
    "select jsonb_build_object(\n",
    "  'gate_room_escalations', (",
    gate_room_escalations_body!(),
    "),\n",
    "  'gate_host_fault_escalations', (",
    gate_host_fault_escalations_body!(),
    "),\n",
    "  'gate_base_disagrees_alerts', (",
    gate_base_disagrees_alerts_body!(),
    "),\n",
    "  'main_red_news', (",
    main_red_news_body!(),
    "),\n",
    "  'source_away_news', (",
    source_away_news_body!(),
    "),\n",
    "  'over_budget_escalations', (",
    over_budget_escalations_body!(),
    "),\n",
    "  'objective_yields', (",
    objective_yields_body!(),
    "),\n",
    "  'objective_solved_news', (",
    objective_solved_news_body!(),
    "),\n",
    "  'objective_backlogs', (",
    objective_backlogs_body!(),
    "),\n",
    "  'hold_expiries', (",
    hold_expiries_body!(),
    "),\n",
    "  'drain_expiries', (",
    drain_expiries_body!(),
    "),\n",
    "  'model_finals', (",
    crate::recovery::model_finals_body!(),
    ")\n",
    ")",
);

pub(crate) const WORK_BUNDLE: &str = concat!(
    "select jsonb_build_object(\n",
    "  'residents', (",
    resident_roster_body!(),
    "),\n",
    "  'tasks', (",
    delivery_tasks_body!(),
    "),\n",
    "  'cancelled', (",
    cancelled_deliveries_body!(),
    "),\n",
    "  'news', (",
    supervisor_told_cte!(),
    mission_news_body!(),
    "),\n",
    "  'moved', (",
    latest_source_moved_body!(),
    "),\n",
    "  'pauses', (",
    mission_pauses_body!(),
    ")\n",
    ")",
);

pub(crate) const HOME_MISSION_FACTS: &str = r"
select jsonb_build_object(
         'open_tasks',
         (select count(*)::bigint
            from mission_tasks k join mission_missions m on m.id = k.mission_id
           where k.state not in ('landed', 'cancelled')
             and (k.state <> 'accepted' or m.gate is not null)),
         'remote_residents',
         (select coalesce(jsonb_agg(distinct m.objectives ->> 'resident'
                                    order by m.objectives ->> 'resident'), '[]'::jsonb)
            from mission_missions m
           where m.state in ('open', 'active')
             and m.objectives ->> 'placement' = 'remote'
             and m.objectives ->> 'resident' is not null))";

pub(crate) const RETIRED_RESIDENTS: &str =
    "select agent_id, session_id from mission_residents where state = 'retired'";

macro_rules! arrival {
    () => {
        "coalesce(k.stolen_at_ms, k.created_at_ms)"
    };
}

pub(crate) const AGENT_SOURCE: &str = concat!(
    "select m.sources ->> 0
                   from mission_tasks k join mission_missions m on m.id = k.mission_id
                  where k.agent_id = $1
                    and not exists (select 1 from spawn_events e
                                     where e.agent_id = $1 and e.event_name = 'execution.started'
                                       and e.recorded_at_ms < ",
    arrival!(),
    ")
                  order by ",
    arrival!(),
    ", k.id limit 1"
);

pub(crate) const PUBLISHING_AGENTS: &str = concat!(
    "select a.agent_id,
                        (select m.sources ->> 0
                           from mission_tasks k join mission_missions m on m.id = k.mission_id
                          where k.agent_id = a.agent_id
                          order by ",
    arrival!(),
    ", k.id limit 1)
                   from (select distinct agent_id from mission_tasks
                          where state not in ('cancelled', 'landed')) a
                  where not exists (
                          select 1 from spawn_events e
                           where e.agent_id = a.agent_id and e.event_name = 'execution.started'
                             and e.recorded_at_ms < (select min(",
    arrival!(),
    ") from mission_tasks k
                                                      where k.agent_id = a.agent_id))
                  order by a.agent_id"
);

pub(crate) const SOURCE_PUSHES_PENDING: &str = concat!(
    "with ",
    owner_requests_pending!(),
    r"
select coalesce(jsonb_agg(jsonb_build_object('request', q.id, 'source', q.r ->> 'source',
                                             'commit', coalesce(spawn_commit_now(q.r ->> 'commit'),
                                                                q.r ->> 'commit'),
                                             'ref', q.r ->> 'ref',
                                             'at_ms', q.recorded_at_ms,
                                             'gated', coalesce((q.r ->> 'gated')::boolean, false),
                                             'urgent', coalesce((q.r ->> 'urgent')::boolean, false),
                                             'reason', q.r ->> 'reason')
                          order by q.session_seq), '[]'::jsonb)
  from pending q"
);

pub(crate) const SOURCE_PUSHES: &str = r"
with owner as (
  select e.id, e.session_seq, e.recorded_at_ms, e.kind -> 'detail' -> 'record' as r
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type'
         in ('source.push_requested', 'source.push_refused', 'source.moved')),
requests as (
  select q.id, q.session_seq, q.recorded_at_ms, q.r
    from owner q
   where q.r ->> 'type' = 'source.push_requested'
     and q.r ->> 'source' = $1::text
     and ($2::text is null or starts_with(q.r ->> 'commit', $2::text))
   order by q.session_seq desc
   limit $3::bigint)
select coalesce(jsonb_agg(jsonb_build_object('request', q.id, 'source', q.r ->> 'source',
                                             'commit', q.r ->> 'commit', 'ref', q.r ->> 'ref',
                                             'at_ms', q.recorded_at_ms,
                                             'gated', coalesce((q.r ->> 'gated')::boolean, false),
                                             'urgent', coalesce((q.r ->> 'urgent')::boolean, false),
                                             'reason', q.r ->> 'reason',
                                             'state', case when o.r is null then 'pending'
                                                           when o.r ->> 'type' = 'source.moved'
                                                           then 'applied'
                                                           else 'refused' end,
                                             'outcome', o.r || jsonb_build_object(
                                                 'event_id', o.id, 'at_ms', o.recorded_at_ms))
                          order by q.session_seq desc), '[]'::jsonb)
  from requests q
  left join lateral (select o.id, o.recorded_at_ms, o.r
                       from owner o
                      where o.r ->> 'type' in ('source.push_refused', 'source.moved')
                        and o.r ->> 'request' = q.id::text
                      order by o.session_seq
                      limit 1) o on true";

pub(crate) const SOURCE_PUSH_OUTCOME: &str = r"
select e.kind -> 'detail' -> 'record' || jsonb_build_object('event_id', e.id,
                                                            'at_ms', e.recorded_at_ms)
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type'
       in ('source.push_requested', 'source.push_refused', 'source.moved')
   and e.kind -> 'detail' -> 'record' ->> 'request' = ($1::bigint)::text
 order by e.session_seq
 limit 1";

pub(crate) const SOURCE_PUSH_LAST_NO_VERDICT: &str = r"
select e.kind -> 'detail' -> 'record' ->> 'reason'
  from spawn_events e
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'source.push_no_verdict'
   and e.kind -> 'detail' -> 'record' ->> 'request' = ($1::bigint)::text
 order by e.session_seq desc
 limit 1";

/// How the integrator applies an owner's landing request
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushRequest {
    /// Judged with the source's gate first, as a judging of its own between
    pub gated: bool,
    /// First in line: the judging in flight on the source is stopped.
    pub urgent: bool,
    /// The owner's words, on the record.
    pub reason: Option<String>,
}

/// One event of a session, as a task's active time reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEvent {
    /// Its id in the log.
    pub id: i64,
    /// When it was recorded.
    pub at_ms: i64,
    /// Its event name (`tool.started`, `screen.observed`, ...).
    pub name: String,
    /// The tool call's `tool_use_id` or the background job's `job_id`.
    pub key: Option<String>,
}

/// A landing held by [`PostgresStore::landing_hold`] or
pub struct LandingHold<'store> {
    store: &'store PostgresStore,
}

impl std::fmt::Debug for LandingHold<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LandingHold")
    }
}

impl Drop for LandingHold<'_> {
    fn drop(&mut self) {
        let _ = self.store.execute("select spawn_landing_release()", &[]);
    }
}

impl PostgresStore {
    pg_methods! {
        /// Add a mission; returns its id.
        pub fn mission_add(&self, text: &str, sources: &Value, origin: &str) -> Result<i64, StoreError> {
            query_scalar("select spawn_mission_add($1, $2, $3)", &masked(text), sources, &origin)
        }
        /// Add and configure in one statement so a rejected resident leaves no orphan mission.
        pub fn mission_add_configured(&self, text: &str, sources: &Value, settings: &Value) -> Result<i64, StoreError> {
            query_scalar(
                "with added as materialized (select spawn_mission_add($1, $2, 'human') as id) \
                 select id, spawn_mission_reconfigure(id, $3) from added",
                &masked(text), sources, settings
            )
        }
        /// Close a mission as `done` or `dropped`.
        pub fn mission_close(&self, mission: i64, state: &str, summary: &str) -> Result<(), StoreError> {
            exec_void("select spawn_mission_close($1, $2, $3)", &mission, &state, &masked(summary))
        }
        /// Configure a mission's gate, acceptance mode, budget, objectives, and node labels.
        pub fn mission_configure(&self, mission: i64, gate: Option<&str>, accept: &str, budget: Option<&Value>, objectives: Option<&Value>, node_labels: &[String]) -> Result<(), StoreError> {
            exec_void("select spawn_mission_configure($1, $2, $3, $4, $5, $6)", &mission, &gate, &accept, &budget, &objectives, &node_labels)
        }
        /// Reconfigure only the named mission settings.
        pub fn mission_reconfigure(&self, mission: i64, change: &Value) -> Result<Value, StoreError> {
            query_json("select spawn_mission_reconfigure($1, $2)", &mission, change)
        }
        /// An objective mission's task outcomes, oldest first.
        pub fn objective_outcomes(&self, mission: i64) -> Result<Value, StoreError> { query_json(OBJECTIVE_OUTCOMES, &mission) }
        /// Objective task outcomes for `mission_ids`, keyed by `mission_id::text`.
        pub fn objective_outcomes_for(&self, mission_ids: &[i64]) -> Result<Value, StoreError> {
            query_json(OBJECTIVE_OUTCOMES_FOR, &mission_ids)
        }
        /// Objective yields not told to the supervisor yet.
        pub fn objective_yields(&self) -> Result<Value, StoreError> { query_json(OBJECTIVE_YIELDS) }
        /// Objectives solved on base not told to the supervisor yet.
        pub fn objective_solved_news(&self) -> Result<Value, StoreError> { query_json(OBJECTIVE_SOLVED_NEWS) }
        /// An objective mission's landed tasks, newest first.
        pub fn objective_landings(&self, mission: i64) -> Result<Value, StoreError> { query_json(OBJECTIVE_LANDINGS, &mission) }
        /// Retire an objective via `spawn_objective_retire`.
        pub fn objective_retire(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_objective_retire($1)", &crate::control_mask::masked(record))
        }
        /// Gate verdicts on one objective's tasks, newest first.
        pub fn objective_history(&self, mission: i64, objective: i32, limit: i64) -> Result<Value, StoreError> {
            query_json(OBJECTIVE_HISTORY, &mission, &objective, &limit)
        }
        /// Earlier non-landed tasks of one objective with prior work.
        pub fn objective_prior_work(&self, mission: i64, objective: i32, limit: i64) -> Result<Value, StoreError> {
            query_json(OBJECTIVE_PRIOR_WORK, &mission, &objective, &limit)
        }
        /// Predecessor work an ephemeral objective task forks from, or null.
        pub fn objective_fork(&self, task: i64) -> Result<Value, StoreError> { query_json(OBJECTIVE_FORK, &task) }
        /// Take the integrator's advisory lock.
        pub fn integrator_try_lock(&self) -> Result<bool, StoreError> {
            query_scalar("select pg_try_advisory_lock($1, hashtext(current_schema())) as held", &INTEGRATOR_LOCK_KEY)
        }
        /// This connection's server pid (`pg_backend_pid()`).
        pub fn backend_pid(&self) -> Result<i32, StoreError> { query_scalar("select pg_backend_pid()") }
        /// Current integrator lock holder, or `None` when free.
        pub fn integrator_lock_holder(&self) -> Result<Option<Value>, StoreError> {
            query_opt_json(INTEGRATOR_LOCK_HOLDER, &INTEGRATOR_LOCK_KEY)
        }
        /// Whether this connection holds the integrator's lock.
        pub fn integrator_holds_lock(&self) -> Result<bool, StoreError> {
            query_scalar(INTEGRATOR_HOLDS_LOCK, &INTEGRATOR_LOCK_KEY)
        }
        /// Resume a paused or halted mission.
        pub fn mission_resume(&self, mission: i64) -> Result<(), StoreError> { exec_void("select spawn_mission_resume($1)", &mission) }
        /// Pause a mission (`mission.paused`).
        pub fn mission_pause(&self, mission: i64, reason: Option<&str>) -> Result<i64, StoreError> {
            query_scalar("select spawn_mission_pause($1, $2)", &mission, &masked_reason(reason, REASON_CHARS, true))
        }
        /// Record that the owner moved `source`'s main from `from` to `to`.
        pub fn source_moved(&self, source: &str, from: &str, to: &str) -> Result<i32, StoreError> {
            query_scalar("select spawn_source_moved($1, $2, $3)", &source, &from, &to)
        }
        /// Request an owner landing of `commit` on `source`.
        pub fn source_push_request(&self, source: &str, commit: &str, reference: &str, how: &PushRequest) -> Result<i64, StoreError> {
            query_scalar("select spawn_source_push_request($1, $2, $3, $4, $5, $6)", &source, &commit, &reference, &how.gated, &how.urgent, &masked_reason(how.reason.as_deref(), PUSH_REASON_CHARS, true))
        }
        /// Owner landing requests on `source`, newest first.
        pub fn source_pushes(&self, source: &str, commit: Option<&str>, limit: i64) -> Result<Value, StoreError> {
            query_json(SOURCE_PUSHES, &source, &commit, &limit)
        }
        /// Pending owner landing requests, oldest first.
        pub fn source_pushes_pending(&self) -> Result<Value, StoreError> { query_json(SOURCE_PUSHES_PENDING) }
        /// Outcome of owner landing request `request`, or `None` while pending.
        pub fn source_push_outcome(&self, request: i64) -> Result<Option<Value>, StoreError> {
            query_opt_json(SOURCE_PUSH_OUTCOME, &request)
        }
        /// Last `source.push_no_verdict` reason for `request`.
        pub fn source_push_last_no_verdict(&self, request: i64) -> Result<Option<String>, StoreError> {
            query_opt_nullable(SOURCE_PUSH_LAST_NO_VERDICT, &request)
        }
        /// Record an owner's hold on `source` at `main`.
        pub fn source_hold(&self, source: &str, main: &str, bound_s: i32, reason: Option<&str>) -> Result<Value, StoreError> {
            query_json("select spawn_source_hold($1, $2, $3, $4)", &source, &main, &bound_s, &masked_reason(reason, REASON_CHARS, true))
        }
        /// Release the active hold on `source`, if any.
        pub fn source_release(&self, source: &str) -> Result<Value, StoreError> {
            query_json("select spawn_source_release($1)", &source)
        }
        /// Active hold event id on `source`, if any.
        pub fn active_hold(&self, source: &str) -> Result<Option<i64>, StoreError> {
            query_opt_scalar("select hold from mission_source_holds where source = $1", &source)
        }
        /// Missions with a gate and their actionable tasks.
        pub fn gated_missions(&self) -> Result<Value, StoreError> { query_json(GATED) }
        /// All open `mission_source_reds` episodes for `source`.
        pub fn source_reds_for_source(&self, source: &str) -> Result<Value, StoreError> { query_json(SOURCE_REDS_FOR_SOURCE, &source) }
        /// Unnotified or still-held `no_room` gate escalations.
        pub fn gate_room_escalations(&self) -> Result<Value, StoreError> { query_json(GATE_ROOM_ESCALATIONS) }
        /// Unnotified `host_fault` gate escalations.
        pub fn gate_host_fault_escalations(&self) -> Result<Value, StoreError> { query_json(GATE_HOST_FAULT_ESCALATIONS) }
        /// Unnotified `base_disagrees` alerts.
        pub fn gate_base_disagrees_alerts(&self) -> Result<Value, StoreError> { query_json(GATE_BASE_DISAGREES_ALERTS) }
        /// Unnotified main-red/green transitions.
        pub fn main_red_news(&self) -> Result<Value, StoreError> { query_json(MAIN_RED_NEWS) }
        /// Unnotified source-away/back transitions.
        pub fn source_away_news(&self) -> Result<Value, StoreError> { query_json(SOURCE_AWAY_NEWS) }
        /// Unnotified chain over-budget escalations.
        pub fn over_budget_escalations(&self) -> Result<Value, StoreError> { query_json(OVER_BUDGET_ESCALATIONS) }
        /// Unnotified integrator drain expiries.
        pub fn drain_expiries(&self) -> Result<Value, StoreError> { query_json(DRAIN_EXPIRIES) }
        /// Unnotified `source.hold_expired` records.
        pub fn hold_expiries(&self) -> Result<Value, StoreError> { query_json(HOLD_EXPIRIES) }
        /// Every active owner's hold with waiting tasks and db clock.
        pub fn source_holds(&self) -> Result<Value, StoreError> { query_json(SOURCE_HOLDS) }
        /// Milliseconds the fleet was alive between `from_id` and `to_id`, gaps capped at `gap_ms`.
        pub fn fleet_alive_ms(&self, from_id: i64, to_id: i64, gap_ms: i64) -> Result<i64, StoreError> {
            query_scalar(FLEET_ALIVE, &from_id, &to_id, &gap_ms)
        }
        /// When `task` went over budget, or `None`.
        pub fn overrun_at(&self, task: i64) -> Result<Option<i64>, StoreError> {
            query_opt_scalar(OVERRUN_AT, &task.to_string())
        }
        /// An agent's latest checkpoint and timestamp, or `None`.
        pub fn checkpoint_at(&self, agent: &str) -> Result<Option<Value>, StoreError> { query_opt_json(CHECKPOINT_AT, &agent) }
        /// Commit of an agent's latest `artifact.committed` event.
        pub fn latest_checkpoint(&self, agent: &str) -> Result<Option<String>, StoreError> { query_opt_nullable(LATEST_CHECKPOINT, &agent) }
        /// Steal a queued task to another idle resident in the same pool.
        pub fn task_steal(&self, task: i64, to: &str, by: &str, reason: Option<&str>) -> Result<Value, StoreError> {
            query_json("select spawn_task_steal($1, $2, $3, $4)", &task, &to, &by, &reason.map(masked))
        }
        /// Accept a report or send a task back for revision.
        pub fn task_review(&self, task: i64, accept: bool, note: &str, revision: Option<i32>) -> Result<(), StoreError> {
            exec_void("select spawn_task_review($1, $2, $3, $4)", &task, &accept, &masked(note), &revision)
        }
        /// Record an attributed review verdict bound to handoff digest and optional signature.
        pub fn task_review_attributed(&self, task: i64, accept: bool, note: &str, revision: Option<i32>, attribution: ReviewAttribution<'_>) -> Result<(), StoreError> {
            exec_void("select spawn_task_review($1, $2, $3, $4, $5, $6, $7)", &task, &accept, &masked(note), &revision, &attribution.by, &attribution.handoff_digest, &attribution.attestation_signature)
        }
        /// Cancel a task still in flight.
        pub fn task_cancel(&self, task: i64) -> Result<(), StoreError> { exec_void("select spawn_task_cancel($1)", &task) }
        /// Abort a task currently in `landing`.
        pub fn task_abort_landing(&self, task_id: i64, reason: Option<&str>) -> Result<(), StoreError> {
            exec_void("select spawn_task_abort_landing($1, $2)", &task_id, &reason.map(masked))
        }
        /// Re-issue a spent delivery task atomically.
        pub fn task_reissue(&self, task: i64, attempts: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_task_reissue($1, $2)", &task, &masked_strings(attempts))
        }
        /// Restart/reassign replacement links for `session`.
        pub fn session_links(&self, session: &str) -> Result<Value, StoreError> { query_json(SESSION_LINKS, &session) }
        /// Restart a delivered task's worker.
        pub fn task_restart(&self, task: i64, reason: Option<&str>) -> Result<Value, StoreError> {
            query_json("select spawn_task_restart($1, $2)", &task, &masked_reason(reason, RESTART_REASON_BYTES, false))
        }
        /// Reassign a delivered task to a fresh worker.
        pub fn task_reassign(&self, task: i64, reason: Option<&str>) -> Result<Value, StoreError> {
            query_json("select spawn_task_reassign($1, $2)", &task, &masked_reason(reason, RESTART_REASON_BYTES, false))
        }
        /// Propose a resident in an optional pool.
        pub fn resident_propose_in(&self, name: &str, charter: &str, pool: Option<&str>) -> Result<(), StoreError> {
            exec_void("select spawn_resident_propose($1, $2, $3)", &name, &masked(charter), &pool)
        }
        /// Full resident roster.
        pub fn resident_roster(&self) -> Result<Value, StoreError> { query_json(RESIDENT_ROSTER) }
        /// Home board mission facts (`{open_tasks, remote_residents}`).
        pub fn home_mission_facts(&self) -> Result<Value, StoreError> { query_json(HOME_MISSION_FACTS) }
        /// Approve a proposed resident.
        pub fn resident_approve(&self, name: &str) -> Result<(), StoreError> { exec_void("select spawn_resident_approve($1)", &name) }
        /// Retire a resident.
        pub fn resident_retire(&self, name: &str) -> Result<(), StoreError> { exec_void("select spawn_resident_retire($1)", &name) }
        /// Missions with their tasks and the resident roster.
        pub fn mission_board(&self, limit: i64) -> Result<Value, StoreError> { query_json(MISSION_BOARD, &limit) }
        /// Missions board with truncated task review notes and reports for `?summary=1`.
        pub fn mission_board_summary(&self, limit: i64) -> Result<Value, StoreError> { query_json(MISSION_BOARD_SUMMARY, &limit) }
        /// Lightweight `{missions: [{id, sources}]}` header rows for per-mission grading metadata.
        pub fn mission_summary_meta(&self, limit: i64) -> Result<Value, StoreError> { query_json(MISSION_SUMMARY_META, &limit) }
        /// Open/active unpaused halted missions within the latest `limit` rows (for approvals).
        pub fn halted_missions(&self, limit: i64) -> Result<Value, StoreError> { query_json(HALTED_MISSIONS, &limit) }
        /// One mission with its tasks by id.
        pub fn mission_by_id(&self, id: i64) -> Result<Option<Value>, StoreError> { query_opt_json(MISSION_BY_ID, &id) }
        /// Live loop-health facts for one mission by id.
        pub fn mission_loop_health(&self, id: i64) -> Result<Option<Value>, StoreError> { query_opt_json(MISSION_LOOP_HEALTH, &id) }
        /// Dashboard label facts.
        pub fn label_facts(&self) -> Result<Value, StoreError> { query_json(LABEL_FACTS) }
        /// Label facts for specific tasks and missions.
        pub fn label_facts_of(&self, tasks: &[i64], missions: &[i64]) -> Result<Value, StoreError> {
            query_json(TASK_LABEL_FACTS, &tasks, &missions)
        }
        /// Control-stream stages of a task, oldest first.
        pub fn task_stages(&self, task: i64) -> Result<Value, StoreError> { query_json("select spawn_task_stages($1)", &task) }
        /// Last gate verdict per task.
        pub fn last_gates(&self) -> Result<Value, StoreError> { query_json(LAST_GATES) }
        /// Open objective missions with their backlog directory.
        pub fn objective_backlogs(&self) -> Result<Value, StoreError> { query_json(OBJECTIVE_BACKLOGS) }
        /// Open objective missions for the RSI page.
        pub fn objective_missions(&self) -> Result<Value, StoreError> { query_json(OBJECTIVE_MISSIONS) }
        /// Lightweight `(id, text, objectives)` headers for open objective missions.
        pub fn objective_mission_headers(&self) -> Result<Value, StoreError> { query_json(OBJECTIVE_MISSION_HEADERS) }
        /// Open missions with objectives or a source, optionally filtered to one mission id.
        pub fn feature_missions_for(&self, mission: Option<i64>) -> Result<Value, StoreError> { query_json(FEATURE_MISSIONS_FOR, &mission) }
        /// Open missions with objectives or a source.
        pub fn feature_missions(&self) -> Result<Value, StoreError> { query_json(FEATURE_MISSIONS_FOR, &None::<i64>) }
        /// Extra source-sharing sibling missions excluding `exclude_ids`.
        pub fn source_missions(&self, sources: &[&str], exclude_ids: &[i64]) -> Result<Value, StoreError> {
            query_json(SOURCE_MISSIONS, &sources, &exclude_ids)
        }
        /// Recorded `source.moved` edges per source, oldest first.
        pub fn source_moved_transitions(&self, sources: &[&str]) -> Result<BTreeMap<String, Vec<SourceMovedEdge>>, StoreError> {
            query_decoded(SOURCE_MOVED_TRANSITIONS, &sources)
        }
        /// One task with brief, report, and gate verdicts.
        pub fn objective_task(&self, task: i64) -> Result<Option<Value>, StoreError> { query_scalar(OBJECTIVE_TASK, &task) }
        /// One task's full brief, report, and review note.
        pub fn task_texts(&self, task: i64) -> Result<Option<Value>, StoreError> { query_scalar(TASK_TEXTS, &task) }
        /// Tasks the dispatcher has to deliver, watch, or wind down.
        pub fn delivery_rows(&self) -> Result<Value, StoreError> { query_json(DELIVERY_TASKS) }
        /// Latest owner-landed commit on `source`, if any.
        pub fn source_owner_landed(&self, source: &str) -> Result<Option<String>, StoreError> { query_opt_nullable(SOURCE_OWNER_LANDED, &source) }
        /// Deploy-on-landing decision snapshot for `source`.
        pub fn main_landing(&self, source: &str, main: &str, deployed: Option<&str>) -> Result<Value, StoreError> {
            query_json(MAIN_LANDING, &source, &main, &deployed)
        }
        /// Record a `deploy.finished` control event.
        pub fn deploy_record(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_deploy_record($1)", &crate::control_mask::masked(record))
        }
        /// Facts the dispatcher measures stalls from.
        pub fn stall_facts(&self) -> Result<Value, StoreError> { query_json(STALL_FACTS) }
        /// All twelve dispatcher record feeds in one round trip.
        pub fn dispatch_records(&self) -> Result<Value, StoreError> { query_json(DISPATCH_RECORDS) }
        /// Delivery planner bundle in one round trip.
        pub fn work_bundle(&self) -> Result<Value, StoreError> { query_json(WORK_BUNDLE) }
        /// Record that a task's delivery command was submitted.
        pub fn task_delivered(&self, task: i64, command: i64) -> Result<(), StoreError> {
            exec_void("select spawn_task_delivered($1, $2)", &task, &command)
        }
        /// Store a delivered task's report without a checkpoint.
        pub fn task_reported(&self, task: i64, report: &str) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_reported($1, $2)", &task, &masked(report))
        }
        /// Store a delivered task's report with optional checkpoint commit.
        pub fn task_reported_with(&self, task: i64, report: &str, commit: Option<&str>) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_reported($1, $2, $3)", &task, &masked(report), &commit)
        }
        /// Whether an unfinished report digest was already recorded for `task`.
        pub fn report_unfinished_recorded(&self, task: i64, digest: &str) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_report_unfinished_recorded($1, $2)", &task, &digest)
        }
        /// Record that a delivered task's report was unfinished.
        pub fn task_report_unfinished(&self, task: i64, digest: &str, markers: &Value, note: &str, command: i64) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_report_unfinished($1, $2, $3, $4, $5)", &task, &digest, &masked_strings(markers), &masked(note), &command)
        }
        /// Record that forking a task's workspace failed.
        pub fn task_fork_failed(&self, task: i64, from: i64, commit: &str, error: &str) -> Result<Option<i64>, StoreError> {
            query_scalar("select spawn_task_fork_failed($1, $2, $3, $4)", &task, &from, &commit, &masked(error))
        }
        /// Count non-base `host_fault` gate verdicts for `task` at `(revision, base)`.
        pub fn task_host_faults(&self, task: i64, revision: i64, base: &str) -> Result<i64, StoreError> {
            query_scalar(TASK_HOST_FAULTS, &task.to_string(), &revision.to_string(), &base)
        }
        /// Checkpoint commit named by a task's latest `task.reported`.
        pub fn reported_commit(&self, task: i64) -> Result<Option<String>, StoreError> {
            query_opt_nullable(REPORTED_COMMIT, &task.to_string())
        }
    }

    /// Assign an objective mission's next task to its resident.
    pub fn objective_assign(
        &self,
        mission: i64,
        objective: i32,
        scenario: Option<&str>,
        brief: &str,
    ) -> Result<i64, StoreError> {
        self.objective_assign_as(&crate::ObjectiveAssignment {
            mission,
            objective,
            scenario,
            brief,
            continues: None,
            model: "default",
            difficulty: 2,
            preset: None,
            classification: None,
        })
    }

    /// Name this connection and take the integrator's advisory lock.
    pub fn integrator_lock(&self, name: &str) -> Result<bool, StoreError> {
        self.exec_void("select set_config('application_name', $1, false)", &[&name])?;
        self.integrator_try_lock()
    }

    /// Hold `task`'s landing lock for compare-and-swap push.
    pub fn landing_hold(&self, task: i64) -> Result<Option<LandingHold<'_>>, StoreError> {
        let held: bool = self.query_scalar("select spawn_landing_hold($1)", &[&task])?;
        Ok(held.then_some(LandingHold { store: self }))
    }

    /// Hold the landing lock for an owner push.
    pub fn source_push_hold(&self) -> Result<LandingHold<'_>, StoreError> {
        self.exec_void("select spawn_source_push_hold()", &[])?;
        Ok(LandingHold { store: self })
    }

    /// Record an integrator control event; errors if already recorded.
    pub fn integrator_record(&self, record: &Value) -> Result<i64, StoreError> {
        let record = crate::control_mask::masked(record);
        self.query_scalar::<Option<i64>>("select spawn_integrator_record($1)", &[&record])?
            .ok_or_else(|| StoreError::Rejected(format!("already recorded: {record}")))
    }

    /// Hold the landing lock for an owner's hold on `source`.
    pub fn source_hold_lock(&self, source: &str) -> Result<LandingHold<'_>, StoreError> {
        self.exec_void("select spawn_source_hold_lock($1)", &[&source])?;
        Ok(LandingHold { store: self })
    }

    /// Record that `task`'s landing waits behind `hold` on `source`.
    pub fn task_held(&self, task: i64, hold: i64, source: &str) -> Result<Option<i64>, StoreError> {
        let record = crate::control_mask::masked(
            &json!({"type": "task.held", "id": task, "hold": hold, "source": source}),
        );
        self.query_scalar("select spawn_integrator_record($1)", &[&record])
    }

    /// Record that `hold` on `source` expired.
    pub fn hold_expired(&self, source: &str, hold: i64) -> Result<i64, StoreError> {
        self.integrator_record(
            &json!({"type": "source.hold_expired", "source": source, "hold": hold}),
        )
    }

    /// Session events recorded after `since_ms` in log order.
    pub fn session_activity(
        &self,
        session: &str,
        since_ms: i64,
    ) -> Result<Vec<ActivityEvent>, StoreError> {
        self.query_map(SESSION_ACTIVITY, &[&session, &since_ms], |row| {
            ActivityEvent {
                id: row.get(0),
                at_ms: row.get(1),
                name: row.get(2),
                key: row.get(3),
            }
        })
    }

    /// Assign a task on `model` refusing duplicate in-flight briefs.
    pub fn task_assign(
        &self,
        mission: i64,
        kind: &str,
        worker: &str,
        brief: &str,
        model: &str,
    ) -> Result<i64, StoreError> {
        self.task_assign_as(&crate::Assignment::new(mission, kind, worker, brief, model))
    }

    /// Release a parked task and return its parked metadata.
    pub fn task_release(&self, task: i64, by: &str, reason: &str) -> Result<Value, StoreError> {
        let record = crate::control_mask::masked(
            &json!({"type": "task.released", "id": task, "by": by, "reason": reason}),
        );
        self.in_tx(|tx| {
            tx.execute("select spawn_lock_migrate_shared()", &[])
                .map_err(|e| backend(&e))?;
            tx.execute(
                "select pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()))",
                &[],
            )
            .map_err(|e| backend(&e))?;
            tx.execute(
                "select pg_advisory_xact_lock(1399957402, spawn_mission_lock_key((select mission_id from mission_tasks where id = $1)))",
                &[&task as &(dyn postgres::types::ToSql + Sync)],
            )
            .map_err(|e| backend(&e))?;
            tx.execute(
                "select pg_advisory_xact_lock(1399957401, hashtext('session_control'))",
                &[],
            )
            .map_err(|e| backend(&e))?;
            Ok(tx
                .query_one(
                    "with parked as (
                         select gate_parked_pushed, gate_load_sensitive_scenarios
                           from mission_tasks where id = $1 for update)
                     select jsonb_build_object(
                              'task', $1::bigint, 'pushed', parked.gate_parked_pushed,
                              'scenarios', parked.gate_load_sensitive_scenarios,
                              'event', spawn_integrator_record($2))
                       from (select 1) one left join parked on true",
                    &[&task as &(dyn postgres::types::ToSql + Sync), &record],
                )
                .map_err(|e| backend(&e))?
                .get(0))
        })
    }

    /// Propose a resident without a pool.
    pub fn resident_propose(&self, name: &str, charter: &str) -> Result<(), StoreError> {
        self.resident_propose_in(name, charter, None)
    }

    /// Label facts for `tasks`.
    pub fn task_label_facts(&self, tasks: &[i64]) -> Result<Value, StoreError> {
        self.label_facts_of(tasks, &[])
    }

    /// Approved residents that have run before.
    pub fn residents_to_keep(&self) -> Result<Vec<ResidentToKeep>, StoreError> {
        self.query_map(RESIDENTS_TO_KEEP, &[], |row| ResidentToKeep {
            agent_id: row.get(0),
            session_id: row.get(1),
            charter: row.get(2),
            remote: row.get(3),
        })
    }

    /// Retired residents (`(agent_id, session_id)`).
    pub fn retired_residents(&self) -> Result<Vec<(String, String)>, StoreError> {
        self.query_map(RETIRED_RESIDENTS, &[], |row| (row.get(0), row.get(1)))
    }

    /// Source owned by an agent's workspace (`None` if unowned, `Some(None)` if scratch).
    pub fn agent_source(&self, agent: &str) -> Result<Option<Option<String>>, StoreError> {
        self.query_opt_scalar(AGENT_SOURCE, &[&agent])
    }

    /// Agents with an open task and their workspace source.
    pub fn publishing_agents(&self) -> Result<Vec<(String, Option<String>)>, StoreError> {
        self.query_map(PUBLISHING_AGENTS, &[], |row| (row.get(0), row.get(1)))
    }

    /// Submit a local delivery command fenced on `expected_remote_gen`.
    pub fn task_delivery_submit_fenced(
        &self,
        task: i64,
        principal: &spawn_core::id::Principal,
        submission: &spawn_core::command::Submission,
        expected_remote_gen: Option<i64>,
    ) -> Result<Option<spawn_core::id::CommandId>, StoreError> {
        let action = serde_json::to_value(&submission.action)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let id: Option<i64> = self.query_scalar(
            "select spawn_task_delivery_submit($1, $2, $3, $4, $5, $6, $7)",
            &[
                &task,
                &principal.as_str(),
                &submission.idempotency_key.as_str(),
                &submission.agent_id.as_str(),
                &submission.session_id.as_str(),
                &action,
                &expected_remote_gen,
            ],
        )?;
        Ok(id.map(|id| spawn_core::id::CommandId(id.unsigned_abs())))
    }

    /// Submit a non-delivery command to a local session under open-task mission locks.
    pub fn session_local_submit(
        &self,
        principal: &spawn_core::id::Principal,
        submission: &spawn_core::command::Submission,
    ) -> Result<Option<spawn_core::id::CommandId>, StoreError> {
        let action = serde_json::to_value(&submission.action)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let id: Option<i64> = self.query_scalar(
            "select spawn_session_local_submit($1, $2, $3, $4, $5)",
            &[
                &principal.as_str(),
                &submission.idempotency_key.as_str(),
                &submission.agent_id.as_str(),
                &submission.session_id.as_str(),
                &action,
            ],
        )?;
        Ok(id.map(|id| spawn_core::id::CommandId(id.unsigned_abs())))
    }
}

/// One approved resident kept by liveness and recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentToKeep {
    /// Its agent.
    pub agent_id: String,
    /// Its session.
    pub session_id: String,
    /// Its approved charter.
    pub charter: String,
    /// Whether an open mission places it remotely.
    pub remote: bool,
}

impl PostgresStore {
    /// Whether the underlying PostgreSQL connection has already closed (zero I/O).
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.lock().is_closed()
    }

    /// Read the typed `session_control` stream (`control.recorded` rows
    pub fn control_record_stream(&self, strict: bool) -> Result<ControlRecordStream, StoreError> {
        self.control_record_stream_after(strict, None)
    }

    /// [`Self::control_record_stream`] from a cursor: only the records whose
    pub fn control_record_stream_after(
        &self,
        strict: bool,
        after_seq: Option<i64>,
    ) -> Result<ControlRecordStream, StoreError> {
        let rows = self.query(CONTROL_RECORD_STREAM, &[&after_seq])?;
        let mut records = Vec::with_capacity(rows.len());
        let mut stats = StreamStats::default();
        for row in &rows {
            let seq: i64 = row.get(0);
            let at_ms: i64 = row.get(1);
            let raw: Option<Value> = row.get(2);
            if let Some(rec) = parse_control_record_row(strict, seq, raw, &mut stats)? {
                records.push((seq, at_ms, rec));
            }
        }
        let meta = stats.into_meta(records.len());
        Ok((records, meta))
    }

    pub(crate) fn fold_control_record_stream_after(
        &self,
        strict: bool,
        after_seq: Option<i64>,
        state: &mut ReplayState,
    ) -> Result<(usize, Value), StoreError> {
        self.fold_control_record_stream_batched(strict, after_seq, REPLAY_BATCH_LIMIT, state)
    }

    pub(crate) fn fold_control_record_stream_batched(
        &self,
        strict: bool,
        after_seq: Option<i64>,
        batch_limit: i64,
        state: &mut ReplayState,
    ) -> Result<(usize, Value), StoreError> {
        let limit = batch_limit.max(1);
        let limit_usize = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut cursor = after_seq;
        let mut parsed_rows: usize = 0;
        let mut stream_counts = StreamStats::default();
        loop {
            let rows = self.query(CONTROL_RECORD_STREAM_REPLAY, &[&cursor, &limit])?;
            let count = rows.len();
            if count == 0 {
                break;
            }
            for row in rows {
                let seq: i64 = row.get(0);
                let at_ms: i64 = row.get(1);
                let raw: Option<Value> = row.get(2);
                cursor = Some(seq);
                if let Some(rec) = parse_control_record_row(strict, seq, raw, &mut stream_counts)? {
                    state.apply(seq, at_ms, &rec);
                    parsed_rows += 1;
                }
            }
            if count < limit_usize {
                break;
            }
        }
        Ok((parsed_rows, stream_counts.into_meta(parsed_rows)))
    }

    /// Replay `session_control` into deterministic [`TaskEpisode`] projections
    pub fn replay_episodes(
        &self,
        mission_id: Option<i64>,
        strict: bool,
    ) -> Result<(Vec<TaskEpisode>, Value), StoreError> {
        let mut state = ReplayState::default();
        let (_, stream_meta) = self.fold_control_record_stream_after(strict, None, &mut state)?;
        Ok(episodes_summary(
            state.into_episodes(),
            mission_id,
            &stream_meta,
        ))
    }

    /// Compare replayed [`TaskEpisode`] projections against `mission_tasks` SQL
    pub fn compare_episode_parity(
        episodes: &[TaskEpisode],
        sql_rows: &[Value],
    ) -> (bool, Vec<Value>) {
        let ep_map: BTreeMap<i64, &TaskEpisode> =
            episodes.iter().map(|ep| (ep.task_id, ep)).collect();
        let sql_map: BTreeMap<i64, &Value> = sql_rows
            .iter()
            .filter_map(|row| row.get("id").and_then(Value::as_i64).map(|id| (id, row)))
            .collect();

        let all_ids: std::collections::BTreeSet<i64> =
            ep_map.keys().chain(sql_map.keys()).copied().collect();
        let mut drifts = Vec::new();

        for task_id in all_ids {
            match (ep_map.get(&task_id), sql_map.get(&task_id)) {
                (Some(ep), Some(sql)) => compare_task_fields(ep, sql, &mut drifts),
                (None, Some(sql)) => drifts.push(json!({
                    "task_id": task_id,
                    "mission_id": sql["mission_id"],
                    "field": "episode",
                    "replayed": Value::Null,
                    "sql": "present",
                })),
                (Some(ep), None) => drifts.push(json!({
                    "task_id": task_id,
                    "mission_id": ep.mission_id,
                    "field": "sql_row",
                    "replayed": "present",
                    "sql": Value::Null,
                })),
                (None, None) => {}
            }
        }
        (drifts.is_empty(), drifts)
    }

    /// Replay `session_control` into [`TaskEpisode`] projections and verify
    pub fn episode_parity_report(
        &self,
        mission_id: Option<i64>,
        strict: bool,
    ) -> Result<(Vec<TaskEpisode>, Value, bool, Vec<Value>), StoreError> {
        let (episodes, summary) = self.replay_episodes(mission_id, strict)?;
        let (parity_ok, drifts) = self.episode_parity(&episodes, mission_id)?;
        Ok((episodes, summary, parity_ok, drifts))
    }

    /// `(parity_ok, drifts)` of `episodes` against `mission_tasks`.
    pub fn episode_parity(
        &self,
        episodes: &[TaskEpisode],
        mission_id: Option<i64>,
    ) -> Result<(bool, Vec<Value>), StoreError> {
        let rows = self.query(EPISODE_PARITY_TASKS, &[&mission_id])?;
        let sql_rows: Vec<Value> = rows.iter().map(parity_sql_row).collect();
        Ok(Self::compare_episode_parity(episodes, &sql_rows))
    }
}

const REPLAY_BATCH_LIMIT: i64 = 500;

#[derive(Default)]
struct StreamStats {
    through_seq: Option<i64>,
    total_rows: u64,
    warnings: u64,
    unknown_variants: u64,
    parse_errors: u64,
    by_kind: BTreeMap<String, u64>,
}

impl StreamStats {
    fn into_meta(self, parsed_rows: usize) -> Value {
        json!({
            "through_seq": self.through_seq,
            "total_rows": self.total_rows,
            "parsed_rows": parsed_rows,
            "warnings": self.warnings,
            "unknown_variants": self.unknown_variants,
            "parse_errors": self.parse_errors,
            "by_kind": self.by_kind,
        })
    }
}

fn parse_control_record_row(
    strict: bool,
    seq: i64,
    raw: Option<Value>,
    stats: &mut StreamStats,
) -> Result<Option<ControlRecord>, StoreError> {
    stats.total_rows += 1;
    stats.through_seq = Some(seq);
    match (strict, raw) {
        (true, None) => Err(StoreError::Backend(format!(
            "control.recorded at seq {seq} is missing record payload"
        ))),
        (true, Some(val)) => ControlRecord::from_value_strict(&val)
            .map(Some)
            .map_err(|err| {
                StoreError::Backend(format!(
                    "strict control record parse failed at seq {seq}: {err}"
                ))
            }),
        (false, None) => {
            stats.warnings += 1;
            stats.parse_errors += 1;
            *stats.by_kind.entry("<null>".to_string()).or_default() += 1;
            Ok(None)
        }
        (false, Some(val)) => match ControlRecord::from_value_compat(&val) {
            Ok(CompatControlRecord::Known(rec)) => Ok(Some(*rec)),
            Ok(CompatControlRecord::Unknown { kind, .. }) => {
                stats.warnings += 1;
                stats.unknown_variants += 1;
                *stats.by_kind.entry(kind).or_default() += 1;
                Ok(None)
            }
            Err(_) => {
                stats.warnings += 1;
                stats.parse_errors += 1;
                let tag = val
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("<malformed>")
                    .to_string();
                *stats.by_kind.entry(tag).or_default() += 1;
                Ok(None)
            }
        },
    }
}

const CONTROL_RECORD_STREAM: &str = r"
select session_seq, recorded_at_ms, kind -> 'detail' -> 'record'
  from spawn_events
 where session_id = 'session_control'
   and event_name = 'control.recorded'
   and ($1::bigint is null or session_seq > $1)
 order by session_seq, id";

const CONTROL_RECORD_STREAM_REPLAY: &str = r"
select session_seq, recorded_at_ms,
       case
         when jsonb_typeof(kind -> 'detail' -> 'record') = 'object'
         then (kind -> 'detail' -> 'record') - 'log'
         else kind -> 'detail' -> 'record'
       end
  from spawn_events
 where session_id = 'session_control'
   and event_name = 'control.recorded'
   and ($1::bigint is null or session_seq > $1)
 order by session_seq, id
 limit $2";

const EPISODE_PARITY_TASKS: &str = r"
select id, mission_id, state, revisions, quality_rejections, difficulty,
       preset_id, first_preset_id, model, agent_id, session_id
  from mission_tasks
 where ($1::bigint is null or mission_id = $1)
 order by id";

pub(crate) fn episodes_summary(
    mut episodes: Vec<TaskEpisode>,
    mission_id: Option<i64>,
    stream_meta: &Value,
) -> (Vec<TaskEpisode>, Value) {
    if let Some(mid) = mission_id {
        episodes.retain(|ep| ep.mission_id == mid);
    }
    let summary = summarize_episodes(&episodes, stream_meta);
    (episodes, summary)
}

fn summarize_episodes(episodes: &[TaskEpisode], stream_meta: &Value) -> Value {
    let mut counts = [0_u64; 7];
    let (mut total_rework, mut total_reroutes, mut review_sync_points, mut gate_verdicts) =
        (0_u64, 0_u64, 0_u64, 0_u64);
    for ep in episodes {
        let idx = match ep.outcome {
            EpisodeOutcome::Landed => 0,
            EpisodeOutcome::Accepted => 1,
            EpisodeOutcome::Rejected => 2,
            EpisodeOutcome::Cancelled => 3,
            EpisodeOutcome::Aborted => 4,
            EpisodeOutcome::OverBudget => 5,
            EpisodeOutcome::InFlight => 6,
        };
        counts[idx] += 1;
        total_rework += u64::from(ep.rework);
        total_reroutes += u64::from(ep.reroutes);
        review_sync_points += u64::try_from(ep.review_sync_points.len()).unwrap_or(u64::MAX);
        gate_verdicts += u64::try_from(ep.gate_verdicts.len()).unwrap_or(u64::MAX);
    }
    json!({
        "total": episodes.len(), "landed": counts[0], "accepted": counts[1],
        "rejected": counts[2], "cancelled": counts[3], "aborted": counts[4],
        "over_budget": counts[5], "in_flight": counts[6],
        "total_rework": total_rework, "total_reroutes": total_reroutes,
        "review_sync_points": review_sync_points, "gate_verdicts": gate_verdicts,
        "warnings": stream_meta["warnings"].as_u64().unwrap_or(0),
        "warning_details": stream_meta,
    })
}

fn parity_sql_row(row: &postgres::Row) -> Value {
    json!({
        "id": row.get::<_, i64>(0),
        "mission_id": row.get::<_, i64>(1),
        "state": row.get::<_, String>(2),
        "revisions": row.get::<_, i32>(3),
        "quality_rejections": row.get::<_, i32>(4),
        "difficulty": row.get::<_, i16>(5),
        "preset_id": row.get::<_, Option<String>>(6),
        "first_preset_id": row.get::<_, Option<String>>(7),
        "model": row.get::<_, String>(8),
        "agent_id": row.get::<_, String>(9),
        "session_id": row.get::<_, String>(10),
    })
}

fn compare_task_fields(ep: &TaskEpisode, sql: &Value, drifts: &mut Vec<Value>) {
    let checks: [(&str, Value, &Value); 10] = [
        ("mission_id", json!(ep.mission_id), &sql["mission_id"]),
        ("state", json!(ep.state.as_str()), &sql["state"]),
        ("rework", json!(ep.rework), &sql["revisions"]),
        (
            "quality_rejections",
            json!(ep.quality_rejections),
            &sql["quality_rejections"],
        ),
        (
            "difficulty",
            json!(ep.difficulty.rank()),
            &sql["difficulty"],
        ),
        ("preset_id", json!(ep.preset_id), &sql["preset_id"]),
        (
            "first_preset_id",
            json!(ep.first_preset_id),
            &sql["first_preset_id"],
        ),
        ("model", json!(ep.model), &sql["model"]),
        ("agent_id", json!(ep.agent_id), &sql["agent_id"]),
        ("session_id", json!(ep.session_id), &sql["session_id"]),
    ];
    for (field, replayed, expected) in checks {
        if &replayed != expected {
            drifts.push(json!({
                "task_id": ep.task_id,
                "mission_id": ep.mission_id,
                "field": field,
                "replayed": replayed,
                "sql": expected,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use spawn_core::mission::TaskState;

    #[test]
    fn text_for_a_control_record_is_masked_within_its_limit() {
        use super::{masked, masked_strings};
        use crate::control_mask::masked_within;
        let token_owned = format!("{}_{}", "ghp", "171madeup0123456789abcdefghijklmnopq");
        let token = token_owned.as_str();
        let said = masked(&format!("curl -H 'Authorization: Bearer {token}'"));
        assert!(
            !said.contains(token) && said.contains("[redacted]"),
            "{said}"
        );
        assert_eq!(masked("no secret here"), "no secret here");

        let reason = format!("{} PWD=x", "é".repeat(494));
        assert_eq!(reason.chars().count(), 500);
        let kept = masked_within(&reason, 500, true);
        assert_eq!(kept.chars().count(), 500, "{kept}");
        assert!(!kept.contains("PWD=x"), "{kept}");

        let reason = format!("{} PWD=x", "é".repeat(997));
        assert_eq!(reason.len(), 2000);
        let kept = masked_within(&reason, 2000, false);
        assert!((1998..=2000).contains(&kept.len()) && !kept.contains("PWD=x"));
        assert_eq!(masked_within("PWD=x", 500, true), masked("PWD=x"));

        let over = format!("{} PWD=x", "r".repeat(600));
        assert_eq!(masked_within(&over, 500, true), masked(&over));
        assert!(masked_within(&over, 500, true).chars().count() > 500);

        let nested = masked_strings(&json!({"attempts": [
            {"command": 3, "error": format!("token {token}")}, "PGPASSWORD=hunter171"], "n": 2}));
        let text = nested.to_string();
        assert!(
            !text.contains(token) && !text.contains("hunter171"),
            "{text}"
        );
        assert_eq!(
            (&nested["n"], &nested["attempts"][0]["command"]),
            (&json!(2), &json!(3))
        );
    }

    #[test]
    fn the_gated_read_reads_the_commit_map_inlined() {
        let schema = crate::testing::TestSchema::new("gated_inlined");
        let plan = schema
            .store()
            .query_json(
                &format!("explain (verbose, costs off, format json) {}", super::GATED),
                &[],
            )
            .expect("explain")
            .to_string();
        assert!(!plan.contains("spawn_commit_now"), "{plan}");
        assert_eq!(
            plan.matches(r#""Relation Name":"spawn_commit_map""#)
                .count(),
            8,
            "{plan}"
        );
    }

    fn seed_live_size(schema: &crate::testing::TestSchema, store: &crate::PostgresStore) {
        let pairs: Vec<(String, Option<String>)> = (0..4840)
            .map(|i| {
                let new = (i % 10 != 0).then(|| format!("{:040x}", i + 1_000_000));
                (format!("{i:040x}"), new)
            })
            .collect();
        store.commit_map_load(&pairs).expect("the map");
        let mut client = schema_client(schema);
        client
            .batch_execute(
                "insert into mission_missions (text, origin, created_at_ms, updated_at_ms, gate, accept, baseline)
                   select 'm' || i, 'human', 0, 0, '/gate', 'gate', lpad(to_hex(i * 2), 40, '0')
                     from generate_series(1, 9) i;
                 insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, state,
                                            created_by, created_at_ms, updated_at_ms, base, candidate)
                   select 1 + i % 9, 'ephemeral', 'agent_worker_t' || i, 'session_worker_t' || i, 'b',
                          case when i <= 61 then 'delivered' else 'landed' end, 'human', 0, 0,
                          lpad(to_hex(i * 4), 40, '0'), lpad(to_hex(i * 4 + 9000), 40, '0')
                     from generate_series(1, 398) i;
                 update mission_tasks set gate_parked_pushed = base where id % 3 = 0;
                 update mission_tasks set gate_load_sensitive_pushed = base where id % 4 = 0;
                 update mission_missions set sources = jsonb_build_array('/data01/live-red-source') where id = 1;
                 insert into mission_source_reds (source, scenario, event, main, failures, since_ms, red_ms, tasks)
                 values ('/data01/live-red-source', 'check-tests.sh', 900001, lpad(to_hex(2), 40, '0'),
                         jsonb_build_array(jsonb_build_object('test', 'live t1', 'class', 'red')), 1000, 2000, jsonb_build_array(7)),
                        ('/data01/live-red-source', 'check-web.sh', 900002, lpad(to_hex(4), 40, '0'),
                         jsonb_build_array(jsonb_build_object('test', 'live t2', 'class', 'red')), 3000, 4000, jsonb_build_array(8));
                 insert into mission_source_red_probes (source, probed_ms, probed_candidates)
                 values ('/data01/live-red-source', 1500, '[]'::jsonb);
                 analyze mission_missions; analyze mission_tasks;",
            )
            .expect("seed");
        client
            .batch_execute("vacuum analyze spawn_commit_map;")
            .expect("vacuum");
    }

    fn strip_commit_laterals(mut sql: String, pairs: &[(&str, &str)]) -> String {
        for (col, alias) in [
            ("m.baseline", "mb"),
            ("r.main", "rmap"),
            ("pick.main", "rm"),
            ("r2.main", "amap"),
            ("k.base", "kb"),
            ("k.candidate", "kc"),
            ("k.gate_load_sensitive_pushed", "kl"),
            ("k.gate_parked_pushed", "kp"),
        ] {
            sql = sql.replace(
                &format!("cross join lateral spawn_commit_now_rows({col}) {alias}"),
                "",
            );
        }
        for &(from, to) in pairs {
            sql = sql.replace(from, to);
        }
        sql
    }

    fn gated_scalar_form() -> String {
        strip_commit_laterals(
            super::GATED.to_string(),
            &[
                ("mb.now", "spawn_commit_now(m.baseline)"),
                ("'base', kb.now", "'base', spawn_commit_now(k.base)"),
                (
                    "'candidate', kc.now",
                    "'candidate', spawn_commit_now(k.candidate)",
                ),
                (
                    "coalesce(rm.now, pick.main)",
                    "coalesce(spawn_commit_now(pick.main), pick.main)",
                ),
                ("rmap.now", "spawn_commit_now(r.main)"),
                ("amap.now", "spawn_commit_now(r2.main)"),
                (
                    "coalesce(kl.now, k.gate_load_sensitive_pushed)",
                    "coalesce(spawn_commit_now(k.gate_load_sensitive_pushed), k.gate_load_sensitive_pushed)",
                ),
                (
                    "coalesce(kp.now, k.gate_parked_pushed)",
                    "coalesce(spawn_commit_now(k.gate_parked_pushed), k.gate_parked_pushed)",
                ),
            ],
        )
    }

    fn gated_answer(store: &crate::PostgresStore, sql: &str) -> (String, String) {
        let answer = store
            .query_json(
                &format!("select coalesce(jsonb_agg(e - 'now_ms' order by (e ->> 'id')::bigint), '[]') from jsonb_array_elements(({sql})) e"),
                &[],
            )
            .expect("the gated read")
            .to_string();
        let md5 = store
            .query_one("select md5($1::text)", &[&answer])
            .expect("md5")
            .get(0);
        (answer, md5)
    }

    #[test]
    fn the_gated_read_answers_as_the_scalar_translation_does() {
        let schema = crate::testing::TestSchema::new("gated_same");
        let store = schema.store();
        seed_live_size(&schema, &store);
        let scalar = gated_scalar_form();
        assert!(!scalar.contains("spawn_commit_now_rows"), "{scalar}");
        let (lateral, lateral_md5) = gated_answer(&store, super::GATED);
        let (scalar, scalar_md5) = gated_answer(&store, &scalar);
        assert_eq!((&lateral, &lateral_md5), (&scalar, &scalar_md5));
        assert!(lateral.contains(&format!("{:040x}", 1_000_004)));
    }

    fn timed(store: &crate::PostgresStore, reads: &[(&str, String)]) -> Vec<f64> {
        let mut runs: Vec<Vec<f64>> = vec![Vec::new(); reads.len()];
        for _ in 0..9 {
            for (at, (_, sql)) in reads.iter().enumerate() {
                if let Ok(explained) = store.query_json(
                    &format!("explain (analyze, timing off, summary on, format json) {sql}"),
                    &[],
                ) {
                    runs[at].push(explained[0]["Execution Time"].as_f64().expect("a time"));
                }
            }
        }
        reads
            .iter()
            .zip(&mut runs)
            .map(|((name, _), times)| {
                if times.is_empty() {
                    println!("{name}: not on this build");
                    return f64::NAN;
                }
                times.sort_by(f64::total_cmp);
                println!(
                    "{name}: min {:.3} ms, median {:.3} ms, of {times:?}",
                    times[0], times[4]
                );
                times[0]
            })
            .collect()
    }

    #[test]
    #[ignore = "a timing: run by hand for the proof"]
    fn the_gated_read_at_live_size_takes_under_a_millisecond() {
        let schema = crate::testing::TestSchema::new("gated_timing");
        let store = schema.store();
        seed_live_size(&schema, &store);
        let read_open: usize = store
            .gated_missions()
            .expect("the gated read")
            .as_array()
            .expect("missions")
            .iter()
            .map(|m| m["tasks"].as_array().map_or(0, Vec::len))
            .sum();
        assert_eq!(read_open, 61);
        println!("gated answer md5 {}", gated_answer(&store, super::GATED).1);
        let plain = strip_commit_laterals(
            super::GATED.to_string(),
            &[
                ("mb.now as baseline", "m.baseline"),
                ("'base', kb.now", "'base', k.base"),
                ("'candidate', kc.now", "'candidate', k.candidate"),
                ("coalesce(rm.now, pick.main)", "pick.main"),
                ("coalesce(rmap.now, r.main)", "r.main"),
                ("coalesce(amap.now, r2.main)", "r2.main"),
                (
                    "coalesce(kl.now, k.gate_load_sensitive_pushed)",
                    "k.gate_load_sensitive_pushed",
                ),
                (
                    "coalesce(kp.now, k.gate_parked_pushed)",
                    "k.gate_parked_pushed",
                ),
            ],
        );
        assert!(!plain.contains("spawn_commit_now"), "{plain}");
        let open = "from mission_tasks k where k.state not in ('cancelled', 'landed')";
        let reads = [
            ("gated", super::GATED.to_string()),
            ("gated, commits as recorded", plain),
            ("open tasks, spawn_commit_now", format!("select spawn_commit_now(k.base), spawn_commit_now(k.candidate) {open}")),
            (
                "open tasks, spawn_commit_now_rows",
                "select b.now, c.now from mission_tasks k cross join lateral spawn_commit_now_rows(k.base) b cross join lateral spawn_commit_now_rows(k.candidate) c where k.state not in ('cancelled', 'landed')".to_string(),
            ),
            ("open tasks, as recorded", format!("select k.base, k.candidate {open}")),
        ];
        let least = timed(&store, &reads);
        assert!(least[0] - least[1] < 1.0, "{least:?}");
    }

    #[test]
    fn mission_by_id_finds_an_old_closed_mission_outside_the_board_window() {
        let schema = crate::testing::TestSchema::new("mission_by_id");
        let store = schema.store();
        let old = store
            .mission_add("old mission", &json!(["/tmp/old source.git"]), "human")
            .expect("old mission");
        let task = store
            .task_assign(old, "ephemeral", "old-worker", "old brief", "default")
            .expect("old task");
        store
            .mission_close(old, "done", "finished long ago")
            .expect("close");
        for n in 0..20 {
            store
                .mission_add(&format!("newer {n}"), &json!([]), "human")
                .expect("newer");
        }
        let board = store.mission_board(20).expect("board");
        assert!(
            board["missions"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|m| m["id"] != old)
        );
        let found = store
            .mission_by_id(old)
            .expect("direct read")
            .expect("old mission");
        assert_eq!(
            (
                &found["id"],
                &found["text"],
                &found["state"],
                &found["sources"]
            ),
            (
                &json!(old),
                &json!("old mission"),
                &json!("done"),
                &json!(["/tmp/old source.git"])
            )
        );
        for field in [
            "gate",
            "accept",
            "baseline",
            "objectives",
            "hold",
            "halt",
            "paused",
        ] {
            assert!(found.get(field).is_some(), "missing {field}: {found}");
        }
        assert_eq!(
            (&found["tasks"][0]["id"], &found["tasks"][0]["state"]),
            (&json!(task), &json!("cancelled"))
        );
        for field in [
            "kind",
            "agent_id",
            "session_id",
            "revisions",
            "candidate",
            "objective",
            "stages",
        ] {
            assert!(
                found["tasks"][0].get(field).is_some(),
                "missing task {field}"
            );
        }
        assert_eq!(store.mission_by_id(i64::MAX).expect("unknown"), None);
    }

    fn constrained_task_states() -> Vec<String> {
        crate::SCHEMA
            .split_once("create table if not exists mission_tasks (")
            .expect("mission_tasks")
            .1
            .split_once("check (state in (")
            .expect("check")
            .1
            .split_once(')')
            .expect("closed")
            .0
            .split(',')
            .map(|v| v.trim().trim_matches('\'').to_string())
            .collect()
    }

    #[test]
    fn task_states_match_the_schema_check_constraint() {
        let schema = constrained_task_states();
        let rust: Vec<&str> = TaskState::ALL.iter().map(|state| state.as_str()).collect();
        assert_eq!(schema, rust);
        for value in &schema {
            assert!(value.parse::<TaskState>().is_ok(), "{value} parses");
        }
    }

    fn schema_client(schema: &crate::testing::TestSchema) -> postgres::Client {
        let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).expect("connect");
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("set search_path");
        client
    }

    fn insert_control(
        client: &mut postgres::Client,
        seq: &mut i64,
        at_ms: i64,
        record: &Value,
    ) -> i64 {
        *seq += 1;
        client
            .query_one(
                "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms) \
                 values ('agent_control', 'session_control', 'host', $1, $2, $3) returning id",
                &[&json!({"name": "control.recorded", "detail": { "record": record }}), seq, &at_ms],
            )
            .expect("insert control event")
            .get(0)
    }

    fn insert_supervisor_command(
        client: &mut postgres::Client,
        key: &str,
        succeeded: bool,
        tags: &Value,
    ) {
        client
            .execute(
                "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms) \
                 values ('spawn-dispatch', $1, 'agent_supervisor', 'session_supervisor', $2, 'finished', $3, 1000)",
                &[&key, &json!({ "type": "input", "tags": tags }), &succeeded],
            )
            .expect("insert supervisor command");
    }

    fn insert_mission(
        client: &mut postgres::Client,
        text: &str,
        state: &str,
        objectives: Option<&Value>,
    ) -> i64 {
        client
            .query_one(
                "insert into mission_missions (text, origin, state, objectives, created_at_ms, updated_at_ms) \
                 values ($1, 'human', $2, $3, 1000, 1000) returning id",
                &[&text, &state, &objectives],
            )
            .expect("insert mission")
            .get(0)
    }

    fn insert_task(
        client: &mut postgres::Client,
        mission_id: i64,
        kind: &str,
        agent: &str,
        session: &str,
        state: &str,
        objective: Option<i32>,
    ) -> i64 {
        client
            .query_one(
                "insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, state, objective, created_by, created_at_ms, updated_at_ms) \
                 values ($1, $2, $3, $4, 'brief', $5, $6, 'human', 1000, 1000) returning id",
                &[&mission_id, &kind, &agent, &session, &state, &objective],
            )
            .expect("insert task")
            .get(0)
    }

    fn assert_dispatch_records_parity(
        store: &crate::PostgresStore,
        bundled: &Value,
        require_non_empty: bool,
    ) {
        for (key, individual) in [
            ("gate_room_escalations", store.gate_room_escalations()),
            (
                "gate_host_fault_escalations",
                store.gate_host_fault_escalations(),
            ),
            (
                "gate_base_disagrees_alerts",
                store.gate_base_disagrees_alerts(),
            ),
            ("main_red_news", store.main_red_news()),
            ("source_away_news", store.source_away_news()),
            ("over_budget_escalations", store.over_budget_escalations()),
            ("objective_yields", store.objective_yields()),
            ("objective_solved_news", store.objective_solved_news()),
            ("objective_backlogs", store.objective_backlogs()),
            ("hold_expiries", store.hold_expiries()),
            ("drain_expiries", store.drain_expiries()),
            ("model_finals", store.model_finals()),
        ] {
            let expected = individual.expect(key);
            if require_non_empty {
                assert!(
                    !expected.as_array().expect("array").is_empty(),
                    "empty {key}"
                );
            }
            assert_eq!(bundled[key], expected, "parity {key}");
        }
    }

    fn seed_controls(
        client: &mut postgres::Client,
        seq: &mut i64,
        tags: &mut Vec<String>,
        items: &[(i64, Value, Option<&str>)],
    ) {
        for (at_ms, record, prefix) in items {
            let ev_id = insert_control(client, seq, *at_ms, record);
            if let Some(p) = prefix {
                tags.push(format!("{p}{ev_id}"));
            }
        }
    }

    fn seed_dispatch_host_controls(
        client: &mut postgres::Client,
        seq: &mut i64,
        tags: &mut Vec<String>,
        tid: &str,
    ) {
        let items = [
            (
                1002,
                json!({"type":"task.gated","id":tid,"verdict":"host_fault","escalate":true,"log":"drop-me"}),
                None,
            ),
            (
                1003,
                json!({"type":"task.gated","id":tid,"verdict":"host_fault","escalate":true,"log":"drop-me"}),
                Some("host gate-host-fault-"),
            ),
            (
                1004,
                json!({"type":"task.gated","id":tid,"verdict":"host_fault","evidence":"base_disagrees","alert":true,"log":"drop-me"}),
                None,
            ),
            (
                1005,
                json!({"type":"task.gated","id":tid,"verdict":"host_fault","evidence":"base_disagrees","alert":true}),
                Some("host gate-base-disagrees-"),
            ),
            (
                1006,
                json!({"type":"source.main_red","source":"/repo","alert":true}),
                None,
            ),
            (
                1007,
                json!({"type":"source.main_red","source":"/repo","alert":true}),
                Some("host main-red-"),
            ),
            (
                1008,
                json!({"type":"source.main_green","source":"/repo"}),
                Some("host main-green-"),
            ),
            (
                1009,
                json!({"type":"alert.fired","kind":"source_away","source":"/repo"}),
                None,
            ),
            (
                1010,
                json!({"type":"alert.cleared","kind":"source_away","source":"/repo"}),
                Some("host source-back-"),
            ),
            (
                1011,
                json!({"type":"task.over_budget","id":tid,"chain":true}),
                None,
            ),
            (
                1012,
                json!({"type":"task.over_budget","id":tid,"chain":true}),
                Some("host over-budget-"),
            ),
        ];
        seed_controls(client, seq, tags, &items);
    }

    fn seed_dispatch_records_fixture(client: &mut postgres::Client) -> (i64, i64) {
        let m_open = insert_mission(
            client,
            "open obj",
            "open",
            Some(&json!({"backlog": "backlog/core"})),
        );
        let _ = insert_mission(
            client,
            "done obj",
            "done",
            Some(&json!({"backlog": "backlog/closed"})),
        );
        let t_room = insert_task(
            client,
            m_open,
            "ephemeral",
            "agent_worker_1",
            "session_worker_1",
            "reported",
            None,
        );
        let yield_keep = insert_task(
            client,
            m_open,
            "ephemeral",
            "agent_worker_2",
            "session_worker_2",
            "cancelled",
            Some(101),
        );
        let yield_told = insert_task(
            client,
            m_open,
            "ephemeral",
            "agent_worker_3",
            "session_worker_3",
            "cancelled",
            Some(102),
        );
        let (mut seq, mut tags, tid) = (0i64, Vec::new(), t_room.to_string());
        let room_ev = json!({"type":"task.gated","id":tid,"verdict":"no_room","escalate":true});
        let room_keep = insert_control(client, &mut seq, 1000, &room_ev);
        let room_gone = insert_control(client, &mut seq, 1001, &room_ev);
        let room_holds = insert_control(client, &mut seq, 2000, &room_ev);
        client
            .execute(
                "update mission_missions set gate_room_escalated = true, gate_room_task = $1, gate_room_since_ms = 2000 where id = $2",
                &[&t_room, &m_open],
            )
            .expect("set gate_room hold");
        tags.extend([
            format!("host gate-room-{room_gone}"),
            format!("host gate-room-{room_holds}"),
        ]);
        let held_id = insert_control(
            client,
            &mut seq,
            1017,
            &json!({"type":"source.held","source":"/repo","reason":"manual","bound_s":600,"main":"deadbeef"}),
        );
        seed_dispatch_host_controls(client, &mut seq, &mut tags, &tid);
        seed_dispatch_mission_controls(
            client,
            &mut seq,
            &mut tags,
            [m_open, t_room, yield_keep, yield_told, held_id],
        );
        tags.push("session_worker_mf2 model-exec_mf2".to_string());
        insert_supervisor_command(
            client,
            "told-failed",
            false,
            &json!([format!("host gate-room-{room_keep}")]),
        );
        insert_supervisor_command(client, "told-scalar", true, &json!("not-an-array"));
        insert_supervisor_command(client, "told-ok", true, &json!(tags));
        (room_gone, room_holds)
    }

    fn seed_dispatch_mission_controls(
        client: &mut postgres::Client,
        seq: &mut i64,
        tags: &mut Vec<String>,
        [m_open, t_room, yield_keep, yield_told, held_id]: [i64; 5],
    ) {
        let tid = t_room.to_string();
        let items = [
            (
                1013,
                json!({"type":"task.cancelled","id":yield_keep.to_string(),"yielded":true,"objective":101,"failures":3,"limit":3,"reason":"budget"}),
                None,
            ),
            (
                1014,
                json!({"type":"task.cancelled","id":yield_told.to_string(),"yielded":true,"objective":102,"failures":3,"limit":3,"reason":"budget"}),
                Some("missions objective-yielded-"),
            ),
            (
                1015,
                json!({"type":"objective.solved","id":m_open,"objective":7,"task":t_room,"scenario":"s.sh","base":"abc","log":"noisy"}),
                None,
            ),
            (
                1016,
                json!({"type":"objective.solved","id":m_open,"objective":8,"task":t_room,"scenario":"s2.sh","base":"def"}),
                Some("missions objective-solved-"),
            ),
            (
                1018,
                json!({"type":"source.hold_expired","source":"/repo","hold":held_id,"expires_ms":5000,"waiting":[tid]}),
                None,
            ),
            (
                1019,
                json!({"type":"source.hold_expired","source":"/repo","hold":held_id,"expires_ms":6000,"waiting":[tid]}),
                Some("missions source-hold-expired-"),
            ),
            (
                1020,
                json!({"type":"integrator.drain_expired","reason":"timeout"}),
                None,
            ),
            (
                1021,
                json!({"type":"integrator.drain_expired","reason":"timeout2"}),
                Some("host integrator-drain-expired-"),
            ),
            (
                1022,
                json!({"type":"execution.interrupted","session_id":"session_worker_mf1","agent_id":"agent_worker_mf1","execution_id":"exec_mf1","path":"final","cause":"model_error","evidence":{"status":400,"error":"bad","text":"err","retries":1}}),
                None,
            ),
            (
                1023,
                json!({"type":"execution.interrupted","session_id":"session_worker_mf2","agent_id":"agent_worker_mf2","execution_id":"exec_mf2","path":"final","cause":"model_unavailable","evidence":{"status":503,"error":"down","text":"retry","retries":3}}),
                None,
            ),
        ];
        seed_controls(client, seq, tags, &items);
    }

    #[test]
    fn dispatch_records_matches_all_twelve_individual_queries_and_told_suppression() {
        let schema = crate::testing::TestSchema::new("dispatch_records_eq");
        let store = schema.store();
        let empty = store.dispatch_records().expect("empty dispatch_records");
        assert_eq!(empty.as_object().expect("object").len(), 12);
        assert_dispatch_records_parity(&store, &empty, false);

        let mut client = schema_client(&schema);
        let (room_gone, room_holds) = seed_dispatch_records_fixture(&mut client);
        let bundled = store
            .dispatch_records()
            .expect("populated dispatch_records");
        assert_dispatch_records_parity(&store, &bundled, true);

        let room_ids: Vec<i64> = bundled["gate_room_escalations"]
            .as_array()
            .expect("room array")
            .iter()
            .filter_map(|row| row["event_id"].as_i64())
            .collect();
        assert!(!room_ids.contains(&room_gone) && room_ids.contains(&room_holds));
        assert_eq!(bundled["model_finals"].as_array().expect("mf").len(), 1);
    }

    fn assert_work_bundle_parity(store: &crate::PostgresStore, bundled: &Value) {
        for (key, individual) in [
            ("residents", store.resident_roster()),
            ("tasks", store.delivery_rows()),
            (
                "cancelled",
                store.query_json(cancelled_deliveries_body!(), &[]),
            ),
            (
                "news",
                store.query_json(concat!(supervisor_told_cte!(), mission_news_body!()), &[]),
            ),
            ("moved", store.query_json(latest_source_moved_body!(), &[])),
            ("pauses", store.query_json(mission_pauses_body!(), &[])),
        ] {
            assert_eq!(bundled[key], individual.expect(key), "parity {key}");
        }
    }

    fn seed_work_bundle_fixture(client: &mut postgres::Client) {
        let m_open = insert_mission(client, "open work", "open", None);
        let m_paused = insert_mission(
            client,
            "paused work",
            "active",
            Some(&json!({"resident": "res_active"})),
        );
        client
            .batch_execute(&format!(
                "insert into mission_residents (name, agent_id, session_id, charter, state, pool, proposed_by, created_at_ms, updated_at_ms) values
                 ('res_active', 'agent_resident_active', 'session_resident_active', 'charter', 'approved', 'core', 'human', 1000, 1000),
                 ('res_told', 'agent_resident_told', 'session_resident_told', 'charter', 'approved', 'core', 'human', 1000, 1000),
                 ('res_old', 'agent_resident_old', 'session_resident_old', 'charter', 'retired', null, 'human', 1000, 1000);
                 update mission_missions set pause_event = 901 where id = {m_paused};
                 insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, state, delivered_at_ms, report, created_by, created_at_ms, updated_at_ms) values
                 ({m_open}, 'ephemeral', 'agent_worker_w1', 'session_worker_w1', 'brief', 'assigned', null, null, 'human', 1000, 1000),
                 ({m_paused}, 'ephemeral', 'agent_worker_w2', 'session_worker_w2', 'brief', 'delivered', 1000, null, 'human', 1000, 1000),
                 ({m_open}, 'ephemeral', 'agent_worker_w3', 'session_worker_w3', 'brief', 'reported', null, 'finished', 'human', 1000, 1000);"
            ))
            .expect("seed work rows");
        let t_can = insert_task(
            client,
            m_open,
            "resident",
            "agent_resident_active",
            "session_resident_active",
            "cancelled",
            None,
        );
        client
            .execute(
                "update mission_tasks set delivered_at_ms = 2000 where id = $1",
                &[&t_can],
            )
            .expect("can");
        let mut seq = 0i64;
        for (at_ms, rec) in [
            (
                2000,
                json!({"type":"task.delivered","id":t_can.to_string(),"command_id":1}),
            ),
            (
                2001,
                json!({"type":"task.cancelled","id":t_can.to_string(),"reason":"done"}),
            ),
            (
                2002,
                json!({"type":"source.moved","source":"/repo","to":"0123456789abcdef0123456789abcdef01234567"}),
            ),
        ] {
            insert_control(client, &mut seq, at_ms, &rec);
        }
        insert_supervisor_command(
            client,
            "work-told",
            true,
            &json!(["session_resident_told approved-res_told"]),
        );
        client
            .execute(
                "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms) \
                 values ('human', 'human-cmd-1', 'agent_worker_w1', 'session_worker_w1', '{\"type\":\"input\",\"text\":\"hi\"}'::jsonb, 'finished', true, 1000)",
                &[],
            )
            .expect("insert human command");
    }

    #[test]
    fn work_bundle_matches_all_six_individual_queries_and_rejects_supervisor_login() {
        let schema = crate::testing::TestSchema::new("work_bundle_eq");
        let store = schema.store();
        let empty = store.work_bundle().expect("empty work_bundle");
        assert_eq!(empty.as_object().expect("object").len(), 6);
        assert_work_bundle_parity(&store, &empty);

        let mut client = schema_client(&schema);
        seed_work_bundle_fixture(&mut client);
        let bundled = store.work_bundle().expect("populated work_bundle");
        assert_work_bundle_parity(&store, &bundled);
        assert_eq!(bundled["residents"].as_array().expect("residents").len(), 3);
        assert!(!bundled["tasks"].as_array().expect("tasks").is_empty());
        assert_eq!(bundled["cancelled"].as_array().expect("cancelled").len(), 1);
        assert_eq!(
            bundled["news"]["approved"]
                .as_array()
                .expect("approved")
                .len(),
            1
        );
        assert!(!bundled["moved"].is_null());
        assert_eq!(bundled["pauses"].as_array().expect("pauses").len(), 1);

        let base_url = schema.url();
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let schema_url = format!("{base_url}{sep}options=-csearch_path%3D{}", schema.name());
        let sup_url = crate::role_url_with_passfile(
            &schema_url,
            "spawn_supervisor",
            crate::testing::TestSchema::passfile().as_deref(),
        )
        .expect("supervisor role url");
        let supervisor = crate::PostgresStore::connect_with_options(
            &sup_url,
            &crate::testing::test_connect_options(),
        )
        .expect("connect as supervisor");
        assert!(matches!(
            supervisor.work_bundle(),
            Err(crate::StoreError::Rejected(_))
        ));
    }
}
