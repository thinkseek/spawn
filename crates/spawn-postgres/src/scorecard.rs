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

static KEPT: Mutex<BTreeMap<(u64, String), Kept>> = Mutex::new(BTreeMap::new());

enum FactsPlan {
    Historical,
    Whole,
    Since {
        kept_until: i64,
        since_seq: i64,
        since_id: i64,
        mark: Mark,
    },
}

fn lock_kept() -> std::sync::MutexGuard<'static, BTreeMap<(u64, String), Kept>> {
    KEPT.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn plan_facts(key: &(u64, String), until_ms: i64, overlap: i64) -> FactsPlan {
    let all = lock_kept();
    let Some(kept) = all.get(key) else {
        return FactsPlan::Whole;
    };
    if until_ms < kept.until {
        return FactsPlan::Historical;
    }
    if until_ms.saturating_sub(kept.full_until) >= FULL_EVERY_MS {
        return FactsPlan::Whole;
    }
    let Some(mark) = kept.mark.clone() else {
        return FactsPlan::Whole;
    };
    FactsPlan::Since {
        kept_until: kept.until,
        since_seq: kept
            .control
            .keys()
            .next_back()
            .map_or(i64::MIN, |s| s - overlap),
        since_id: kept
            .commands
            .keys()
            .next_back()
            .map_or(i64::MIN, |id| id - overlap),
        mark,
    }
}

fn store_whole(key: (u64, String), whole: Kept, force_replace: bool) {
    let mut all = lock_kept();
    let keep_existing = !force_replace
        && all.get(&key).is_some_and(|cur| {
            cur.until > whole.until && whole.until.saturating_sub(cur.full_until) < FULL_EVERY_MS
        });
    if !keep_existing {
        all.insert(key, whole);
    }
}

fn merge_since(
    key: &(u64, String),
    kept_until: i64,
    mark: &Mark,
    until_ms: i64,
    read: &Value,
) -> Option<Value> {
    let mut all = lock_kept();
    let kept = all.get_mut(key)?;
    if kept.until != kept_until || kept.mark.as_ref() != Some(mark) {
        return None;
    }
    kept.merge(read);
    kept.mark = Mark::of(read);
    kept.until = until_ms;
    Some(kept.answer())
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
        let mut facts = match plan_facts(&key, until_ms, overlap) {
            FactsPlan::Historical => self.query_json(FACTS, &[&until_ms])?,
            FactsPlan::Whole => {
                let (read, whole) = self.facts_whole(until_ms)?;
                store_whole(key, whole, false);
                read
            }
            FactsPlan::Since {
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
                    store_whole(key, whole, true);
                    read
                } else if let Some(merged) = merge_since(&key, kept_until, &mark, until_ms, &read) {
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
