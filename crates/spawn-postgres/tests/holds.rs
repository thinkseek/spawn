//! The owner's hold on a mission source (objective 034,
//! docs/fleet-architecture.md §10.3, "Landing: the owner's hold"): the hold,
//! the release and the expiry are records, and the `mission_source_holds`
//! table and each task's `held_by` are their fold.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::{ConnectOptions, PostgresStore};

mod common;
use common::{admin, store};

/// A main as a source's commit id.
const MAIN: &str = "1111111111111111111111111111111111111111";
const OTHER_MAIN: &str = "2222222222222222222222222222222222222222";

/// The control records of `kind`, oldest first, each with its event id and
/// time: `[{id, at_ms, record}]`.
fn records(client: &mut Client, kind: &str) -> Vec<Value> {
    client
        .query(
            "select jsonb_build_object('id', id, 'at_ms', recorded_at_ms,
                                       'record', kind -> 'detail' -> 'record')
               from spawn_events
              where session_id = 'session_control' and event_name = 'control.recorded'
                and kind -> 'detail' -> 'record' ->> 'type' = $1
              order by session_seq",
            &[&kind],
        )
        .expect("read the control records")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Every source record (`source.%`), by type.
fn source_types(client: &mut Client) -> Vec<String> {
    client
        .query(
            "select kind -> 'detail' -> 'record' ->> 'type' from spawn_events
              where session_id = 'session_control'
                and kind -> 'detail' -> 'record' ->> 'type' like 'source.%'
              order by session_seq",
            &[],
        )
        .expect("read the source records")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The holds table and every task's `held_by`, in a stable order.
fn folded(client: &mut Client) -> Value {
    client
        .query_one(
            "select jsonb_build_object(
               'holds', (select coalesce(jsonb_agg(to_jsonb(h) order by h.source), '[]')
                           from mission_source_holds h),
               'tasks', (select coalesce(jsonb_agg(jsonb_build_object('id', k.id, 'state', k.state,
                                                                      'held_by', k.held_by)
                                                   order by k.id), '[]')
                           from mission_tasks k))",
            &[],
        )
        .expect("read the fold")
        .get(0)
}

fn refold(client: &mut Client) {
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold the control stream");
}

/// Hold `source` as the owner's CLI does: under the landing lock.
fn hold(
    store: &PostgresStore,
    source: &str,
    main: &str,
    bound_s: i32,
    reason: Option<&str>,
) -> Value {
    let lock = store.source_hold_lock(source).expect("the landing lock");
    let held = store
        .source_hold(source, main, bound_s, reason)
        .expect("the hold");
    drop(lock);
    held
}

/// A gated mission on `source` with a task its gate accepted: `landing`.
fn landing_task(store: &PostgresStore, source: &str) -> (i64, i64) {
    let mission = store
        .mission_add("held work", &json!([source]), "human")
        .expect("add");
    store
        .mission_configure(mission, Some("/scenarios"), "gate", None, None)
        .expect("configure");
    let task = store
        .task_assign(mission, "ephemeral", "w", "brief", "default")
        .expect("assign");
    store.task_delivered(task, 1).expect("delivered");
    assert!(store.task_reported(task, "done").expect("reported"));
    store
        .integrator_record(&json!({"type": "task.gated", "id": task, "revision": 0,
                                    "verdict": "accepted", "base": MAIN, "candidate": "c1"}))
        .expect("accepted");
    (mission, task)
}

fn refusal<T: std::fmt::Debug>(result: Result<T, spawn_core::port::StoreError>) -> String {
    result.expect_err("refused").to_string()
}

#[test]
fn a_hold_is_the_owners_on_a_local_source_a_mission_names_with_a_bound() {
    let (store, schema) = store("holds_refused");
    let source = "/tmp/held.git";
    let remote = "https://example.invalid/held.git";
    for named in [source, remote] {
        store
            .mission_add("on it", &json!([named]), "human")
            .expect("add");
    }
    // A source no mission names, or one only a later mission source names.
    store
        .mission_add(
            "two sources",
            &json!(["/tmp/first.git", "/tmp/second.git"]),
            "human",
        )
        .expect("add");
    for (unnamed, why) in [
        ("/tmp/no-mission.git", "no mission names"),
        ("/tmp/second.git", "no mission names"),
        (remote, "remote"),
        ("relative/path.git", "a source is"),
    ] {
        let refused = refusal(store.source_hold_lock(unnamed));
        assert!(refused.contains(why), "{unnamed}: {refused}");
    }
    let mut client = admin(&schema);
    assert!(source_types(&mut client).is_empty(), "nothing was recorded");

    // A bad bound, a long reason or a main that is no commit: refused under
    // the lock, nothing recorded.
    let lock = store.source_hold_lock(source).expect("the lock");
    for bound in [0, -1, 86_401] {
        let refused = refusal(store.source_hold(source, MAIN, bound, None));
        assert!(
            refused.contains("SPAWN_SOURCE_HOLD_SECS"),
            "{bound}: {refused}"
        );
    }
    let long = "x".repeat(501);
    assert!(refusal(store.source_hold(source, MAIN, 60, Some(&long))).contains("500"));
    assert!(refusal(store.source_hold(source, "main", 60, None)).contains("commit"));
    drop(lock);
    // Not under the landing lock: refused.
    let refused = refusal(store.source_hold(source, MAIN, 60, None));
    assert!(refused.contains("landing lock"), "{refused}");
    assert!(source_types(&mut client).is_empty(), "nothing was recorded");

    // The supervisor's login is refused every command.
    let mut supervisor = common::as_login(&schema, "spawn_supervisor");
    for call in [
        "select spawn_source_hold_lock('/tmp/held.git')",
        "select spawn_source_hold('/tmp/held.git', '1111111111111111111111111111111111111111', 60, null)",
        "select spawn_source_release('/tmp/held.git')",
    ] {
        let refused = supervisor
            .batch_execute(call)
            .expect_err("the supervisor is refused");
        assert_eq!(
            refused.code(),
            Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
            "{call}: {refused}"
        );
    }
    // It reads the holds on the board.
    supervisor
        .batch_execute("select * from mission_source_holds")
        .expect("the supervisor reads the holds");
    drop(supervisor);
    assert!(source_types(&mut client).is_empty(), "nothing was recorded");
}

#[test]
fn the_store_writes_expires_ms_and_a_second_hold_renews_the_first() {
    let (store, schema) = store("holds_renewed");
    let source = "/tmp/renewed.git";
    let (_, task) = landing_task(&store, source);
    let first = hold(&store, source, MAIN, 10_800, Some("owner gate abc123"));
    let mut client = admin(&schema);
    let held = records(&mut client, "source.held");
    assert_eq!(held.len(), 1);
    let record = &held[0]["record"];
    assert_eq!(
        first["hold"], held[0]["id"],
        "the hold is its record's event id"
    );
    assert_eq!(record["source"], source);
    assert_eq!(record["main"], MAIN);
    assert_eq!(record["by"], "human");
    assert_eq!(record["bound_s"], 10_800);
    assert_eq!(record["reason"], "owner gate abc123");
    assert!(record["renews"].is_null(), "{record}");
    assert_eq!(
        record["expires_ms"].as_i64(),
        held[0]["at_ms"].as_i64().map(|at| at + 10_800_000),
        "its own time plus its bound"
    );
    assert_eq!(first["expires_ms"], record["expires_ms"]);
    assert_eq!(first["main"], MAIN);
    assert!(first["renews"].is_null());
    let first_hold = first["hold"].as_i64().expect("an id");
    let waited = store.task_held(task, first_hold, source).expect("held");
    assert_eq!(
        waited,
        records(&mut client, "task.held")[0]["id"].as_i64(),
        "the task waits behind the first"
    );

    // A second hold renews it: its own main, bound and expiry, `renews` the
    // first, and no release or expiry of the first.
    let second = hold(&store, source, OTHER_MAIN, 60, None);
    assert_eq!(second["renews"], first_hold);
    let held = records(&mut client, "source.held");
    assert_eq!(held.len(), 2);
    let record = &held[1]["record"];
    assert_eq!(record["renews"], first_hold);
    assert_eq!(record["main"], OTHER_MAIN);
    assert!(record.get("reason").is_none(), "no reason given: {record}");
    assert_eq!(
        record["expires_ms"].as_i64(),
        held[1]["at_ms"].as_i64().map(|at| at + 60_000)
    );
    assert_eq!(source_types(&mut client), ["source.held", "source.held"]);
    let fold = folded(&mut client);
    let holds = fold["holds"].as_array().expect("holds");
    assert_eq!(holds.len(), 1, "one active hold per source: {fold}");
    assert_eq!(holds[0]["hold"], second["hold"]);
    assert_eq!(holds[0]["main"], OTHER_MAIN);
    assert_eq!(holds[0]["by"], "human");
    assert_eq!(holds[0]["held_at_ms"], held[1]["at_ms"]);
    // The waiting task waits behind the new one once its landing says so.
    let second_hold = second["hold"].as_i64().expect("an id");
    assert!(
        store
            .task_held(task, second_hold, source)
            .expect("held")
            .is_some()
    );
    let board = store.mission_board(10).expect("board");
    assert_eq!(board["holds"][0]["waiting"], json!([task]));
    assert_eq!(board["missions"][0]["hold"], second_hold);
}

#[test]
fn a_release_ends_the_active_hold_and_with_none_records_nothing() {
    let (store, schema) = store("holds_released");
    let source = "/tmp/released.git";
    let (_, task) = landing_task(&store, source);
    let mut client = admin(&schema);
    let none = store
        .source_release(source)
        .expect("a release with no hold");
    assert_eq!(
        none,
        json!({"source": source, "released": null, "waiting": []})
    );
    assert!(source_types(&mut client).is_empty(), "nothing was recorded");

    let held = hold(&store, source, MAIN, 600, None);
    let id = held["hold"].as_i64().expect("an id");
    store.task_held(task, id, source).expect("held");
    let released = store.source_release(source).expect("the release");
    assert_eq!(
        released,
        json!({"source": source, "released": id, "waiting": [task]})
    );
    let record = &records(&mut client, "source.released")[0]["record"];
    assert_eq!(record["hold"], id);
    assert_eq!(record["source"], source);
    assert_eq!(record["by"], "human");
    assert_eq!(folded(&mut client)["holds"], json!([]));
    assert_eq!(store.active_hold(source).expect("read"), None);
    // The task waited behind it, and lands by the existing rules: still
    // `landing`, its `held_by` the hold it waited behind.
    assert_eq!(folded(&mut client)["tasks"][0]["held_by"], id);
    assert_eq!(folded(&mut client)["tasks"][0]["state"], "landing");

    let again = store.source_release(source).expect("a second release");
    assert!(again["released"].is_null());
    assert_eq!(
        source_types(&mut client),
        ["source.held", "source.released"]
    );
    // No hold is left to name in a `task.held`.
    assert!(store.task_held(task, id, source).is_err());
}

#[test]
fn a_hold_expires_by_record_only_once_the_database_clock_reached_it() {
    let (store, schema) = store("holds_expired");
    let source = "/tmp/expired.git";
    let (mission, task) = landing_task(&store, source);
    let mut client = admin(&schema);
    // Before its expires_ms (ten minutes after its record): refused.
    let first = hold(&store, source, MAIN, 600, None);
    let first_id = first["hold"].as_i64().expect("an id");
    assert!(refusal(store.hold_expired(source, first_id)).contains("expires at"));
    // Renewed with a bound of a second: the first is no longer the active
    // hold, and its expiry is refused whatever the clock says.
    let held = hold(&store, source, MAIN, 1, None);
    let id = held["hold"].as_i64().expect("an id");
    assert_eq!(held["renews"], first_id);
    assert!(refusal(store.hold_expired(source, first_id)).contains("not the active hold"));
    store.task_held(task, id, source).expect("held");
    // A hold that is not the active one: refused.
    assert!(refusal(store.hold_expired(source, id + 1000)).contains("not the active hold"));
    assert!(refusal(store.hold_expired("/tmp/other.git", id)).contains("not the active hold"));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let expired = store.hold_expired(source, id).expect("expired");
    let records = records(&mut client, "source.hold_expired");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["id"], expired);
    let record = &records[0]["record"];
    assert_eq!(record["hold"], id);
    assert_eq!(record["source"], source);
    assert_eq!(record["expires_ms"], held["expires_ms"]);
    assert_eq!(record["waiting"], json!([task]));
    assert!(
        records[0]["at_ms"].as_i64() >= held["expires_ms"].as_i64(),
        "recorded at or after its expires_ms"
    );
    assert_eq!(folded(&mut client)["holds"], json!([]));
    // Once: the hold is no longer active.
    assert!(refusal(store.hold_expired(source, id)).contains("not the active hold"));
    // The dispatcher's reading names the hold, its source and its waiting
    // task with its mission, until a digest carries its tag.
    let expiries = store.hold_expiries().expect("expiries");
    assert_eq!(expiries[0]["event_id"], expired);
    assert_eq!(expiries[0]["source"], source);
    assert_eq!(expiries[0]["bound_s"], 1);
    assert_eq!(expiries[0]["main"], MAIN);
    assert_eq!(
        expiries[0]["waiting"],
        json!([{"task": task, "mission": mission}])
    );
    client
        .execute(
            "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action,
                                         state, succeeded, created_at_ms)
             values ('spawn-dispatch', 'digest-1', 'agent_supervisor', 'session_supervisor',
                     jsonb_build_object('type', 'input', 'text', 'x',
                                        'tags', jsonb_build_array($1::text)),
                     'finished', true, 1)",
            &[&format!("missions source-hold-expired-{expired}")],
        )
        .expect("a digest that told it");
    assert_eq!(store.hold_expiries().expect("expiries"), json!([]));
}

#[test]
fn a_landing_waits_once_per_task_and_hold_and_the_fold_and_refold_agree() {
    let (store, schema) = store("holds_task_held");
    let source = "/tmp/task-held.git";
    let (mission, task) = landing_task(&store, source);
    // A task that is not landing is refused, whatever the hold.
    let other = store
        .task_assign(mission, "ephemeral", "w2", "brief", "default")
        .expect("assign");
    let held = hold(&store, source, MAIN, 600, Some("owner gate"));
    let id = held["hold"].as_i64().expect("an id");
    assert!(refusal(store.task_held(other, id, source)).contains("not waiting for task.held"));
    // Not the active hold, or not the task's source: refused.
    assert!(refusal(store.task_held(task, id + 1, source)).contains("not the active hold"));
    assert!(refusal(store.task_held(task, id, "/tmp/other.git")).contains("not the active hold"));
    let first = store.task_held(task, id, source).expect("held");
    assert!(first.is_some());
    assert_eq!(
        store.task_held(task, id, source).expect("again"),
        None,
        "once per task and hold"
    );
    // As a plain integrator record, the second is refused, not recorded.
    assert!(
        store
            .integrator_record(&json!({"type": "task.held", "id": task, "hold": id,
                                        "source": source}))
            .is_err()
    );
    let mut client = admin(&schema);
    assert_eq!(records(&mut client, "task.held").len(), 1);
    let stages = store.task_stages(task).expect("stages");
    assert_eq!(
        stages
            .as_array()
            .expect("stages")
            .iter()
            .filter_map(|stage| stage["stage"].as_str())
            .collect::<Vec<_>>(),
        ["assigned", "delivered", "reported", "gated", "held"]
    );

    let live = folded(&mut client);
    assert_eq!(live["tasks"][0]["held_by"], id);
    assert_eq!(live["tasks"][0]["state"], "landing");
    assert_eq!(live["holds"][0]["reason"], "owner gate");
    refold(&mut client);
    assert_eq!(
        folded(&mut client),
        live,
        "the refold rebuilds the holds and held_by"
    );

    // Renewed, released: the refold agrees at every end.
    let renewed = hold(&store, source, OTHER_MAIN, 600, None);
    store
        .task_held(task, renewed["hold"].as_i64().expect("id"), source)
        .expect("held behind the renewal");
    let live = folded(&mut client);
    refold(&mut client);
    assert_eq!(folded(&mut client), live);
    store.source_release(source).expect("release");
    let live = folded(&mut client);
    assert_eq!(live["holds"], json!([]));
    refold(&mut client);
    assert_eq!(folded(&mut client), live);
    // After the release the task lands as any other.
    store
        .integrator_record(&json!({"type": "task.landed", "id": task, "from": MAIN, "to": "c1"}))
        .expect("landed");
}

/// Hold through the R3 CAS twin under the same landing lock the CLI's
/// `hold_source` takes (`source_hold_lock` + `source_hold_if`).
fn hold_if(
    store: &PostgresStore,
    source: &str,
    main: &str,
    bound_s: i32,
    reason: Option<&str>,
    expect_unheld: bool,
    expect_hold: Option<i64>,
) -> Result<Value, spawn_core::port::StoreError> {
    let lock = store.source_hold_lock(source)?;
    let held = store.source_hold_if(source, main, bound_s, reason, expect_unheld, expect_hold);
    drop(lock);
    held
}

/// R3 P1-2: the atomic hold CAS state machine — `--if-unheld` acquire,
/// conflict on an already-held source (40001, nothing recorded), matching
/// `--expect-hold` renewal, stale expectation conflict (40001, nothing
/// recorded), exact-id release and stale-id skip that leaves the newer hold
/// intact.
#[allow(clippy::too_many_lines)] // one CAS state-machine scenario, ordered beat by beat
#[test]
fn source_hold_cas_acquire_conflict_renew_and_release() {
    let (store, schema) = store("holds_cas");
    let source = "/tmp/cas-held.git";
    let (_, task) = landing_task(&store, source);
    let mut client = admin(&schema);

    // No hold yet: the unheld expectation acquires and records the first hold.
    let first = hold_if(&store, source, MAIN, 600, Some("cas case 1"), true, None)
        .expect("if-unheld acquires");
    assert!(first["renews"].is_null(), "{first}");
    let id1 = first["hold"].as_i64().expect("hold id");
    assert_eq!(first["source"], source);
    assert_eq!(first["main"], MAIN);
    assert_eq!(source_types(&mut client), ["source.held"]);

    // Both expectations named: caller error 22023, before any CAS read.
    let both = hold_if(&store, source, MAIN, 600, None, true, Some(id1));
    let error = refusal(both);
    assert!(error.contains("22023"), "both expectations: {error}");
    assert_eq!(
        source_types(&mut client),
        ["source.held"],
        "nothing recorded"
    );

    // `--if-unheld` against the active hold: 40001 conflict, no record.
    let conflict = hold_if(&store, source, MAIN, 600, None, true, None);
    let error = refusal(conflict);
    assert!(
        error.contains("40001") && error.contains("CAS conflict"),
        "{error}"
    );
    assert_eq!(
        source_types(&mut client),
        ["source.held"],
        "the conflict records nothing"
    );
    assert_eq!(store.active_hold(source).expect("read"), Some(id1));

    // A stale `--expect-hold` (an id that is not the active one): 40001.
    let stale = hold_if(
        &store,
        source,
        OTHER_MAIN,
        600,
        None,
        false,
        Some(id1 + 999),
    );
    let error = refusal(stale);
    assert!(error.contains("40001"), "stale renewal: {error}");
    assert_eq!(
        source_types(&mut client),
        ["source.held"],
        "stale renewal records nothing"
    );
    assert_eq!(store.active_hold(source).expect("read"), Some(id1));

    // The matching expectation renews atomically: the new hold names id1 as
    // `renews` and becomes the active row.
    let second = hold_if(
        &store,
        source,
        OTHER_MAIN,
        60,
        Some("cas renewal"),
        false,
        Some(id1),
    )
    .expect("matching expect-hold renews");
    let id2 = second["hold"].as_i64().expect("new hold id");
    assert_ne!(id2, id1);
    assert_eq!(second["renews"], id1, "{second}");
    assert_eq!(second["main"], OTHER_MAIN);
    assert_eq!(source_types(&mut client), ["source.held", "source.held"]);
    assert_eq!(store.active_hold(source).expect("read"), Some(id2));
    store
        .task_held(task, id2, source)
        .expect("the task waits behind id2");

    // Releasing with the OLD id skips: the envelope names the newer active
    // hold, records no release, and id2 stays active.
    let skipped = store
        .source_release_if(source, Some(id1))
        .expect("stale release is an envelope, not an error");
    assert_eq!(
        skipped,
        json!({"source": source, "released": null, "waiting": [],
               "skipped_active_hold": id2}),
        "{skipped}"
    );
    assert_eq!(
        source_types(&mut client),
        ["source.held", "source.held"],
        "no release record"
    );
    assert_eq!(
        store.active_hold(source).expect("read"),
        Some(id2),
        "the newer hold survives"
    );
    assert_eq!(folded(&mut client)["holds"].as_array().unwrap().len(), 1);

    // Releasing with the exact active id releases and aggregates the waiting
    // task, exactly like the unconditional release.
    let released = store
        .source_release_if(source, Some(id2))
        .expect("matching release");
    assert_eq!(
        released,
        json!({"source": source, "released": id2, "waiting": [task]}),
        "{released}"
    );
    assert_eq!(
        source_types(&mut client),
        ["source.held", "source.held", "source.released"]
    );
    assert_eq!(store.active_hold(source).expect("read"), None);
    assert_eq!(folded(&mut client)["holds"], json!([]));

    // A CAS release with no expectation on an empty source is the null
    // envelope and records nothing.
    let empty = store.source_release_if(source, None).expect("null release");
    assert_eq!(
        empty,
        json!({"source": source, "released": null, "waiting": []})
    );
    assert_eq!(
        source_types(&mut client),
        ["source.held", "source.held", "source.released"],
        "the empty release records nothing"
    );
}

/// R3 P1-2: the two CAS functions are owner-only: the node gateway login
/// (which has no EXECUTE grant and is not the owner) is refused 42501 on
/// both, exactly as the supervisor is on the unconditional twins.
#[test]
fn source_cas_functions_deny_the_node_gateway() {
    let (store, schema) = store("holds_cas_gateway");
    let source = "/tmp/cas-gateway.git";
    store
        .mission_add("cas gateway", &json!([source]), "human")
        .expect("add the mission naming the source");
    // The owner can call them (the hold path needs the landing lock first;
    // the release twin needs none) — the functions exist and are wired.
    let none = store
        .source_release_if(source, None)
        .expect("owner release_if");
    assert_eq!(none["released"], Value::Null);

    let mut gateway = common::as_login(&schema, "spawn_node_gateway");
    for call in [
        "select spawn_source_hold_if('/tmp/cas-gateway.git', \
         '1111111111111111111111111111111111111111', 60, null, true, null)",
        "select spawn_source_hold_if('/tmp/cas-gateway.git', \
         '1111111111111111111111111111111111111111', 60, null, false, 7)",
        "select spawn_source_release_if('/tmp/cas-gateway.git', 7)",
        "select spawn_source_release_if('/tmp/cas-gateway.git', null)",
    ] {
        let refused = gateway
            .batch_execute(call)
            .expect_err("the gateway is refused the CAS function");
        assert_eq!(
            refused.code(),
            Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
            "{call}: {refused}"
        );
    }
    drop(gateway);
    // The audit's catalog query (run separately in the gate matrix) confirms
    // zero EXECUTE grants on the two CAS functions to PUBLIC and the
    // gateway role; here the call itself is the 42501 proof.
}

/// R4-3: on a schema where the R3 CAS twins do not exist (the staged-binary
/// rollout against a pre-PR-B database, SQLSTATE 42883), the store's Rust
/// transactional fallback must reproduce the twin's CAS state machine beat
/// for beat over the old `spawn_source_hold` / `spawn_source_release`
/// primitives: acquire, both-flags 22023, unheld conflict 40001, stale
/// renewal 40001, matching renewal, stale-id skip envelope, exact release
/// with the waiting task, and the empty null envelope.
#[allow(clippy::too_many_lines)] // one fallback parity scenario, ordered beat by beat
#[test]
fn source_hold_cas_fallback_matches_the_sql_twins_when_undefined() {
    let (store, schema) = store("holds_cas_fallback");
    let source = "/tmp/cas-fallback.git";
    let (_, task) = landing_task(&store, source);
    let mut client = admin(&schema);
    client
        .batch_execute(
            "drop function spawn_source_hold_if(text, text, integer, text, boolean, bigint);
             drop function spawn_source_release_if(text, bigint)",
        )
        .expect("the R3 CAS twins are absent on the old schema");
    // The drop itself proves the signatures matched; the catalog now has no
    // `_if` hold/release functions, so the store's first calls see 42883.
    let missing: i64 = client
        .query_one(
            "select count(*) from pg_proc p join pg_namespace n on n.oid = p.pronamespace \
             where n.nspname = current_schema() and p.proname in \
             ('spawn_source_hold_if', 'spawn_source_release_if')",
            &[],
        )
        .expect("count the twins")
        .get(0);
    assert_eq!(missing, 0, "both CAS twins were dropped");

    // No hold yet: the fallback's unheld expectation acquires and records.
    let first = hold_if(
        &store,
        source,
        MAIN,
        600,
        Some("fallback case 1"),
        true,
        None,
    )
    .expect("fallback if-unheld acquires");
    assert!(first["renews"].is_null(), "{first}");
    let id1 = first["hold"].as_i64().expect("hold id");
    assert_eq!(first["source"], source);
    assert_eq!(first["main"], MAIN);
    assert_eq!(source_types(&mut client), ["source.held"]);

    // Both expectations: the fallback's 22023 caller error, nothing recorded.
    let both = hold_if(&store, source, MAIN, 600, None, true, Some(id1));
    let error = refusal(both);
    assert!(error.contains("22023"), "both expectations: {error}");
    assert_eq!(
        source_types(&mut client),
        ["source.held"],
        "nothing recorded"
    );

    // `--if-unheld` against the active hold: fallback 40001 conflict.
    let conflict = hold_if(&store, source, MAIN, 600, None, true, None);
    let error = refusal(conflict);
    assert!(
        error.contains("40001") && error.contains("CAS conflict"),
        "{error}"
    );
    assert_eq!(source_types(&mut client), ["source.held"]);
    assert_eq!(store.active_hold(source).expect("read"), Some(id1));

    // A stale `--expect-hold`: fallback 40001, no record.
    let stale = hold_if(
        &store,
        source,
        OTHER_MAIN,
        600,
        None,
        false,
        Some(id1 + 999),
    );
    let error = refusal(stale);
    assert!(error.contains("40001"), "stale renewal: {error}");
    assert_eq!(source_types(&mut client), ["source.held"]);
    assert_eq!(store.active_hold(source).expect("read"), Some(id1));

    // The matching expectation renews through the old primitive in the tx.
    let second = hold_if(
        &store,
        source,
        OTHER_MAIN,
        60,
        Some("fallback renewal"),
        false,
        Some(id1),
    )
    .expect("matching expect-hold renews via fallback");
    let id2 = second["hold"].as_i64().expect("new hold id");
    assert_ne!(id2, id1);
    assert_eq!(second["renews"], id1, "{second}");
    assert_eq!(second["main"], OTHER_MAIN);
    assert_eq!(source_types(&mut client), ["source.held", "source.held"]);
    assert_eq!(store.active_hold(source).expect("read"), Some(id2));
    store
        .task_held(task, id2, source)
        .expect("the task waits behind id2");

    // Releasing with the OLD id via the fallback skips and preserves id2.
    let skipped = store
        .source_release_if(source, Some(id1))
        .expect("stale release is an envelope, not an error");
    assert_eq!(
        skipped,
        json!({"source": source, "released": null, "waiting": [],
               "skipped_active_hold": id2}),
        "{skipped}"
    );
    assert_eq!(
        source_types(&mut client),
        ["source.held", "source.held"],
        "no release record"
    );
    assert_eq!(
        store.active_hold(source).expect("read"),
        Some(id2),
        "the newer hold survives"
    );
    assert_eq!(folded(&mut client)["holds"].as_array().unwrap().len(), 1);

    // Exact-id release through the fallback aggregates the waiting task.
    let released = store
        .source_release_if(source, Some(id2))
        .expect("matching release via fallback");
    assert_eq!(
        released,
        json!({"source": source, "released": id2, "waiting": [task]}),
        "{released}"
    );
    assert_eq!(
        source_types(&mut client),
        ["source.held", "source.held", "source.released"]
    );
    assert_eq!(store.active_hold(source).expect("read"), None);
    assert_eq!(folded(&mut client)["holds"], json!([]));

    // CAS release with no expectation on an empty source: null envelope.
    let empty = store.source_release_if(source, None).expect("null release");
    assert_eq!(
        empty,
        json!({"source": source, "released": null, "waiting": []})
    );
    assert_eq!(
        source_types(&mut client),
        ["source.held", "source.held", "source.released"],
        "the empty release records nothing"
    );
}

/// R5-1: on a schema where the R3 CAS twins are dropped (the staged-binary
/// rollout against a pre-PR-B database, 42883 dispatch into the Rust
/// fallback), the fallback opens its transaction in the SQL order — L0
/// `spawn_lock_migrate_shared()` first, then L2 `(1399957402, 0)`, then the
/// owner caller check. A restricted supervisor login is refused with 42501
/// at the L0 helper before any hold read: the raw helper call is 42501, and
/// supervisor `PostgresStore` calls to unconditional release, stale-id
/// release and hold-if all surface `42501`, while the owner's seeded hold
/// stays readable on the supervisor's SELECT grant.
#[test]
fn r5_fallback_supervisor_refused_at_migrate_shared_before_hold_reads() {
    let (store, schema) = store("holds_r5_supervisor_42501");
    let source = "/tmp/r5-supervisor.git";
    landing_task(&store, source);
    let mut client = admin(&schema);
    client
        .batch_execute(
            "drop function spawn_source_hold_if(text, text, integer, text, boolean, bigint);
             drop function spawn_source_release_if(text, bigint)",
        )
        .expect("the R3 CAS twins are absent on the old schema");

    // The owner seeds one active hold through the reordered fallback.
    let seeded = hold_if(&store, source, MAIN, 600, Some("r5 owner seed"), true, None)
        .expect("owner seeds the hold via fallback");
    let id1 = seeded["hold"].as_i64().expect("hold id");

    // The supervisor role has no EXECUTE on the L0 migration-lock helper
    // (revoked from PUBLIC, absent from its grant allow-list): the fallback's
    // very first statement is a 42501.
    let mut supervisor = common::as_login(&schema, "spawn_supervisor");
    let helper_error = supervisor
        .query_one("select spawn_lock_migrate_shared()", &[])
        .expect_err("the supervisor cannot take the migrate shared lock");
    assert_eq!(
        helper_error.code(),
        Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE),
        "{helper_error}"
    );
    drop(supervisor);

    // A supervisor PostgresStore reaches the same fallback (twins absent)
    // and is refused on every CAS entry — including the None/stale release
    // paths that in R4 could return an envelope after only a table read.
    let sup_url = spawn_postgres::role_url_with_passfile(
        &common::schema_url(&schema),
        "spawn_supervisor",
        None,
    )
    .expect("the supervisor role URL");
    let sup_store = PostgresStore::connect_with_options(&sup_url, &ConnectOptions::default())
        .expect("the supervisor store connects");
    for refused in [
        refusal(sup_store.source_release_if(source, None)),
        refusal(sup_store.source_release_if(source, Some(id1 + 999))),
        refusal(sup_store.source_hold_if(source, MAIN, 60, None, true, None)),
    ] {
        assert!(refused.contains("42501"), "{refused}");
    }
    // The supervisor may still read the board: the owner hold survived all
    // the refused calls untouched.
    assert_eq!(
        sup_store
            .active_hold(source)
            .expect("supervisor reads the hold"),
        Some(id1)
    );
    drop(sup_store);
    assert_eq!(
        store.active_hold(source).expect("owner reads the hold"),
        Some(id1)
    );
    assert_eq!(source_types(&mut client), ["source.held"]);
}

/// R5-1: the hold fallback validates in the exact precedence of the SQL
/// twin `spawn_source_hold_if` BEFORE the active-hold read and CAS conflict.
/// A stale expectation paired with an invalid bound/main/reason therefore
/// yields the argument's 22023, never the conflict's 40001; every failed
/// beat rolls back with zero records. The landing-lock predicate is checked
/// too: a direct `source_hold_if` without `source_hold_lock` is refused.
#[allow(clippy::too_many_lines)] // ordered precedence beats, one per SQL check
#[test]
fn r5_fallback_validation_precedence_is_22023_before_40001() {
    let (store, schema) = store("holds_r5_precedence");
    let source = "/tmp/r5-precedence.git";
    landing_task(&store, source);
    let mut client = admin(&schema);
    client
        .batch_execute(
            "drop function spawn_source_hold_if(text, text, integer, text, boolean, bigint);
             drop function spawn_source_release_if(text, bigint)",
        )
        .expect("the R3 CAS twins are absent on the old schema");

    let seeded = hold_if(
        &store,
        source,
        MAIN,
        600,
        Some("r5 precedence seed"),
        true,
        None,
    )
    .expect("owner seeds the active hold");
    let id1 = seeded["hold"].as_i64().expect("hold id");

    // Stale expectation + out-of-range bounds: the bound check (precedence 4)
    // beats the CAS conflict (after the read), so 22023 with the value and
    // no 40001 anywhere in the rendered error.
    for (bound, value) in [(0_i32, "0"), (86_401_i32, "86401"), (-1_i32, "-1")] {
        let error = refusal(hold_if(
            &store,
            source,
            MAIN,
            bound,
            None,
            false,
            Some(id1 + 999),
        ));
        assert!(
            error.contains("SPAWN_SOURCE_HOLD_SECS") && error.contains("22023"),
            "bound {bound}: {error}"
        );
        assert!(
            error.contains(&format!("not {value}")),
            "bound {bound}: {error}"
        );
        assert!(
            !error.contains("40001"),
            "bound {bound} must not reach CAS: {error}"
        );
    }

    // Bad mains (precedence 3), each with the stale expectation that would
    // otherwise be a 40001 conflict: non-hex text, uppercase hex, 41 chars,
    // and valid hex but the wrong length (8).
    for bad_main in ["not-a-commit", &"A".repeat(40), &"a".repeat(41), "deadbeef"] {
        let error = refusal(hold_if(
            &store,
            source,
            bad_main,
            600,
            None,
            false,
            Some(id1 + 999),
        ));
        assert!(
            error.contains("full commit id") && error.contains("22023"),
            "main {bad_main}: {error}"
        );
        assert!(
            !error.contains("40001"),
            "main {bad_main} must not reach CAS: {error}"
        );
    }

    // A 501-character reason (precedence 5) with a stale expectation: the
    // count is rendered, matching SQL `length(p_reason)`.
    let long_reason = "x".repeat(501);
    let error = refusal(hold_if(
        &store,
        source,
        MAIN,
        600,
        Some(&long_reason),
        false,
        Some(id1 + 999),
    ));
    assert!(
        error.contains("reason is at most 500")
            && error.contains("not 501")
            && error.contains("22023"),
        "long reason: {error}"
    );
    assert!(
        !error.contains("40001"),
        "long reason must not reach CAS: {error}"
    );

    // Both expectations (precedence 6) with otherwise valid arguments keeps
    // the exact caller-error text and code.
    let both = refusal(hold_if(&store, source, MAIN, 600, None, true, Some(id1)));
    assert!(
        both.contains("mutually exclusive") && both.contains("22023"),
        "{both}"
    );

    // Every beat above failed before the write: the seeded hold is the only
    // source record and id1 is still active.
    assert_eq!(source_types(&mut client), ["source.held"]);
    assert_eq!(store.active_hold(source).expect("read"), Some(id1));

    // Without the landing lock (no `source_hold_lock` guard), the fallback's
    // L1 predicate refuses before any validation that needs the lock.
    let no_lock = refusal(store.source_hold_if(source, MAIN, 60, None, true, None));
    assert!(no_lock.contains("landing lock"), "{no_lock}");
    assert_eq!(source_types(&mut client), ["source.held"]);
    assert_eq!(store.active_hold(source).expect("read"), Some(id1));

    // A 64-hex main (40 + 24 suffix) passes the fallback grammar and the old
    // primitive's identical regex; the matching expectation renews id1.
    let main64 = format!("{MAIN}{}", "3".repeat(24));
    let renewed = hold_if(
        &store,
        source,
        &main64,
        600,
        Some("r5 64-hex main"),
        false,
        Some(id1),
    )
    .expect("a 64-hex main renews through the fallback");
    let id2 = renewed["hold"].as_i64().expect("new hold id");
    assert_ne!(id2, id1);
    assert_eq!(renewed["main"], main64);
    assert_eq!(renewed["renews"], id1);
    assert_eq!(source_types(&mut client), ["source.held", "source.held"]);
    assert_eq!(store.active_hold(source).expect("read"), Some(id2));
}

/// R5-1 runtime lock order: a separate owner session holding the L0 pair
/// `(1399957400, <schema-oid key>)` EXCLUSIVELY parks the fallback's first
/// statement (`spawn_lock_migrate_shared` requests the shared L0) on a
/// `granted=f` wait row. While parked, the worker backend has NO row for the
/// L2 control lock `(1399957402, 0)` — proving L0 is acquired before L2 in the
/// Rust fallback exactly as `lock_order_guard` audits for schema.sql.
/// Committing the blocker releases L0; the fallback then completes the
/// empty-source release as the null envelope.
#[test]
fn r5_fallback_acquires_migrate_shared_before_control_lock_at_runtime() {
    let (store, schema) = store("holds_r5_lock_order");
    let source = "/tmp/r5-lock-order.git";
    landing_task(&store, source);
    let mut poller = admin(&schema);
    poller
        .batch_execute(
            "drop function spawn_source_hold_if(text, text, integer, text, boolean, bigint);
             drop function spawn_source_release_if(text, bigint)",
        )
        .expect("the R3 CAS twins are absent on the old schema");

    // The schema-oid-derived L0 key the migrate helper computes (same
    // expression as schema.sql), evaluated without taking the lock.
    let ns_key: i32 = poller
        .query_one(
            "select (
                (quote_ident(current_schema())::regnamespace)::oid::bigint
                - case when (quote_ident(current_schema())::regnamespace)::oid::bigint >= 2147483648
                       then 4294967296 else 0 end
            )::integer",
            &[],
        )
        .expect("compute the schema L0 key")
        .get(0);

    // A second owner session holds the L0 pair exclusively (the migrate
    // transaction's own lock shape), so the fallback's L0 shared request
    // blocks at statement one.
    let mut blocker = admin(&schema);
    blocker
        .batch_execute(&format!(
            "begin; select pg_advisory_xact_lock(1399957400, {ns_key})"
        ))
        .expect("the blocker holds exclusive L0");
    let blocker_pid: i32 = blocker
        .query_one("select pg_backend_pid()", &[])
        .expect("the blocker's pid")
        .get(0);

    // Probe while the worker is parked, then release the blocker and join
    // BEFORE asserting: a probe failure must fail the test, never leave the
    // scope joining a worker that is waiting on a blocker this thread still
    // holds (an open idle-in-transaction blocker would also park a parallel
    // `create index concurrently` migration of another case).
    let (waiter_pid, l2_count, worker_outcome) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| store.source_release_if(source, None));

        // Wait for the fallback's waiting L0 row (a waiter that is not the
        // blocker itself). pg_locks.classid/objid are `oid` (unsigned); bind
        // the schema key as bigint and cast the columns, exactly as
        // recovery.rs's bridge_lock_holders does.
        let mut found_pid: Option<i32> = None;
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(25));
            let rows = poller
                .query(
                    "select pid from pg_locks
                      where locktype = 'advisory' and granted = false
                        and classid::bigint = 1399957400
                        and objid::bigint = $1 and objsubid = 2",
                    &[&i64::from(ns_key)],
                )
                .expect("poll the waiting L0 rows");
            for row in &rows {
                let pid: i32 = row.get(0);
                if pid != blocker_pid {
                    found_pid = Some(pid);
                }
            }
            if found_pid.is_some() {
                break;
            }
        }

        // The L2 control lock must not have been requested yet on that
        // backend: the runtime proof of the L0-before-L2 order. Measure it
        // while the worker is still parked on L0.
        let l2_count: i64 = match found_pid {
            Some(waiter) => poller
                .query_one(
                    "select count(*) from pg_locks
                      where locktype = 'advisory' and pid = $1
                        and classid::bigint = 1399957402
                        and objid::bigint = 0 and objsubid = 2",
                    &[&waiter],
                )
                .expect("count the waiter's L2 rows")
                .get(0),
            None => -1,
        };

        // Release the blocker: its transaction-scoped advisory locks go with
        // the commit, and the worker proceeds through L0 -> L2 -> the null
        // release envelope.
        blocker
            .batch_execute("commit")
            .expect("commit the L0 blocker");
        let outcome = worker.join();
        (found_pid, l2_count, outcome)
    });

    let waiter_pid = waiter_pid.expect("the fallback blocked on the L0 wait row");
    assert_eq!(
        l2_count, 0,
        "waiter pid {waiter_pid} must wait on L0 before requesting the L2 control lock"
    );
    let envelope = worker_outcome
        .expect("the fallback worker thread finished")
        .expect("the fallback release succeeds after L0 frees");
    assert_eq!(
        envelope,
        json!({"source": source, "released": Value::Null, "waiting": []}),
        "no hold exists: the empty release is the null envelope"
    );
}
