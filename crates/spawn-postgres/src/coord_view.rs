//! Deterministic single-statement read of coordinator view inputs.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

const COORDINATOR_VIEW: &str = r"
with open_tasks as (
  select k.* from mission_tasks k join mission_missions m on m.id = k.mission_id
   where k.state in ('assigned', 'delivered', 'reported', 'revise', 'landing')
      or (k.state = 'accepted' and m.gate is not null)),
latest as (
  select l.task, l.revision, l.digest, spawn_coord_held_digests(l.task, l.revision) as valid_digests
    from (select distinct on (c.task) c.task, c.revision, c.digest
            from coord_contracts c join open_tasks k on k.id = c.task
           order by c.task, c.revision desc) l),
records as (
  select e.id, e.session_seq, e.kind -> 'detail' -> 'record' as r
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' in ('task.reported', 'task.drifted')
     and e.kind -> 'detail' -> 'record' ->> 'id' in (select id::text from open_tasks))
select jsonb_build_object(
  'tasks', coalesce((select jsonb_agg(jsonb_build_object(
      'id', k.id, 'mission', k.mission_id, 'state', k.state, 'session_id', k.session_id,
      'revisions', k.revisions,
      'predecessor', coalesce(k.reissue_of, k.continues, k.reassign_of),
      'contract', (select jsonb_build_object('revision', l.revision, 'digest', l.digest)
                     from latest l where l.task = k.id),
      'leases', coalesce((select jsonb_agg(jsonb_build_object('kind', s.kind, 'path', s.path, 'mode', s.mode)
                                  order by s.kind, s.path)
                            from coord_leases s where s.task = k.id), '[]'::jsonb),
      'handoff', (select jsonb_build_object('digest', x.r ->> 'handoff_digest',
                                            'outcome', x.r -> 'handoff' -> 'outcome',
                                            'open', x.r -> 'handoff' -> 'open')
                    from records x
                   where x.r ->> 'type' = 'task.reported' and x.r ->> 'id' = k.id::text
                     and jsonb_typeof(x.r -> 'handoff') = 'object'
                   order by x.session_seq desc limit 1),
      'drift', (select jsonb_build_object(
                         'action', x.r -> 'action' ->> 'type',
                         'merged', exists (
                           select 1 from spawn_events m
                            where m.session_id = k.session_id and m.id > x.id
                              and (m.event_name = 'merge.conflicted'
                                   or (m.event_name = 'artifact.committed'
                                       and m.kind -> 'detail' ->> 'reason' = 'base_merged'))))
                  from records x join latest l on l.task = k.id
                 where x.r ->> 'type' = 'task.drifted' and x.r ->> 'id' = k.id::text
                   and x.r ->> 'contract' = any(l.valid_digests)
                 order by (x.r -> 'action' ->> 'type' = 'replan') desc, x.id desc limit 1))
    order by k.id) from open_tasks k), '[]'::jsonb),
  'decisions', coalesce((select jsonb_agg(jsonb_build_object(
      'digest', d.digest, 'about', d.about, 'about_id', d.about_id, 'text', d.text, 'event', d.event)
      order by d.event desc)
    from coord_decisions d where d.superseded_by is null), '[]'::jsonb),
  'missions', coalesce((select jsonb_agg(jsonb_build_object(
      'id', m.id, 'state', m.state, 'text', m.text) order by m.id desc)
    from mission_missions m where m.state in ('open', 'active')), '[]'::jsonb),
  'escalations', coalesce((select jsonb_agg(g.tag order by g.tag) from spawn_escalations g
    where g.command_id > coalesce((select max(c.id) from spawn_commands c
                                    where c.principal = 'spawn_supervisor'), 0)), '[]'::jsonb))";

impl PostgresStore {
    pg_methods! {
        /// Coordinator view inputs JSON (`tasks`, `decisions`, `missions`, `escalations`).
        pub fn coordinator_view_inputs(&self) -> Result<Value, StoreError> { query_json(COORDINATOR_VIEW) }
    }
}
