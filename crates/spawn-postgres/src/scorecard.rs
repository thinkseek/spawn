//! Scorecard fact snapshots and incremental in-process caching over `spawn_events` and `spawn_commands`.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

const UNDEPLOYED_MISSIONS: &str = "select coalesce(jsonb_agg(m.id order by m.id), '[]'::jsonb) from mission_missions m \
 where jsonb_typeof(m.sources) = 'array' and jsonb_array_length(m.sources) > 0 \
   and not exists (select 1 from jsonb_array_elements(m.sources) s(source) \
                    where jsonb_typeof(s.source) = 'string' and right(s.source #>> '{}', 19) = '/missions/spawn.git')";

macro_rules! facts_sql {
    ($still:literal, $ctrl_join:literal, $ctrl_extra:literal, $cmd_extra:literal) => {
        concat!(
            "with h as materialized (select u.id, i.intent, i.at_ms from spawn_human_intents i \
              cross join lateral unnest(i.commands) as u(id) where i.at_ms < $1) \
             select jsonb_build_object(",
            $still,
            "'mark', (select jsonb_build_object('id', m.id, 'at', m.recorded_at_ms, 'session', m.session_id, 'seq', m.session_seq) \
                        from spawn_events m order by m.commit_xid desc, m.id desc limit 1), \
              'control', (select coalesce(jsonb_agg(q.o order by q.seq), '[]'::jsonb) from ( \
                select e.session_seq as seq, jsonb_strip_nulls(jsonb_build_object( \
                         'seq', e.session_seq, 'at', e.recorded_at_ms, 'type', x.r ->> 'type', \
                         'id', coalesce(x.r -> 'id', x.r -> 'row' -> 'id'), \
                         'mission_id', coalesce(x.r -> 'mission_id', x.r -> 'row' -> 'mission_id'), \
                         'agent_id', coalesce(x.r -> 'agent_id', x.r -> 'row' -> 'agent_id'), \
                         'session_id', coalesce(x.r -> 'session_id', x.r -> 'row' -> 'session_id'), \
                         'created_by', coalesce(x.r -> 'created_by', x.r -> 'row' -> 'created_by'), \
                         'objective', coalesce(x.r -> 'objective', x.r -> 'row' -> 'objective'), \
                         'brief', to_jsonb(md5(coalesce(x.r ->> 'brief', x.r -> 'row' ->> 'brief'))), \
                         'brief_head', to_jsonb(left(coalesce(x.r ->> 'brief', x.r -> 'row' ->> 'brief'), 160)), \
                         'candidate', x.r -> 'candidate', 'metric', x.r -> 'metric', \
                         'contract_goal', x.r -> 'contract' -> 'goal', \
                         'verdict', x.r -> 'verdict', 'accepted', x.r -> 'accepted', \
                         'quality', x.r -> 'quality', 'refusal_kind', x.r -> 'refusal_kind', \
                         'drift_action', x.r -> 'action' ->> 'type', \
                         'reason', to_jsonb(left(coalesce(nullif(x.r ->> 'reason', ''), x.r ->> 'note'), 160)), \
                         'note', to_jsonb(left(x.r ->> 'note', 160)), \
                         'ok', x.r -> 'ok', 'by', x.r -> 'by', \
                         'gate', coalesce(x.r -> 'gate', x.r -> 'row' -> 'gate'), \
                         'accept', coalesce(x.r -> 'accept', x.r -> 'row' -> 'accept'), \
                         'gate_ms', case when jsonb_typeof(x.r -> 'gate_ms') = 'number' then x.r -> 'gate_ms' end, \
                         'mission', case when jsonb_typeof(x.r -> 'mission') = 'number' then x.r -> 'mission' end, \
                         'stage_ms', (select to_jsonb((s.m[1])::bigint) from regexp_matches(x.r ->> 'log', \
                                        '^[ \\t]*\\| stage gate [^ \\t\\n]+ ([0-9]{1,15})ms total[ \\t\\r]*$', 'gn') \
                                        with ordinality as s(m, i) order by s.i desc limit 1), \
                         'review_job_ms', case when x.r ->> 'type' = 'task.reviewed' and coalesce(x.r ->> 'accepted', '') <> 'true' \
                                        and (x.r -> 'quality' = 'false'::jsonb or ((x.r ->> 'quality') is null and x.r ->> 'by' = 'remote-report-refused')) \
                                        and (x.r ->> 'id') ~ '^[0-9]{1,19}$' and (x.r ->> 'id')::numeric <= 922372036854775807 \
                                        then (with p as ( \
                                          select max(pe.recorded_at_ms) filter (where f.event_type = 'task.reviewed') as prev_review_ms, \
                                                 max(pe.recorded_at_ms) filter (where f.event_type = 'task.delivered') as prev_deliver_ms, \
                                                 (array_agg(case when f.event_type = 'task.delivered' then pe.kind -> 'detail' -> 'record' ->> 'remote_job' end \
                                                            order by f.session_seq desc) filter (where f.event_type = 'task.delivered'))[1] as prev_deliver_job \
                                            from mission_task_stage_facts f \
                                            join spawn_events pe on pe.session_id = 'session_control' and pe.session_seq = f.session_seq and pe.recorded_at_ms <= e.recorded_at_ms \
                                           where f.task_id = (x.r ->> 'id')::bigint and f.session_seq < e.session_seq and f.event_type in ('task.reviewed', 'task.delivered')) \
                                          select greatest(0, j.finished_at_ms - coalesce(j.leased_at_ms, j.enqueued_at_ms)) \
                                            from spawn_remote_jobs j left join p on true \
                                           where j.task_id = (x.r ->> 'id')::bigint and j.kind = 'agent' and j.finished_at_ms is not null \
                                             and j.finished_at_ms <= e.recorded_at_ms \
                                             and (p.prev_review_ms is null or j.finished_at_ms > p.prev_review_ms) \
                                             and (p.prev_deliver_ms is null or j.finished_at_ms > p.prev_deliver_ms \
                                                  or (j.job_id = p.prev_deliver_job and (p.prev_review_ms is null or p.prev_deliver_ms > p.prev_review_ms))) \
                                           order by j.finished_at_ms desc, j.job_id desc limit 1) end, \
                         'table', x.r -> 'table', 'state', x.r -> 'row' -> 'state', \
                         'created_at_ms', x.r -> 'row' -> 'created_at_ms', \
                         'updated_at_ms', x.r -> 'row' -> 'updated_at_ms', \
                         'delivered_at_ms', x.r -> 'row' -> 'delivered_at_ms', \
                         'ab_benchmarks', x.r -> 'ab_benchmarks')) as o \
                  from spawn_events e ",
            $ctrl_join,
            "cross join lateral (select e.kind -> 'detail' -> 'record' as r offset 0) x \
                 where ",
            $ctrl_extra,
            "e.session_id = 'session_control' and e.event_name = 'control.recorded' and e.recorded_at_ms < $1 \
                   and x.r ->> 'type' in ('mission.added', 'mission.configured', 'mission.resumed', 'task.assigned', \
                     'task.contracted', 'task.delivered', 'task.drifted', 'task.gated', 'task.landed', 'task.reviewed', 'task.cancelled', 'task.aborted', \
                     'task.over_budget', 'legacy.imported', 'source.moved', 'source.push_refused', 'task.reported', 'deploy.finished', \
                     'backup.verified', 'backup.drilled.transcripts', 'backup.drilled.missions', 'backup.drilled.controllers', 'backup.drilled.sync') \
                offset 0) q), \
              'commands', (select coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object( \
                         'id', c.id, 'principal', c.principal, 'key', c.idempotency_key, 'session_id', c.session_id, \
                         'action', c.action ->> 'type', 'created_at_ms', c.created_at_ms, \
                         'finished_at_ms', r.finished_at_ms, 'succeeded', r.succeeded, \
                         'error', case when r.succeeded is false and c.principal = 'spawn-dispatch' \
                                            and c.idempotency_key like 'deliver-%' then c.error end, \
                         'stalls', t.stalls, 'intent', h.intent, 'intent_at_ms', h.at_ms)) order by c.id), '[]'::jsonb) \
                  from spawn_commands c \
                 cross join lateral (select case when c.finished_at_ms < $1 then c.finished_at_ms end as finished_at_ms, \
                                            case when c.finished_at_ms < $1 then c.succeeded end as succeeded) r \
                 cross join lateral (select case when c.principal = 'spawn-dispatch' and c.action ->> 'type' = 'input' \
                                                      and jsonb_typeof(c.action -> 'tags') = 'array' \
                                                 then (select jsonb_agg(g.tag order by g.n) from jsonb_array_elements_text(c.action -> 'tags') \
                                                              with ordinality as g(tag, n) where g.tag ~ '(^| )stall-[0-9]+-[a-z_]+-[0-9]+$') end as stalls) t \
                 left join h on h.id = c.id \
                 where c.created_at_ms < $1",
            $cmd_extra,
            " and (c.principal in ('human', 'spawn') or r.succeeded is false \
                   or (c.principal = 'spawn-dispatch' and (c.idempotency_key like 'deliver-%' or t.stalls is not null)))))"
        )
    };
}

const FACTS: &str = facts_sql!("", "", "", "");

pub(crate) const FACTS_SINCE: &str = facts_sql!(
    "'still', exists (select 1 from spawn_events s where s.id = $5 and s.recorded_at_ms = $6 and s.session_id = $7 and s.session_seq = $8), ",
    "cross join (select array(select s.id from spawn_events s where s.session_id = 'session_control' and s.session_seq > $3 and s.recorded_at_ms < $1 \
      union select s.id from spawn_events s where s.event_name = 'control.recorded' and s.recorded_at_ms >= $2 and s.recorded_at_ms < $1) as ids) w ",
    "e.id = any(w.ids) and ",
    " and (c.id > $4 or c.created_at_ms >= $2 or c.finished_at_ms >= $2)"
);

const OWNER_RUNS_FROM: &str = "select min(e.recorded_at_ms) from spawn_events e \
 cross join lateral (select e.kind -> 'detail' -> 'record' as r offset 0) x \
 where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
   and x.r ->> 'type' in ('source.moved', 'source.push_refused') and jsonb_typeof(x.r -> 'gate_ms') = 'number'";

const OVERLAP: i64 = 256;
const FULL_EVERY_MS: i64 = 3_600_000;
const MAX_KEPT_ENTRIES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mark {
    id: i64,
    at: i64,
    session: String,
    seq: i64,
}

impl Mark {
    fn of(read: &Value) -> Option<Self> {
        let mark = &read["mark"];
        Some(Mark {
            id: mark["id"].as_i64()?,
            at: mark["at"].as_i64()?,
            session: mark["session"].as_str()?.to_string(),
            seq: mark["seq"].as_i64()?,
        })
    }
}

struct Kept {
    generation: u64,
    last_used: u64,
    until: i64,
    full_until: i64,
    mark: Option<Mark>,
    control: BTreeMap<i64, Value>,
    commands: BTreeMap<i64, Value>,
}

impl Kept {
    fn merge(&mut self, read: &Value) {
        for (part, key, kept) in [
            ("control", "seq", &mut self.control),
            ("commands", "id", &mut self.commands),
        ] {
            for fact in read[part].as_array().into_iter().flatten() {
                if let Some(at) = fact[key].as_i64() {
                    kept.insert(at, fact.clone());
                }
            }
        }
    }

    fn answer(&self) -> Value {
        serde_json::json!({
            "control": self.control.values().collect::<Vec<_>>(),
            "commands": self.commands.values().collect::<Vec<_>>(),
        })
    }
}

struct KeptCache {
    next_gen: u64,
    access_tick: u64,
    entries: BTreeMap<(u64, String), Kept>,
}

impl KeptCache {
    const fn new() -> Self {
        Self {
            next_gen: 1,
            access_tick: 0,
            entries: BTreeMap::new(),
        }
    }

    fn bump_gen(&mut self) -> u64 {
        let generation = self.next_gen;
        self.next_gen = self.next_gen.saturating_add(1);
        generation
    }

    fn touch(&mut self) -> u64 {
        self.access_tick = self.access_tick.saturating_add(1);
        self.access_tick
    }

    fn plan_facts(&mut self, key: &(u64, String), until_ms: i64, overlap: i64) -> FactsPlan {
        let overlap = overlap.max(0);
        let tick = self.touch();
        let Some(kept) = self.entries.get_mut(key) else {
            return FactsPlan::Whole { expected_gen: None };
        };
        kept.last_used = tick;
        if until_ms < kept.until {
            return FactsPlan::Historical;
        }
        if until_ms.saturating_sub(kept.full_until) >= FULL_EVERY_MS {
            return FactsPlan::Whole {
                expected_gen: Some(kept.generation),
            };
        }
        let Some(mark) = kept.mark.clone() else {
            return FactsPlan::Whole {
                expected_gen: Some(kept.generation),
            };
        };
        FactsPlan::Since {
            expected_gen: kept.generation,
            kept_until: kept.until,
            since_seq: kept
                .control
                .keys()
                .next_back()
                .map_or(i64::MIN, |s| s.saturating_sub(overlap)),
            since_id: kept
                .commands
                .keys()
                .next_back()
                .map_or(i64::MIN, |id| id.saturating_sub(overlap)),
            mark,
        }
    }

    fn store_whole(&mut self, key: (u64, String), mut whole: Kept, expected_gen: Option<u64>) {
        if self.entries.get(&key).map(|cur| cur.generation) != expected_gen {
            return;
        }
        if !self.entries.contains_key(&key)
            && self.entries.len() >= MAX_KEPT_ENTRIES
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, kept)| kept.last_used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        whole.generation = self.bump_gen();
        whole.last_used = self.touch();
        self.entries.insert(key, whole);
    }

    fn merge_since(
        &mut self,
        key: &(u64, String),
        expected_gen: u64,
        kept_until: i64,
        mark: &Mark,
        until_ms: i64,
        read: &Value,
    ) -> Option<Value> {
        let next_gen = self.bump_gen();
        let tick = self.touch();
        let kept = self.entries.get_mut(key)?;
        if kept.generation != expected_gen
            || kept.until != kept_until
            || kept.mark.as_ref() != Some(mark)
        {
            return None;
        }
        kept.merge(read);
        kept.mark = Mark::of(read);
        kept.until = until_ms;
        kept.generation = next_gen;
        kept.last_used = tick;
        Some(kept.answer())
    }
}

static KEPT: Mutex<KeptCache> = Mutex::new(KeptCache::new());

enum FactsPlan {
    Historical,
    Whole {
        expected_gen: Option<u64>,
    },
    Since {
        expected_gen: u64,
        kept_until: i64,
        since_seq: i64,
        since_id: i64,
        mark: Mark,
    },
}

fn lock_kept() -> std::sync::MutexGuard<'static, KeptCache> {
    KEPT.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl PostgresStore {
    pg_methods! {
        /// Database clock (`spawn_now_ms()`) in epoch milliseconds.
        pub fn database_now_ms(&self) -> Result<i64, StoreError> { query_scalar("select spawn_now_ms()") }
        /// Mission ids whose sources do not deploy through `/missions/spawn.git`.
        pub fn scorecard_undeployed_missions(&self) -> Result<Value, StoreError> { query_json(UNDEPLOYED_MISSIONS) }
        /// Timestamp of the earliest `deploy.finished` control record, if any.
        pub fn first_deploy_finished_ms(&self) -> Result<Option<i64>, StoreError> {
            query_scalar(
                "select min(e.recorded_at_ms) from spawn_events e \
                  where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                    and e.kind -> 'detail' -> 'record' ->> 'type' = 'deploy.finished'"
            )
        }
    }

    /// Scorecard facts recorded before `until_ms`, incrementally cached per store.
    pub fn scorecard_facts(&self, until_ms: i64) -> Result<Value, StoreError> {
        self.scorecard_facts_with_overlap(until_ms, OVERLAP)
    }

    /// [`Self::scorecard_facts`] with an explicit incremental overlap window (for tests).
    #[doc(hidden)]
    pub fn scorecard_facts_with_overlap(
        &self,
        until_ms: i64,
        overlap: i64,
    ) -> Result<Value, StoreError> {
        let key = self.facts_key()?;
        let plan = lock_kept().plan_facts(&key, until_ms, overlap);
        let mut facts = match plan {
            FactsPlan::Historical => self.query_json(FACTS, &[&until_ms])?,
            FactsPlan::Whole { expected_gen } => {
                let (read, whole) = self.facts_whole(until_ms)?;
                lock_kept().store_whole(key, whole, expected_gen);
                read
            }
            FactsPlan::Since {
                expected_gen,
                kept_until,
                since_seq,
                since_id,
                mark,
            } => {
                let read = self.query_json(
                    FACTS_SINCE,
                    &[
                        &until_ms,
                        &kept_until,
                        &since_seq,
                        &since_id,
                        &mark.id,
                        &mark.at,
                        &mark.session,
                        &mark.seq,
                    ],
                )?;
                if read["still"] != true {
                    let (read, whole) = self.facts_whole(until_ms)?;
                    lock_kept().store_whole(key, whole, Some(expected_gen));
                    read
                } else if let Some(merged) =
                    lock_kept().merge_since(&key, expected_gen, kept_until, &mark, until_ms, &read)
                {
                    merged
                } else {
                    self.query_json(FACTS, &[&until_ms])?
                }
            }
        };
        if let Some(object) = facts.as_object_mut() {
            object.remove("mark");
            object.remove("still");
        }
        let earliest = |types: &[&str], gated: bool| {
            facts["control"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|fact| {
                    fact["type"].as_str().is_some_and(|k| types.contains(&k))
                        && (!gated || fact["gate_ms"].is_number())
                })
                .filter_map(|fact| fact["at"].as_i64())
                .min()
        };
        let live_from = earliest(&["deploy.finished"], false);
        let owner_runs_from = match earliest(&["source.moved", "source.push_refused"], true) {
            Some(at) => Some(at),
            None => self.query_scalar(OWNER_RUNS_FROM, &[])?,
        };
        facts["live_from_ms"] = serde_json::json!(live_from);
        facts["owner_runs_from_ms"] = serde_json::json!(owner_runs_from);
        Ok(facts)
    }

    fn facts_whole(&self, until_ms: i64) -> Result<(Value, Kept), StoreError> {
        let read = self.query_json(FACTS, &[&until_ms])?;
        let mut kept = Kept {
            generation: 0,
            last_used: 0,
            until: until_ms,
            full_until: until_ms,
            mark: Mark::of(&read),
            control: BTreeMap::new(),
            commands: BTreeMap::new(),
        };
        kept.merge(&read);
        Ok((read, kept))
    }

    fn facts_key(&self) -> Result<(u64, String), StoreError> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        self.url.hash(&mut hasher);
        let place: String = self.query_scalar(
            "select current_database() || '.' \
             || (select d.oid from pg_database d where d.datname = current_database())::text \
             || '.' || current_schema()",
            &[],
        )?;
        Ok((hasher.finish(), place))
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    fn sample_kept(until: i64, id: i64, seq: i64) -> Kept {
        Kept {
            generation: 0, last_used: 0, until, full_until: until,
            mark: Some(Mark { id, at: until, session: "session_control".into(), seq }),
            control: BTreeMap::from([(seq, serde_json::json!({"seq": seq, "id": id}))]),
            commands: BTreeMap::new(),
        }
    }
    #[test]
    fn kept_generation_cap_lru_and_saturating_overlap() {
        let mut cache = KeptCache::new();
        let key = (1_u64, "db.1.s1".to_string());
        assert!(matches!(cache.plan_facts(&key, 1_000, 0), FactsPlan::Whole { expected_gen: None }));
        cache.store_whole(key.clone(), sample_kept(1_000, 10, 1), None);
        let FactsPlan::Since { expected_gen: g1, kept_until: ku1, mark: m1, .. } = cache.plan_facts(&key, 2_000, 0) else { panic!("expected Since") };
        cache.store_whole(key.clone(), sample_kept(2_500, 99, 2), Some(g1));
        cache.store_whole(key.clone(), sample_kept(2_000, 10, 1), Some(g1));
        assert_eq!(cache.entries[&key].mark.as_ref().unwrap().id, 99);
        assert!(cache.merge_since(&key, g1, ku1, &m1, 2_000, &serde_json::json!({})).is_none());
        let FactsPlan::Since { expected_gen: g2, kept_until: ku2, mark: m2, .. } = cache.plan_facts(&key, 3_000, 0) else { panic!("expected Since") };
        assert!(cache.merge_since(&key, g2, ku2, &m2, 3_000, &serde_json::json!({"mark": {"id": 100, "at": 3_000, "session": "session_control", "seq": 3}, "control": [{"seq": 3, "id": 100}], "commands": []})).is_some());
        cache.store_whole(key.clone(), sample_kept(2_900, 50, 1), Some(g2));
        assert_eq!(cache.entries[&key].mark.as_ref().unwrap().id, 100);
        let mut bounded = KeptCache::new();
        for i in 0..MAX_KEPT_ENTRIES { bounded.store_whole((i as u64, format!("db.{i}.s")), sample_kept(1_000, i64::try_from(i).unwrap(), 5), None); }
        let k0 = (0_u64, "db.0.s".to_string());
        assert!(matches!(bounded.plan_facts(&k0, 2_000, i64::MAX), FactsPlan::Since { since_seq, since_id: i64::MIN, .. } if since_seq == 5_i64.saturating_sub(i64::MAX)));
        assert!(matches!(bounded.plan_facts(&k0, 2_000, i64::MIN), FactsPlan::Since { since_seq: 5, .. }));
        bounded.store_whole((999_u64, "db.999.s".into()), sample_kept(1_000, 999, 1), None);
        assert_eq!(bounded.entries.len(), MAX_KEPT_ENTRIES);
        assert!(bounded.entries.contains_key(&k0) && !bounded.entries.contains_key(&(1_u64, "db.1.s".into())));
    }
}
