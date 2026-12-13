//! Perf Slice P2: the narrow `mission_task_stage_facts` fold must project
//! the exact JSON the legacy `spawn_task_stages`, `LAST_GATES` and the
//! `mission_rows!` `gates` subquery produced from the full
//! `spawn_events.kind` records. Every comparison here is an exact
//! `old_sql = new_sql` JSONB equality over one seeded corpus that carries the
//! production TOAST profile (hundreds of KB of `log` per gate).
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); the cases do not
//! skip.

use postgres::Client;
use postgres::error::SqlState;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, as_login, store};

/// The legacy `spawn_task_stages` body (origin/main), parameterised by task.
const LEGACY_STAGES: &str = r"
select coalesce(jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
           'stage', substr(s.type, 6), 'verdict', s.verdict, 'at_ms', s.at_ms,
           'took_ms', s.at_ms - s.previous_ms))
           || s.binding order by s.seq), '[]'::jsonb)
  from (select e.session_seq as seq, r.record ->> 'type' as type,
               case when r.record ->> 'type' = 'task.gated' then
                 r.record - array(select k from jsonb_object_keys(r.record) k
                                   where k not in ('class', 'inputs', 'env', 'head_inputs'))
               when r.record ->> 'type' = 'task.stolen' then
                 jsonb_build_object('from', r.record ->> 'from_session',
                                    'to', r.record ->> 'to_session',
                                    'by', r.record ->> 'by')
               else '{}'::jsonb end as binding,
               case r.record ->> 'type'
                 when 'task.gated' then r.record ->> 'verdict'
                 when 'task.reviewed' then
                   case when (r.record ->> 'accepted')::boolean then 'accepted'
                        else 'rejected' end
               end as verdict,
               e.recorded_at_ms as at_ms,
               lag(e.recorded_at_ms) over (order by e.session_seq) as previous_ms
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as record) r
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and (r.record ->> 'id') = $1
           and r.record ->> 'type' like 'task.%') s
";

/// The legacy `LAST_GATES` constant (origin/main).
const LEGACY_LAST_GATES: &str = r"
select coalesce(jsonb_object_agg(z.task, z.gate), '{}'::jsonb)
  from (select distinct on (r ->> 'id') r ->> 'id' as task,
               jsonb_build_object('verdict', r ->> 'verdict', 'reason', r ->> 'reason',
                                  'metric', r ->> 'metric', 'candidate', r ->> 'candidate',
                                  'at_ms', e.recorded_at_ms)
               || (r - array(select k from jsonb_object_keys(r) k
                              where k not in ('class', 'inputs', 'env', 'head_inputs'))) as gate
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) g
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and r ->> 'type' = 'task.gated'
         order by r ->> 'id', e.session_seq desc) z
";

/// The legacy `LAST_GATES` restricted to the canonical integer-id domain the
/// bigint fold can represent. Degenerate text / out-of-range ids are logged but
/// name no task (the same convention the over-budget backfill uses), so the
/// fold deliberately omits them; every real `task.gated` has a bigint id.
const LEGACY_LAST_GATES_CANONICAL: &str = r"
select coalesce(jsonb_object_agg(z.task, z.gate), '{}'::jsonb)
  from (select distinct on (r ->> 'id') r ->> 'id' as task,
               jsonb_build_object('verdict', r ->> 'verdict', 'reason', r ->> 'reason',
                                  'metric', r ->> 'metric', 'candidate', r ->> 'candidate',
                                  'at_ms', e.recorded_at_ms)
               || (r - array(select k from jsonb_object_keys(r) k
                              where k not in ('class', 'inputs', 'env', 'head_inputs'))) as gate
          from spawn_events e
         cross join lateral (select e.kind -> 'detail' -> 'record' as r) g
         where e.session_id = 'session_control' and e.event_name = 'control.recorded'
           and r ->> 'type' = 'task.gated'
           and r ->> 'id' ~ '^[0-9]+$'
           and spawn_record_id(r ->> 'id') is not null
         order by r ->> 'id', e.session_seq desc) z
";

/// The legacy per-task mission `gates` aggregate (origin/main).
const LEGACY_GATES_FOR_TASK: &str = r"
select coalesce(jsonb_agg(jsonb_build_object(
         'verdict', r ->> 'verdict', 'reason', r ->> 'reason',
         'metric', r ->> 'metric', 'candidate', r ->> 'candidate',
         'at_ms', e.recorded_at_ms) order by e.session_seq), '[]'::jsonb)
  from spawn_events e
 cross join lateral (select e.kind -> 'detail' -> 'record' as r) g
 where e.session_id='session_control' and e.event_name='control.recorded'
   and r ->> 'type'='task.gated' and r ->> 'id' = $1
";

/// The frozen pre-change `mission_rows!` prefix (its `gates` subquery still
/// reads `spawn_events`); the test appends the feature/objective predicate.
const LEGACY_MISSION_PREFIX: &str = include_str!("fixtures/legacy_mission_rows_prefix.sql");

const FEATURE_PREDICATE: &str = "(m.objectives is not null \
     or jsonb_array_length(m.sources) > 0) \
     and m.state in ('open', 'active')";
const OBJECTIVE_PREDICATE: &str = "m.objectives is not null and m.state in ('open', 'active')";

fn json_scalar(
    client: &mut Client,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> Value {
    client
        .query_one(sql, params)
        .expect("json query")
        .get::<_, Value>(0)
}

fn record(client: &mut Client, value: &Value) -> i64 {
    client
        .query_one("select spawn_control_record($1)", &[value])
        .expect("spawn_control_record")
        .get(0)
}

fn big_log(len: usize) -> String {
    "g".repeat(len)
}

/// Seed one mission (present in both FEATURE and OBJECTIVE reads) and two
/// tasks carrying every stage/gate variant the fold must reproduce. Returns
/// `(mission, task_a, task_b)`.
fn seed_corpus(store: &PostgresStore, client: &mut Client) -> (i64, i64, i64) {
    let mission = store
        .mission_add(
            "Stage facts parity",
            &json!(["/data01/perf-stage-facts-src"]),
            "human",
        )
        .expect("mission");
    // Configure objectives through the log so a refold reproduces them and the
    // mission qualifies for OBJECTIVE_MISSIONS (the source already qualifies
    // it for FEATURE_MISSIONS).
    record(
        client,
        &json!({"type":"mission.configured","id":mission,"accept":"review",
                "objectives":{"backlog":"check.sh"}}),
    );

    let task_a = store
        .task_assign(mission, "ephemeral", "worker_a", "brief A", "default")
        .expect("assign A");
    let task_b = store
        .task_assign(mission, "ephemeral", "worker_b", "brief B", "default")
        .expect("assign B");

    // ---- Task A: the full lifecycle + every gate binding/null shape ----
    record(
        client,
        &json!({"type":"task.delivered","id":task_a,"command_id":4242}),
    );
    record(
        client,
        &json!({"type":"task.reported","id":task_a,"report":"work complete"}),
    );

    // g1: explicit JSON null `class`, present inputs/env/head_inputs; the
    // 500 KB log and verified_tests must NOT reach the binding.
    record(
        client,
        &json!({
            "type":"task.gated","id":task_a,"verdict":"rejected",
            "reason":"tests failed","metric":"0.42","candidate":"cand-a1",
            "base":"b".repeat(40),
            "class": Value::Null,
            "inputs":[1,2,3],
            "env":{"TOOLCHAIN":"1.95"},
            "head_inputs":{"head":"abc"},
            "log": big_log(500_000),
            "verified_tests":[{"name":"t1"},{"name":"t2"}]
        }),
    );
    // A rejected review -> verdict "rejected".
    record(
        client,
        &json!({"type":"task.reviewed","id":task_a,"accepted":false,"note":"no"}),
    );

    // g2: only `class` present; reason/metric/candidate absent so the
    // builder keeps JSON nulls (legacy LAST_GATES shape).
    record(
        client,
        &json!({
            "type":"task.gated","id":task_a,"verdict":"accepted",
            "class":"Class::Gate",
            "base":"c".repeat(40),
            "log": big_log(420_000)
        }),
    );

    // A move (objective 239): from/to/by only.
    record(
        client,
        &json!({"type":"task.stolen","id":task_a,
                "from_session":"session_a","to_session":"session_b",
                "to_agent":"agent_worker_b","by":"stealer"}),
    );

    // A stale-revision gate: the apply fold early-returns, but the fact must
    // still be captured before that return and read identically to the log.
    record(
        client,
        &json!({
            "type":"task.gated","id":task_a,"verdict":"stale","revision":999,
            "reason":"old revision","class":Value::Null,"inputs":Value::Null,
            "log": big_log(600_000)
        }),
    );

    record(
        client,
        &json!({"type":"task.landed","id":task_a,"to":"main"}),
    );

    // ---- Task B: multiple gates (latest wins) + accepted review + cancel ----
    record(
        client,
        &json!({
            "type":"task.gated","id":task_b,"verdict":"rejected",
            "reason":"first","metric":"1","candidate":"cand-b1",
            "base":"d".repeat(40), "log": big_log(300_000)
        }),
    );
    record(
        client,
        &json!({
            "type":"task.gated","id":task_b,"verdict":"accepted",
            "reason":Value::Null,"metric":Value::Null,"candidate":Value::Null,
            "class":"Class::B","inputs":Value::Null,"env":{},"head_inputs":Value::Null,
            "base":"e".repeat(40), "log": big_log(700_000)
        }),
    );
    // An accepted review -> verdict "accepted".
    record(
        client,
        &json!({"type":"task.reviewed","id":task_b,"accepted":true}),
    );
    record(
        client,
        &json!({"type":"task.cancelled","id":task_b,"by":"human"}),
    );

    (mission, task_a, task_b)
}

/// Number of integer in-range `task.%` rows the log projection should fold.
fn expected_fact_count(client: &mut Client) -> i64 {
    client
        .query_one(
            r"select count(*) from spawn_events e
                 cross join lateral (select e.kind -> 'detail' -> 'record' as r) x
                where e.session_id='session_control' and e.event_name='control.recorded'
                  and r ->> 'type' like 'task.%'
                  and r ->> 'id' ~ '^[0-9]+$'
                  and spawn_record_id(r ->> 'id') is not null",
            &[],
        )
        .expect("count")
        .get(0)
}

fn legacy_mission_rows(client: &mut Client, predicate: &str) -> Value {
    let sql = format!("{LEGACY_MISSION_PREFIX} {predicate}\n) x");
    json_scalar(client, &sql, &[])
}

#[test]
fn folded_facts_equal_legacy_json_for_every_stage_and_gate() {
    let (store, schema) = store("stage_facts_parity");
    let mut client = admin(&schema);
    let (_mission, task_a, task_b) = seed_corpus(&store, &mut client);

    // ---- spawn_task_stages: exact equality per task, plus the empty task ----
    for task in [task_a, task_b, task_a + 9_999_999] {
        let legacy = json_scalar(&mut client, LEGACY_STAGES, &[&task.to_string()]);
        let folded = store.task_stages(task).expect("folded stages");
        assert_eq!(
            legacy, folded,
            "spawn_task_stages({task}) drifted from the legacy log projection"
        );
    }

    // ---- LAST_GATES: exact equality of the whole keyed object ----
    let legacy_last = json_scalar(&mut client, LEGACY_LAST_GATES, &[]);
    let folded_last = store.last_gates().expect("folded last gates");
    assert_eq!(legacy_last, folded_last, "LAST_GATES drifted");
    // The stale-revision gate is the newest for A and is therefore the winner.
    assert_eq!(folded_last[task_a.to_string()]["verdict"], json!("stale"));
    assert_eq!(
        folded_last[task_b.to_string()]["verdict"],
        json!("accepted")
    );

    // ---- FEATURE_MISSIONS / OBJECTIVE_MISSIONS: full-row exact equality ----
    let legacy_feature = legacy_mission_rows(&mut client, FEATURE_PREDICATE);
    let folded_feature = store.feature_missions().expect("feature missions");
    assert_eq!(legacy_feature, folded_feature, "FEATURE_MISSIONS drifted");

    let legacy_objective = legacy_mission_rows(&mut client, OBJECTIVE_PREDICATE);
    let folded_objective = store.objective_missions().expect("objective missions");
    assert_eq!(
        legacy_objective, folded_objective,
        "OBJECTIVE_MISSIONS drifted"
    );

    // ---- Coverage count: every valid integer task.% row is folded ----
    let fact_count: i64 = client
        .query_one("select count(*) from mission_task_stage_facts", &[])
        .expect("count facts")
        .get(0);
    assert_eq!(fact_count, expected_fact_count(&mut client));
    assert_eq!(fact_count, 14, "9 rows for A + 5 for B");

    // ---- The huge logs never enter the fold/binding ----
    let bindings: Vec<Value> = client
        .query(
            "select binding from mission_task_stage_facts \
             where event_type='task.gated' order by task_id, session_seq",
            &[],
        )
        .expect("bindings")
        .iter()
        .map(|row| row.get::<_, Value>(0))
        .collect();
    assert_eq!(bindings.len(), 5, "five gated rows across A and B");
    for binding in &bindings {
        let text = binding.to_string();
        assert!(text.len() < 4096, "binding must stay tiny: {text}");
        assert!(!text.contains("log"), "binding leaked log: {binding}");
        assert!(
            !text.contains("verified_tests"),
            "binding leaked tests: {binding}"
        );
        assert!(!text.contains(&"g".repeat(1000)), "binding leaked the blob");
    }

    // Explicit JSON null `class` is kept; absent `head_inputs` omitted; the
    // 500 KB log is gone. This is the critical null/omission distinction.
    let gate_a = &folded_last[task_a.to_string()];
    assert_eq!(gate_a["class"], Value::Null, "explicit null class kept");
    assert_eq!(
        gate_a["inputs"],
        Value::Null,
        "stale gate's explicit null inputs kept"
    );
    assert_eq!(gate_a["reason"], json!("old revision"));
    assert!(gate_a.get("head_inputs").is_none(), "absent key omitted");

    // The earlier rejected gate g1's binding is reachable via the stages
    // projection and keeps its explicit null class + present keys.
    let stages_a = store.task_stages(task_a).expect("stages A");
    let g1_stage = stages_a
        .as_array()
        .expect("array")
        .iter()
        .find(|s| s["stage"] == "gated" && s["verdict"] == "rejected")
        .expect("rejected gated stage");
    assert_eq!(g1_stage["class"], Value::Null);
    assert_eq!(g1_stage["inputs"], json!([1, 2, 3]));
    assert_eq!(g1_stage["env"], json!({"TOOLCHAIN": "1.95"}));
    assert_eq!(g1_stage["head_inputs"], json!({"head": "abc"}));

    eprintln!(
        "stage_facts parity OK: facts={fact_count}, gated_bindings={}",
        bindings.len()
    );
}

/// The mission `gates` arrays equal the legacy per-task aggregate exactly and
/// carry only the five scalar fields (no binding keys).
#[test]
fn mission_gates_array_matches_legacy_per_task() {
    let (store, schema) = store("stage_facts_gates_arr");
    let mut client = admin(&schema);
    let (_mission, task_a, task_b) = seed_corpus(&store, &mut client);

    let missions = store.feature_missions().expect("features");
    for task in [task_a, task_b] {
        let legacy = json_scalar(&mut client, LEGACY_GATES_FOR_TASK, &[&task.to_string()]);
        let gates = missions
            .as_array()
            .into_iter()
            .flat_map(|ms| ms.iter())
            .flat_map(|m| m["tasks"].as_array().into_iter().flatten())
            .find(|t| t["id"] == json!(task))
            .expect("task in feature missions")["gates"]
            .clone();
        assert_eq!(legacy, gates, "gates array for task {task} drifted");
        for gate in gates.as_array().expect("gates array") {
            for key in ["class", "inputs", "env", "head_inputs", "log"] {
                assert!(
                    gate.get(key).is_none(),
                    "mission gates must not carry {key}"
                );
            }
        }
    }
}

/// Upgrade/backfill: a log that predates the fold is backfilled idempotently,
/// safely skipping non-numeric and out-of-range ids and `legacy.imported`.
#[test]
fn upgrade_backfill_is_idempotent_and_skips_unsafe_ids() {
    let (store, schema) = store("stage_facts_backfill");
    let mut client = admin(&schema);
    let mission = store
        .mission_add("Backfill", &json!(["/data01/bf-src"]), "human")
        .expect("mission");
    let task = store
        .task_assign(mission, "ephemeral", "w", "brief", "default")
        .expect("task");

    // Simulate the pre-upgrade log by appending raw control events (these do
    // not pass through apply, so the fold does not see them yet).
    let raw = |client: &mut Client, seq: i64, record: Value| {
        let params: Vec<&(dyn postgres::types::ToSql + Sync)> = vec![&record, &seq];
        client
            .execute(
                "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms)
                 values ('agent_control','session_control','control',
                         jsonb_build_object('name','control.recorded',
                                            'detail', jsonb_build_object('record', $1::jsonb)),
                         $2, 5000 + $2::bigint)",
                &params,
            )
            .expect("raw event");
    };
    raw(
        &mut client,
        9001,
        json!({"type":"task.gated","id":task,"verdict":"rejected","reason":"old",
               "log":"x".repeat(120_000)}),
    );
    raw(
        &mut client,
        9002,
        json!({"type":"task.cancelled","id":task}),
    );
    raw(
        &mut client,
        9003,
        json!({"type":"task.gated","id":"not-a-number","verdict":"accepted"}),
    );
    raw(
        &mut client,
        9004,
        json!({"type":"task.gated","id":"99999999999999999999","verdict":"accepted"}),
    );
    raw(
        &mut client,
        9005,
        json!({"type":"legacy.imported","table":"mission_tasks","row":{"id":7}}),
    );

    // Drop the fold entirely, then migrate: the schema recreates it and the
    // backfill projects the whole existing log.
    client
        .batch_execute("drop table mission_task_stage_facts")
        .expect("drop fold");
    store.migrate().expect("upgrade migrate backfills");

    let valid = expected_fact_count(&mut client);
    let actual: i64 = client
        .query_one("select count(*) from mission_task_stage_facts", &[])
        .expect("count")
        .get(0);
    assert_eq!(actual, valid);
    // The assigned row plus the two valid raw task.% rows.
    assert_eq!(actual, 3);

    // The out-of-range and non-numeric ids are absent; legacy.imported too.
    let bad: i64 = client
        .query_one(
            "select count(*) from mission_task_stage_facts \
              where task_id = 99999999999999999999 or event_type = 'legacy.imported'",
            &[],
        )
        .expect("bad count")
        .get(0);
    assert_eq!(bad, 0);

    // The backfilled reads equal the legacy projection on the canonical
    // integer-id domain; the degenerate text/out-of-range keys are absent.
    let legacy = json_scalar(&mut client, LEGACY_LAST_GATES_CANONICAL, &[]);
    let folded = store.last_gates().expect("last gates after backfill");
    assert_eq!(legacy, folded);
    let keys: Vec<String> = folded
        .as_object()
        .expect("object")
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, vec![task.to_string()], "only the real task is keyed");
    assert!(folded.get("not-a-number").is_none());
    assert!(folded.get("99999999999999999999").is_none());

    // Re-applying the schema is idempotent: no duplicate rows.
    store.migrate().expect("re-migrate");
    let again: i64 = client
        .query_one("select count(*) from mission_task_stage_facts", &[])
        .expect("count again")
        .get(0);
    assert_eq!(again, actual, "backfill must be idempotent");
}

/// `spawn_control_refold` truncates and rebuilds the fold from the log, and
/// the rebuilt reads still equal the legacy projection.
#[test]
fn refold_rebuilds_stage_facts_exactly() {
    let (store, schema) = store("stage_facts_refold");
    let mut client = admin(&schema);
    let (_mission, task_a, task_b) = seed_corpus(&store, &mut client);

    let seeded: i64 = client
        .query_one("select count(*) from mission_task_stage_facts", &[])
        .expect("count")
        .get(0);
    assert_eq!(seeded, 14);

    // Corrupt a row and remove one event's fact to prove refold rebuilds.
    client
        .execute(
            "update mission_task_stage_facts set verdict = 'CORRUPT' where task_id = $1",
            &[&task_a],
        )
        .expect("corrupt");
    client
        .execute(
            "delete from mission_task_stage_facts where event_type = 'task.stolen'",
            &[],
        )
        .expect("delete one");
    let damaged: i64 = client
        .query_one("select count(*) from mission_task_stage_facts", &[])
        .expect("damaged count")
        .get(0);
    assert_eq!(damaged, seeded - 1);

    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");

    let rebuilt: i64 = client
        .query_one("select count(*) from mission_task_stage_facts", &[])
        .expect("rebuilt count")
        .get(0);
    assert_eq!(rebuilt, seeded, "refold rebuilds every fact");
    let corrupt: i64 = client
        .query_one(
            "select count(*) from mission_task_stage_facts where verdict = 'CORRUPT'",
            &[],
        )
        .expect("corrupt count")
        .get(0);
    assert_eq!(corrupt, 0, "refold restores the verdicts");

    // Every projection still matches the legacy log scan after the rebuild.
    for task in [task_a, task_b] {
        let legacy = json_scalar(&mut client, LEGACY_STAGES, &[&task.to_string()]);
        let folded = store.task_stages(task).expect("stages after refold");
        assert_eq!(legacy, folded, "stages drift after refold for {task}");
    }
    assert_eq!(
        json_scalar(&mut client, LEGACY_LAST_GATES, &[]),
        store.last_gates().expect("last gates after refold"),
        "LAST_GATES drift after refold"
    );
    assert_eq!(
        legacy_mission_rows(&mut client, FEATURE_PREDICATE),
        store.feature_missions().expect("features after refold"),
        "FEATURE_MISSIONS drift after refold"
    );

    // A second refold is stable.
    client
        .batch_execute("select spawn_control_refold()")
        .expect("second refold");
    let again: i64 = client
        .query_one("select count(*) from mission_task_stage_facts", &[])
        .expect("count again")
        .get(0);
    assert_eq!(again, seeded);
}

/// Least-privilege boundary: both `spawn_reader` and `spawn_supervisor` hold
/// read-only `SELECT` on `mission_task_stage_facts` (matching the supervisor's
/// existing `spawn_events` and `mission_tasks` grants so `LAST_GATES`,
/// `spawn mission show`, and `mission_rows!` work) and can call
/// `spawn_task_stages($1)`, while both are denied `DELETE` and `INSERT`.
#[test]
fn reader_and_supervisor_select_facts_read_only() {
    let (store, schema) = store("stage_facts_rbac");
    let mut admin_client = admin(&schema);
    let mission = store
        .mission_add("RBAC facts", &json!(["/data01/rbac-src"]), "human")
        .expect("mission");
    let task = store
        .task_assign(mission, "ephemeral", "w", "brief", "default")
        .expect("task");
    record(
        &mut admin_client,
        &json!({"type":"task.gated","id":task,"verdict":"accepted","class":"C"}),
    );

    for role in ["spawn_reader", "spawn_supervisor"] {
        let mut client = as_login(&schema, role);
        let n: i64 = client
            .query_one("select count(*) from mission_task_stage_facts", &[])
            .unwrap_or_else(|e| panic!("{role} selects the fold: {e}"))
            .get(0);
        assert!(n >= 1, "{role} should see seeded facts");

        let stages: Value = client
            .query_one("select spawn_task_stages($1)", &[&task])
            .unwrap_or_else(|e| panic!("{role} calls spawn_task_stages: {e}"))
            .get(0);
        assert!(stages.is_array(), "{role} stages must be an array");

        let del = client
            .execute("delete from mission_task_stage_facts", &[])
            .unwrap_err();
        assert_eq!(
            del.code(),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE),
            "{role} must be denied DELETE on the fold"
        );

        let ins = client
            .execute(
                "insert into mission_task_stage_facts (task_id, session_seq, event_type, recorded_at_ms) \
                 values ($1, 999999, 'task.gated', 0)",
                &[&task],
            )
            .unwrap_err();
        assert_eq!(
            ins.code(),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE),
            "{role} must be denied INSERT on the fold"
        );
    }
}
