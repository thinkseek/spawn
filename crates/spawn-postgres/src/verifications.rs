//! Post-landing objective verification records and alert reads.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

const FACTS: &str = r"
select jsonb_build_object(
  'landings', coalesce((
    select jsonb_agg(jsonb_build_object('mission', l.mission_id, 'objective', l.objective,
                                        'task', l.task, 'landed_ms', l.at_ms,
                                        'event', l.event, 'brief', l.brief)
                     order by l.mission_id, l.objective)
      from (select distinct on (t.mission_id, t.objective)
                   t.mission_id, t.objective, t.id as task, e.id as event,
                   e.recorded_at_ms as at_ms, t.brief
              from spawn_events e
              join mission_tasks t on t.id = (e.kind -> 'detail' -> 'record' ->> 'id')::bigint
              join mission_missions m on m.id = t.mission_id
             where e.session_id = 'session_control' and e.event_name = 'control.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'
               and t.objective is not null and m.state <> 'dropped'
             order by t.mission_id, t.objective, e.recorded_at_ms desc, e.id desc) l), '[]'),
  'verifications', coalesce((
    select jsonb_agg(jsonb_build_object('mission', r -> 'mission', 'objective', r -> 'objective',
                                        'result', r -> 'result', 'by', r -> 'by',
                                        'how', r -> 'how', 'at_ms', e.recorded_at_ms,
                                        'event', e.id)
                     order by e.recorded_at_ms, e.id)
      from spawn_events e
      cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.verified'), '[]'),
  'deploy', (
    select jsonb_build_object('at_ms', e.recorded_at_ms,
                              'head', e.kind -> 'detail' -> 'record' -> 'head',
                              'ok', e.kind -> 'detail' -> 'record' -> 'ok',
                              'reason', e.kind -> 'detail' -> 'record' -> 'reason')
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished'
     order by e.recorded_at_ms desc, e.id desc limit 1))";

const UNVERIFIED: &str = r"
with landed as (
  select distinct on (t.mission_id, t.objective)
         t.mission_id, t.objective, e.recorded_at_ms as at_ms
    from spawn_events e
    join mission_tasks t on t.id = (e.kind -> 'detail' -> 'record' ->> 'id')::bigint
    join mission_missions m on m.id = t.mission_id
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'
     and e.recorded_at_ms >= $1 and t.objective is not null and m.state <> 'dropped'
   order by t.mission_id, t.objective, e.recorded_at_ms desc, e.id desc
), verified as materialized (
  select (e.kind -> 'detail' -> 'record' ->> 'mission')::bigint as mission_id,
         (e.kind -> 'detail' -> 'record' ->> 'objective')::integer as objective,
         e.kind -> 'detail' -> 'record' ->> 'result' as result,
         e.recorded_at_ms as at_ms, e.id
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'control.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' = 'objective.verified'
     and e.recorded_at_ms >= $1
), unverified as (
  select l.at_ms from landed l
   where coalesce((select v.result from verified v
                    where v.mission_id = l.mission_id and v.objective = l.objective
                      and v.at_ms > l.at_ms
                    order by v.at_ms desc, v.id desc limit 1), '') <> 'pass'
)
select jsonb_build_object(
  'unverified', count(*),
  'old', count(*) filter (where at_ms <= $2),
  'newest_old_ms', max(at_ms) filter (where at_ms <= $2))
  from unverified";

const CLAIMED_LANDED: &str = r"
select distinct t.mission_id, t.objective
  from spawn_events e
  join mission_tasks t on t.id = (e.kind -> 'detail' -> 'record' ->> 'id')::bigint
 where e.session_id = 'session_control' and e.event_name = 'control.recorded'
   and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.landed'
   and (t.mission_id, t.objective) in
       (select c.mission_id, c.objective from unnest($1::bigint[], $2::integer[]) as c(mission_id, objective))
 order by t.mission_id, t.objective";

#[must_use]
fn verified_by_line(brief: &str) -> Option<String> {
    brief
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("Verified by:"))
        .map(str::to_string)
}

impl PostgresStore {
    pg_methods! {
        /// Record an objective's verification (`objective.verified`).
        pub fn verification_record(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_verification_record($1)", &crate::control_mask::masked(record))
        }
        /// Count landed objectives unverified since `since_ms` (and those <= `old_at_ms`).
        pub fn unverified_landings(&self, since_ms: i64, old_at_ms: i64) -> Result<Value, StoreError> {
            query_json(UNVERIFIED, &since_ms, &old_at_ms)
        }
    }

    /// Subset of `(mission, objective)` pairs that have a `task.landed` record.
    pub fn claimed_landed(&self, pairs: &[(i64, i64)]) -> Result<Vec<(i64, i64)>, StoreError> {
        let (missions, objectives): (Vec<i64>, Vec<i32>) = pairs
            .iter()
            .filter_map(|&(m, o)| Some((m, i32::try_from(o).ok()?)))
            .unzip();
        if missions.is_empty() {
            return Ok(Vec::new());
        }
        self.query_map(CLAIMED_LANDED, &[&missions, &objectives], |row| {
            (row.get::<_, i64>(0), i64::from(row.get::<_, i32>(1)))
        })
    }

    /// Verification facts snapshot (`landings` with extracted `verified_by`, `verifications`, `deploy`).
    pub fn verification_facts(&self) -> Result<Value, StoreError> {
        let mut facts = self.query_json(FACTS, &[])?;
        if let Some(landings) = facts["landings"].as_array_mut() {
            for landing in landings {
                let line = landing["brief"].as_str().and_then(verified_by_line);
                if let Some(object) = landing.as_object_mut() {
                    object.remove("brief");
                    object.insert("verified_by".to_string(), Value::from(line));
                }
            }
        }
        Ok(facts)
    }
}

#[cfg(test)]
mod tests {
    use super::verified_by_line;

    #[test]
    fn the_verified_by_line_is_the_last_line_starting_with_it() {
        assert_eq!(verified_by_line("Objective 1."), None);
        assert_eq!(
            verified_by_line("Every objective carries a \"Verified by:\" paragraph."),
            None
        );
        assert_eq!(
            verified_by_line("a\n  Verified by: one.  \nb\nVerified by: two.\nc").as_deref(),
            Some("Verified by: two.")
        );
    }
}
