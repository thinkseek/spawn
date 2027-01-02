//! Fleet experience and intervention window counts over `since, until)`.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! agent_ms_sql {
    () => {
        "(select coalesce(sum(greatest(0, least(coalesce(x.ended_at_ms, $2), $2) - greatest(x.started_at_ms, $1))), 0)::bigint \
          from agent_executions x where x.started_at_ms < $2 and coalesce(x.ended_at_ms, $2) > $1)"
    };
}

const WINDOW: &str = concat!(
    "with decided as (select d.tier, count(*) as n from spawn_decisions d where d.at_ms >= $1 and d.at_ms < $2 group by d.tier), \
     judged as materialized (select j.observation from agent_judgements j where j.recorded_at_ms >= $1 and j.recorded_at_ms < $2), \
     all_spans as materialized (select t.task_id, t.mission_id, t.assigned_seq, t.assigned_at_ms, t.closed_at_ms, t.outcome from spawn_task_spans t where t.assigned_at_ms < $2 or (t.outcome is not null and t.closed_at_ms >= $1 and t.closed_at_ms < $2)), \
     spans as materialized (select distinct on (t.task_id) t.task_id, t.mission_id, t.assigned_at_ms, case when t.closed_at_ms < $2 then t.closed_at_ms end as closed_at_ms from all_spans t where t.assigned_at_ms < $2 order by t.task_id, t.assigned_seq desc), \
     missions as materialized (select m.mission_id, m.text, m.opened_at_ms, case when m.closed_at_ms < $2 then m.closed_at_ms end as closed_at_ms from spawn_mission_spans m where m.opened_at_ms < $2 and (m.closed_at_ms is null or m.closed_at_ms > $1)), \
     tasks_by_mission as (select s.mission_id, jsonb_agg(jsonb_build_array(s.assigned_at_ms, s.closed_at_ms) order by s.assigned_at_ms, s.task_id) as tasks from spans s group by s.mission_id), \
     owner_work_by_mission as (select distinct on (mid) mid as mission_id, coalesce(jsonb_typeof(coalesce(r.record -> 'objectives', r.record -> 'row' -> 'objectives')), 'null') <> 'object' as owner_work from (select r.seq, r.record, spawn_experience_int(coalesce(r.record -> 'id', r.record -> 'row' -> 'id')) as mid from spawn_experience_records r where r.at_ms < $2 and (r.type = 'mission.configured' or (r.type = 'legacy.imported' and r.record ->> 'table' = 'mission_missions'))) r where r.mid in (select mission_id from missions) order by mid, r.seq desc), \
     unpauses as materialized (select u.kind -> 'detail' -> 'record' ->> 'pause_event' as pause_event, min(u.recorded_at_ms) as unpaused_at_ms from spawn_events u where u.session_id = 'session_control' and u.event_name = 'control.recorded' and u.kind -> 'detail' -> 'record' ->> 'type' = 'mission.unpaused' and u.recorded_at_ms < $2 group by 1), \
     pauses_by_mission as (select spawn_experience_int(p.kind -> 'detail' -> 'record' -> 'id') as mission_id, jsonb_agg(jsonb_build_array(p.recorded_at_ms, u.unpaused_at_ms) order by p.id) as pauses from spawn_events p left join unpauses u on u.pause_event = p.id::text where p.session_id = 'session_control' and p.event_name = 'control.recorded' and p.kind -> 'detail' -> 'record' ->> 'type' = 'mission.paused' and p.recorded_at_ms < $2 and spawn_experience_int(p.kind -> 'detail' -> 'record' -> 'id') in (select mission_id from missions) group by 1) \
     select jsonb_build_object(\
       'ladder', (select coalesce(jsonb_object_agg(tier, n), '{}'::jsonb) from decided), \
       'interventions', (select coalesce(jsonb_object_agg(kind, n), '{}'::jsonb) from (select i.kind, count(*) as n from spawn_interventions i where i.at_ms >= $1 and i.at_ms < $2 group by i.kind) t), \
       'outcomes', (select coalesce(jsonb_object_agg(outcome, n), '{}'::jsonb) from (select o.outcome, count(*) as n from all_spans o where o.outcome is not null and o.closed_at_ms >= $1 and o.closed_at_ms < $2 group by o.outcome) t), \
       'escalations', (select count(*) from spawn_escalations e where e.at_ms >= $1 and e.at_ms < $2), \
       'agent_ms', ",
    agent_ms_sql!(),
    ", 'judgements', jsonb_build_object('total', (select count(*) from judged), \
         'by_judge', (select coalesce(jsonb_object_agg(judge, n), '{}'::jsonb) from (select coalesce(observation ->> 'judge', 'unknown') as judge, count(*) as n from judged group by 1) t), \
         'judge_unavailable', (select count(*) from judged where observation ->> 'reason' = 'JUDGE_UNAVAILABLE'), \
         'disagreements', (select count(*) from judged where observation ? 'rules_state' and observation ->> 'rules_state' is distinct from observation ->> 'state'), \
         'model_latency_p50_ms', (select percentile_cont(0.5) within group (order by (observation ->> 'latency_ms')::float8) from judged where jsonb_typeof(observation -> 'latency_ms') = 'number')), \
       'missions', (select coalesce(jsonb_agg(jsonb_build_object('mission', m.mission_id, 'text', left(m.text, 200), 'opened_at_ms', m.opened_at_ms, 'closed_at_ms', m.closed_at_ms, \
         'owner_work', coalesce(ow.owner_work, true), \
         'tasks', coalesce(tm.tasks, '[]'::jsonb), \
         'pauses', coalesce(pm.pauses, '[]'::jsonb)) \
         order by m.mission_id), '[]'::jsonb) from missions m left join owner_work_by_mission ow on ow.mission_id = m.mission_id left join tasks_by_mission tm on tm.mission_id = m.mission_id left join pauses_by_mission pm on pm.mission_id = m.mission_id))"
);

const INTERVENTIONS: &str = concat!(
    "with intents as (select i.at_ms, i.intent, i.principal, i.agent_id, i.session_id, i.action, k.n, i.commands[1:k.n] as commands, \
       case when i.finished_at_ms[k.n] is null or i.finished_at_ms[k.n] >= $2 then 'pending' when i.succeeded[k.n] then 'taken' else 'failed' end as outcome \
       from spawn_human_intents i cross join lateral (select count(*)::integer as n from unnest(i.created_at_ms) t(created) where t.created < $2) k where i.at_ms >= $1 and i.at_ms < $2), \
     items as (select i.at_ms, 'command' as kind, i.intent as id, jsonb_build_object('kind', 'command', 'at_ms', i.at_ms, 'principal', i.principal, 'agent', i.agent_id, 'session', i.session_id, \
       'line', case when i.action ->> 'type' = 'input' and jsonb_typeof(i.action -> 'text') = 'string' then left(split_part(i.action ->> 'text', E'\\n', 1), 120) else coalesce(i.action ->> 'type', 'command') end, \
       'commands', to_jsonb(i.commands), 'attempts', i.n, 'outcome', i.outcome) as item from intents i \
      union all select v.at_ms, v.kind, coalesce(v.task_id, v.mission_id), jsonb_build_object('kind', v.kind, 'at_ms', v.at_ms, 'principal', null, 'agent', null, 'session', null, \
       'line', case v.kind when 'resume' then 'resumed mission #' || v.mission_id when 'pause' then 'paused mission #' || v.mission_id when 'owner_task' then 'assigned task #' || v.task_id else 'cancelled task #' || v.cancelled_task_id || ', assigned task #' || v.task_id end, \
       'commands', '[]'::jsonb, 'attempts', null, 'outcome', null) from spawn_interventions v where v.kind <> 'command' and v.at_ms >= $1 and v.at_ms < $2) \
     select jsonb_build_object('agent_ms', ",
    agent_ms_sql!(),
    ", 'items', (select coalesce(jsonb_agg(t.item order by t.at_ms desc, t.kind, t.id desc), '[]'::jsonb) from items t))"
);

impl PostgresStore {
    pg_methods! {
        /// Fleet experience counts over `[since_ms, until_ms)`.
        pub fn experience_window(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
            query_json(WINDOW, &since_ms, &until_ms)
        }
        /// Human interventions and agent time over `[since_ms, until_ms)`.
        pub fn interventions_window(&self, since_ms: i64, until_ms: i64) -> Result<Value, StoreError> {
            query_json(INTERVENTIONS, &since_ms, &until_ms)
        }
    }
}
