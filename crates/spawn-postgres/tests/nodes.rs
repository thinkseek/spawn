//! The nodes (multi-host P1), through the real store: `spawn_node_record`
//! records the owner's join, drain, undrain and removal and the loop's
//! heartbeat, lost and back of the current join, and refuses the rest with
//! nothing recorded; the reads give each node's state from one seek per
//! fact; and the records stay outside the control fold.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); each case runs
//! in a schema of its own.

use std::time::{Duration, Instant};

use postgres::error::SqlState;
use serde_json::{Value, json};

mod common;
use common::{Schema, admin, as_login, schema_url, store};

fn joined(name: &str, ssh: &str) -> Value {
    json!({
        "type": "node.joined", "name": name, "ssh": ssh, "note": "P1 test node",
        "arch": "aarch64", "os": "GNU/Linux", "kernel": "7.2.12", "cores": 10,
        "cpu_max": "600000 100000", "mem_total": 18_903_552_000_u64,
        "mem_max": null, "disk_free": 220_324_995_072_u64,
        "gpu": null, "exit_country": null,
    })
}

fn beat(join: i64) -> Value {
    json!({"type": "node.heartbeat", "name": "runner", "join": join, "load1": 7.6,
           "mem_available": 7_272_091_648_u64, "disk_free": 220_324_995_072_u64})
}

/// The node records the log holds, and those of them in the fold's stream.
fn counts(client: &mut postgres::Client) -> (i64, i64) {
    let row = client
        .query_one(
            "select count(*) filter (where event_name = 'node.recorded'),
                    count(*) filter (where event_name = 'control.recorded'
                                       and kind -> 'detail' -> 'record' ->> 'type' like 'node.%')
               from spawn_events where session_id = 'session_control'",
            &[],
        )
        .expect("count");
    (row.get(0), row.get(1))
}

fn only(store: &spawn_postgres::PostgresStore) -> Value {
    let nodes = store.nodes().expect("the nodes");
    assert_eq!(nodes.as_array().map(Vec::len), Some(1), "{nodes}");
    nodes[0].clone()
}

#[test]
#[allow(clippy::too_many_lines)]
fn a_node_joins_once_beats_is_lost_and_back_drains_and_is_removed() {
    let (store, schema) = store("nodes_lifecycle");
    let mut client = admin(&schema);
    assert_eq!(store.nodes().expect("the nodes"), json!([]));

    // Only the owner records.
    for login in ["spawn_supervisor", "spawn_reader"] {
        let error = as_login(&schema, login)
            .query_one(
                "select spawn_node_record($1)",
                &[&joined("runner", "spawn-runner")],
            )
            .expect_err("not the owner");
        assert_eq!(
            error.code(),
            Some(&SqlState::INSUFFICIENT_PRIVILEGE),
            "{login}: {error}"
        );
    }
    // What is refused before any join: a destination ssh would read as an
    // option, a password, a port out of range, a join missing a fact, a
    // record of a node not joined.
    let mut short = joined("runner", "spawn-runner");
    short.as_object_mut().expect("an object").remove("cores");
    for (record, why) in [
        (joined("runner", "-oProxyCommand=sh"), "ssh destination"),
        (joined("runner", "user:pw@host"), "ssh destination"),
        (joined("runner", "ssh://host:70000"), "ssh destination"),
        (joined("-x", "spawn-runner"), "name"),
        (short, "cores"),
        (
            json!({"type": "node.drained", "name": "runner"}),
            "not joined",
        ),
        (beat(1), "not joined"),
    ] {
        let error = store.node_record(&record).expect_err(why);
        assert!(error.to_string().contains(why), "{why}: {error}");
    }
    assert_eq!(counts(&mut client), (0, 0));

    let join = store
        .node_record(&joined("runner", "spawn-runner"))
        .expect("joined");
    let node = only(&store);
    assert_eq!(
        (
            &node["join"],
            &node["ssh"],
            &node["state"],
            &node["heartbeat"],
            &node["lost_since_ms"]
        ),
        (
            &json!(join),
            &json!("spawn-runner"),
            &json!("live"),
            &Value::Null,
            &Value::Null
        )
    );
    let error = store
        .node_record(&joined("runner", "other"))
        .expect_err("again");
    assert!(error.to_string().contains("joined already"), "{error}");

    // The loop's records name the current join, and their numbers.
    let at = store.node_record(&beat(join)).expect("a heartbeat");
    assert!(at > join);
    assert_eq!(only(&store)["heartbeat"]["load1"], 7.6);
    for (record, why) in [
        (
            json!({"type": "node.heartbeat", "name": "runner", "join": join}),
            "load1 is a number at least 0",
        ),
        (with(beat(join), "load1", json!(-1)), "load1"),
        (
            json!({"type": "node.heartbeat", "name": "runner", "load1": 1,
                "mem_available": 1, "disk_free": 1}),
            "stale probe",
        ),
        (
            json!({"type": "node.back", "name": "runner", "join": join, "down_ms": 1}),
            "not lost",
        ),
        (
            json!({"type": "node.lost", "name": "runner", "join": join}),
            "silent_ms",
        ),
    ] {
        let error = store.node_record(&record).expect_err(why);
        assert!(error.to_string().contains(why), "{why}: {error}");
    }

    // Lost once, back once; lost before drained.
    store
        .node_record(&json!({"type": "node.lost", "name": "runner", "join": join,
                              "last_seen_ms": null, "silent_ms": 60_000, "error": "x"}))
        .expect("lost");
    store
        .node_record(&json!({"type": "node.drained", "name": "runner"}))
        .expect("drained");
    let node = only(&store);
    assert_eq!(node["state"], "lost");
    assert!(node["lost_since_ms"].is_i64(), "{node}");
    let error = store
        .node_record(&json!({"type": "node.lost", "name": "runner", "join": join,
                              "last_seen_ms": 1, "silent_ms": 1, "error": null}))
        .expect_err("lost twice");
    assert!(error.to_string().contains("lost already"), "{error}");
    store
        .node_record(&json!({"type": "node.back", "name": "runner", "join": join, "down_ms": null}))
        .expect("back");
    let node = only(&store);
    assert_eq!(
        (&node["state"], &node["lost_since_ms"]),
        (&json!("drained"), &Value::Null)
    );
    assert!(
        store
            .node_record(&json!({"type": "node.drained", "name": "runner"}))
            .is_err()
    );
    store
        .node_record(&json!({"type": "node.undrained", "name": "runner"}))
        .expect("undrained");
    assert_eq!(only(&store)["state"], "live");

    // Removed: off the list, nothing more of it, and the name joins again
    // from nothing. The reader login reads the list.
    store
        .node_record(&json!({"type": "node.removed", "name": "runner"}))
        .expect("removed");
    assert_eq!(store.nodes().expect("the nodes"), json!([]));
    assert!(
        store
            .node_record(&json!({"type": "node.removed", "name": "runner"}))
            .is_err()
    );
    let again = store
        .node_record(&joined("runner", "ssh://ckl@spawn-runner:22"))
        .expect("joined again");
    let node = only(&store);
    assert_eq!(
        (&node["join"], &node["heartbeat"], &node["state"]),
        (&json!(again), &Value::Null, &json!("live"))
    );
    let url =
        spawn_postgres::role_url_with_passfile(&common::schema_url(&schema), "spawn_reader", None)
            .expect("the reader's URL");
    let reader = spawn_postgres::PostgresStore::connect_with_options(
        &url,
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the reader connects");
    assert_eq!(reader.nodes().expect("read")[0]["name"], "runner");
}

/// `record` with `key` set to `value`.
fn with(mut record: Value, key: &str, value: Value) -> Value {
    record[key] = value;
    record
}

/// Issue #555: a node record in the log never stops a global reader (the
/// Bridge, the Observer): `read_global` decodes it as a control-session
/// event, the node's facts as written.
#[test]
fn the_global_log_decodes_node_records_as_control_session_events() {
    use spawn_core::event::{EventKind, GlobalPosition};
    use spawn_core::port::EventLog;

    let (store, _schema) = store("nodes_read_global");
    let join = store
        .node_record(&joined("runner", "spawn-runner"))
        .expect("joined");
    let at = store.node_record(&beat(join)).expect("a heartbeat");
    let records = store
        .read_global(GlobalPosition(0), 1000)
        .expect("the whole log decodes");
    let nodes: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event.kind {
            EventKind::NodeRecorded { record: fact } => Some((record, fact)),
            _ => None,
        })
        .collect();
    assert_eq!(nodes.len(), 2, "{records:?}");
    for (record, _) in &nodes {
        assert_eq!(record.event.session_id.as_str(), "session_control");
        assert!(record.event.kind.is_control());
        assert_eq!(record.event.kind.name(), "node.recorded");
    }
    assert_eq!(
        (
            nodes[0].0.position.0,
            &nodes[0].1["type"],
            &nodes[0].1["name"]
        ),
        (
            u64::try_from(join).expect("an id"),
            &json!("node.joined"),
            &json!("runner")
        )
    );
    assert_eq!(
        (
            nodes[1].0.position.0,
            &nodes[1].1["type"],
            &nodes[1].1["join"]
        ),
        (
            u64::try_from(at).expect("an id"),
            &json!("node.heartbeat"),
            &json!(join)
        )
    );
    // A reader resuming between the two takes the heartbeat alone.
    let rest = store
        .read_global(nodes[0].0.position, 1000)
        .expect("the rest decodes");
    assert!(
        rest.iter()
            .any(|record| matches!(record.event.kind, EventKind::NodeRecorded { .. })),
        "{rest:?}"
    );
}

#[test]
fn a_probe_of_a_removed_join_records_nothing_for_the_next_one() {
    let (store, schema) = store("nodes_rejoin");
    let mut client = admin(&schema);
    let old = store
        .node_record(&joined("runner", "old-host"))
        .expect("joined");
    store
        .node_record(&json!({"type": "node.lost", "name": "runner", "join": old,
                              "last_seen_ms": 5, "silent_ms": 60_000, "error": null}))
        .expect("lost");
    store
        .node_record(&json!({"type": "node.removed", "name": "runner"}))
        .expect("removed");
    let new = store
        .node_record(&joined("runner", "new-host"))
        .expect("joined again");
    let before = counts(&mut client);
    // The old endpoint's pending probe answers, or fails, after the rejoin.
    for record in [
        beat(old),
        json!({"type": "node.back", "name": "runner", "join": old, "down_ms": 1}),
        json!({"type": "node.lost", "name": "runner", "join": old,
               "last_seen_ms": 5, "silent_ms": 60_000, "error": null}),
    ] {
        let error = store.node_record(&record).expect_err("a stale probe");
        assert!(error.to_string().contains("stale probe"), "{error}");
    }
    assert_eq!(counts(&mut client), before, "nothing recorded");
    let members = store.node_members().expect("members");
    assert_eq!(
        members,
        json!([{"name": "runner", "ssh": "new-host", "transport": "ssh", "endpoint": "new-host",
                "via": [], "mode": "direct", "join": new, "lost": null, "beat_ms": null}]),
        "the old join's loss is not the new one's"
    );
    store
        .node_record(&beat(new))
        .expect("the new join's heartbeat");
}

#[test]
fn node_records_stay_outside_the_fold_and_each_read_is_a_seek() {
    let (store, schema) = store("nodes_bounded");
    let mut client = admin(&schema);
    let join = store
        .node_record(&joined("runner", "spawn-runner"))
        .expect("joined");
    store
        .node_record(&joined("desktop", "desktop"))
        .expect("joined");
    for _ in 0..1000 {
        store.node_record(&beat(join)).expect("a heartbeat");
    }
    store
        .node_record(&json!({"type": "node.lost", "name": "runner", "join": join,
                              "last_seen_ms": 1, "silent_ms": 60_000, "error": null}))
        .expect("lost");
    assert_eq!(
        counts(&mut client),
        (1003, 0),
        "none in the control fold's stream"
    );
    // Any fold, this schema's or an older one's, reads only
    // `control.recorded`: a refold, and a second migration, take the log.
    client
        .batch_execute("select spawn_control_refold()")
        .expect("a refold");
    store.migrate().expect("migrated again");
    let members = store.node_members().expect("members");
    assert_eq!(members[1]["lost"]["silent_ms"], 60_000, "{members}");
    assert!(members[1]["beat_ms"].is_i64());

    // A worker's own connection reaches the same schema.
    let worker = store
        .connector(std::time::Duration::from_secs(5))
        .connect()
        .expect("a connection of its own");
    assert_eq!(worker.node_members().expect("members"), members);

    // A name removed and joined again, many times over.
    for _ in 0..30 {
        store
            .node_record(&json!({"type": "node.removed", "name": "desktop"}))
            .expect("removed");
        store
            .node_record(&joined("desktop", "desktop"))
            .expect("joined again");
    }
    assert_eq!(
        store.nodes().expect("the nodes").as_array().map(Vec::len),
        Some(2)
    );

    assert_each_lookup_is_one_seek(&mut client, join);
}

/// With the planner as it is: every lookup of the log is a seek of
/// spawn_events_node that reads at most one row, never a heartbeat
/// history nor the joins of the past, in both reads and in each lookup
/// the writer makes (a type there or not there at all).
fn assert_each_lookup_is_one_seek(client: &mut postgres::Client, join: i64) {
    client
        .batch_execute("analyze spawn_events")
        .expect("analyzed");
    let explain = |client: &mut postgres::Client,
                   sql: &str,
                   params: &[&(dyn postgres::types::ToSql + Sync)]|
     -> Value {
        client
            .query_one(
                &format!("explain (analyze, buffers, format json) {sql}"),
                params,
            )
            .expect("a plan")
            .get(0)
    };
    let mut plans = vec![
        (
            "NODES".to_string(),
            explain(client, spawn_postgres::testing::NODES, &[]),
        ),
        (
            "MEMBERS".to_string(),
            explain(client, spawn_postgres::testing::NODE_MEMBERS, &[]),
        ),
    ];
    for kind in [
        "node.joined",
        "node.removed",
        "node.heartbeat",
        "node.lost",
        "node.back",
        "node.drained",
        "node.undrained",
    ] {
        for (name, after) in [("runner", 0_i64), ("desktop", 0), ("runner", join)] {
            plans.push((
                format!("{kind} {name} {after}"),
                explain(
                    client,
                    "select * from spawn_node_latest($1, $2, $3)",
                    &[&kind, &name, &after],
                ),
            ));
        }
    }
    for (what, plan) in &plans {
        let mut found = Vec::new();
        event_scans(&plan[0]["Plan"], &mut found);
        assert!(!found.is_empty(), "{what}: {plan}");
        for scan in found {
            assert_eq!(scan["Node Type"], "Index Scan", "{what}: {scan}");
            assert_eq!(scan["Index Name"], "spawn_events_node", "{what}: {scan}");
            assert!(scan["Actual Rows"].as_f64() <= Some(1.0), "{what}: {scan}");
            assert!(
                scan["Rows Removed by Filter"].as_f64().unwrap_or(0.0) == 0.0,
                "{what}: {scan}"
            );
        }
        let blocks = plan[0]["Plan"]["Shared Hit Blocks"]
            .as_i64()
            .unwrap_or_default()
            + plan[0]["Plan"]["Shared Read Blocks"]
                .as_i64()
                .unwrap_or_default();
        let bound = if what.starts_with("node.") { 10 } else { 200 };
        assert!(blocks <= bound, "{what}: {blocks} blocks: {plan}");
    }
    // And as the writer runs them, planned once for any name (its generic
    // plan; PostgreSQL 16 and later say it).
    let version: i32 = client
        .query_one("select current_setting('server_version_num')::integer", &[])
        .expect("the version")
        .get(0);
    if version >= 160_000 {
        // Sent as a simple query: its parameters are left unbound.
        let text = client
            .simple_query(
                "explain (generic_plan, format json) \
                 select * from spawn_node_latest($1::text, $2::text, $3::bigint)",
            )
            .expect("a generic plan")
            .into_iter()
            .find_map(|message| match message {
                postgres::SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
                _ => None,
            })
            .expect("its text");
        let plan: Value = serde_json::from_str(&text).expect("its JSON");
        let mut found = Vec::new();
        event_scans(&plan[0]["Plan"], &mut found);
        assert_eq!(found.len(), 1, "{plan}");
        assert_eq!(found[0]["Index Name"], "spawn_events_node", "{plan}");
    }
}

/// Every scan of spawn_events in an EXPLAIN plan, subplans included.
fn event_scans<'a>(plan: &'a Value, found: &mut Vec<&'a Value>) {
    if plan["Relation Name"] == "spawn_events" {
        found.push(plan);
    }
    for child in plan["Plans"].as_array().into_iter().flatten() {
        event_scans(child, found);
    }
}

#[test]
fn the_node_index_is_built_after_the_schema_and_again_when_invalid() {
    let (store, schema) = store("nodes_index");
    let mut client = admin(&schema);
    let valid = |client: &mut postgres::Client| -> Option<bool> {
        client
            .query_opt(
                "select indisvalid from pg_index where indexrelid = to_regclass('spawn_events_node')",
                &[],
            )
            .expect("the catalog")
            .map(|row| row.get(0))
    };
    assert_eq!(valid(&mut client), Some(true));
    // Not in the schema's transaction: its text never makes it.
    let sql = include_str!("../sql/schema.sql");
    assert!(!sql.contains("create index if not exists spawn_events_node"));
    // A build cut short leaves an invalid index: the next migration drops
    // it and builds it again; one that finds it valid does nothing.
    client
        .batch_execute("update pg_index set indisvalid = false where indexrelid = to_regclass('spawn_events_node')")
        .ok();
    if valid(&mut client) == Some(false) {
        store.migrate().expect("migrated again");
        assert_eq!(valid(&mut client), Some(true));
    }
    client
        .batch_execute("drop index spawn_events_node")
        .expect("dropped");
    store.migrate().expect("migrated again");
    assert_eq!(valid(&mut client), Some(true));
}

/// The build lock of the indexes the store builds concurrently
/// (`spawn_postgres::nodes::INDEX_LOCK`): its first key.
const INDEX_LOCK: i32 = 1_399_957_405;

/// The migration lock (`spawn_postgres`'s `MIGRATION_LOCK_KEY`), taken in
/// the maintenance database (a one-key lock).
const MIGRATION_LOCK: i64 = 1_399_957_400;

/// The target database's own migration lock (`spawn_postgres`'s
/// `DATABASE_MIGRATION_LOCK_KEY`), taken by every migration.
const DATABASE_MIGRATION_LOCK: i64 = 1_399_957_406;

/// A maintenance database no server has: a migration naming it goes on
/// without the server's lock.
const NO_MAINTENANCE_DB: &str = "spawn_no_such_maintenance_db";

/// The remote execution index as the store builds it.
const REMOTE_EXECUTION_DDL: &str = "create index concurrently spawn_events_remote_execution
     on spawn_events (execution_id, id)
  where execution_id is not null
    and (source = 'usage' or event_name = 'agent.observed')";

/// The remote execution index of `schema`, found in that schema alone:
/// its oid and whether it is valid.
fn execution_index(client: &mut postgres::Client, schema: &str) -> Option<(u32, bool)> {
    client
        .query_opt(
            "select i.indexrelid::oid, i.indisvalid from pg_index i
               join pg_class c on c.oid = i.indexrelid
               join pg_namespace n on n.oid = c.relnamespace
              where n.nspname = $1 and c.relname = 'spawn_events_remote_execution'",
            &[&schema],
        )
        .expect("the catalog")
        .map(|row| (row.get(0), row.get(1)))
}

/// Poll interval bounds for [`acquire_held_lock`]: the same 25 ms start,
/// doubling and 200 ms cap the product migration lock uses
/// (`spawn_postgres::try_lock_until` and its `LOCK_PAUSES`).
const HELD_LOCK_INITIAL_PAUSE: Duration = Duration::from_millis(25);
const HELD_LOCK_MAX_PAUSE: Duration = Duration::from_millis(200);

/// How long a holder lock may wait for a sibling test or migration before
/// the helper fails loudly. The lock is always released within a test's
/// own choreography; a timeout here means a real leak or ordering defect,
/// not a slow machine.
const HELD_LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_mins(2);

/// Acquire a session-level advisory lock through non-blocking
/// `pg_try_advisory_lock(<args>)` polls with exponential backoff.
///
/// The previous blocking `select pg_advisory_lock(<args>)` left the waiting
/// statement's implicit transaction open, so its virtual transaction id
/// stayed visible while the backend queued on the advisory lock. A
/// concurrent `CREATE INDEX CONCURRENTLY` run by the lock's holder waits
/// for exactly that virtual transaction; the two waits close a deadlock
/// ring (PostgreSQL E40P01) between this helper and a sibling test's real
/// migration — observed twice in the check-tests gate (r9/r10, advisory tag
/// `[databaseOid, 0, 1399957406, 1]`). Every try probe is a short, finished
/// statement and the client sleeps between probes, so the waiter holds no
/// open transaction or vxid; the acquired session lock and the Drop
/// unlock are unchanged. This mirrors the product's own deadlock-avoidance
/// discipline in `spawn_postgres::DatabaseMigrationLock`.
fn acquire_held_lock(client: &mut postgres::Client, args: &str) -> bool {
    let started = Instant::now();
    let mut pause = HELD_LOCK_INITIAL_PAUSE;
    loop {
        let acquired: bool = client
            .query_one(&format!("select pg_try_advisory_lock({args})"), &[])
            .expect("the pg_try_advisory_lock probe")
            .get(0);
        if acquired {
            return true;
        }
        if started.elapsed() >= HELD_LOCK_ACQUIRE_TIMEOUT {
            return false;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(HELD_LOCK_MAX_PAUSE);
    }
}

/// An advisory lock, acquired with [`acquire_held_lock`] and held by an
/// owner connection of its own in `schema`, released when the guard is
/// dropped (a failed assertion's unwinding included), so a migration
/// waiting on it never hangs the test.
struct HeldLock {
    client: postgres::Client,
    args: String,
}

impl HeldLock {
    fn take(schema: &str, args: String) -> Self {
        let mut client = admin(schema);
        assert!(
            acquire_held_lock(&mut client, &args),
            "timed out acquiring advisory lock ({args}) in schema {schema} after {HELD_LOCK_ACQUIRE_TIMEOUT:?}"
        );
        Self { client, args }
    }

    /// The remote execution index's build lock in `schema`.
    fn build(schema: &str) -> Self {
        let args = format!("{INDEX_LOCK}, hashtext('{schema}.spawn_events_remote_execution')");
        Self::take(schema, args)
    }

    /// The migration lock, in the database of `schema`.
    fn migration(schema: &str) -> Self {
        Self::take(schema, format!("{MIGRATION_LOCK}::bigint"))
    }

    /// The target database's own migration lock, in the database of
    /// `schema`.
    fn database_migration(schema: &str) -> Self {
        Self::take(schema, format!("{DATABASE_MIGRATION_LOCK}::bigint"))
    }

    /// Drop the remote execution index and build it again concurrently,
    /// as the lock's holder, a statement each: answers the build.
    fn rebuild(&mut self) -> Result<(), postgres::Error> {
        self.client
            .batch_execute("drop index spawn_events_remote_execution")
            .expect("dropped by the lock's holder");
        self.client
            .batch_execute("set statement_timeout = '60s'")
            .expect("statement timeout");
        self.client.batch_execute(REMOTE_EXECUTION_DDL)
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self
            .client
            .batch_execute(&format!("select pg_advisory_unlock({})", self.args));
    }
}

/// A name of its own for a store's sessions: a schema's is longer than a
/// session name keeps.
fn session_name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    format!("ixmig_{}_{nanos:x}", std::process::id())
}

/// A store in `schema` whose sessions, its migration lock's included (the
/// maintenance connection keeps the URL's parameters), are named `name`.
fn named_store(schema: &str, name: &str) -> spawn_postgres::PostgresStore {
    spawn_postgres::PostgresStore::connect_with_options(
        &format!("{}&application_name={name}", schema_url(schema)),
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("the named store")
}

/// Whether a session named `name` is trying for a lock between
/// statements, its last statement `try_sql`: seen on three polls running
/// (past any lock it had at once), within 30 s.
fn seen_trying(client: &mut postgres::Client, name: &str, try_sql: &str) -> bool {
    let mut seen = 0;
    for _ in 0..600 {
        let trying: bool = client
            .query_one(
                "select exists (select 1 from pg_stat_activity
                                 where application_name = $1
                                   and pid <> pg_backend_pid()
                                   and query = $2)",
                &[&name, &try_sql],
            )
            .expect("the activity")
            .get(0);
        seen = if trying { seen + 1 } else { 0 };
        if seen >= 3 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// Whether a session named `name` holds the one-key advisory lock `key`
/// (its key in `objid`), on any database of the server.
fn holds_lock(client: &mut postgres::Client, name: &str, key: i64) -> bool {
    client
        .query_one(
            "select exists (select 1 from pg_locks l
                              join pg_stat_activity a on a.pid = l.pid
                             where l.locktype = 'advisory' and l.objsubid = 1
                               and l.classid = 0 and l.objid = $1::bigint::oid
                               and l.granted and a.application_name = $2)",
            &[&key, &name],
        )
        .expect("the locks")
        .get(0)
}

/// Whether the sessions named `names` hold no advisory lock (the
/// migration locks and the index builds' included) within 5 s: a closed
/// session's go as its backend exits.
fn no_advisory_locks(client: &mut postgres::Client, names: &[&str]) -> bool {
    for _ in 0..100 {
        let held: bool = client
            .query_one(
                "select exists (select 1 from pg_locks l
                                  join pg_stat_activity a on a.pid = l.pid
                                 where l.locktype = 'advisory'
                                   and a.application_name = any($1))",
                &[&names],
            )
            .expect("the locks")
            .get(0);
        if !held {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// The database `client` is in: a maintenance database the test login
/// reaches, so a migration naming it holds the server's lock there.
fn current_database(client: &mut postgres::Client) -> String {
    client
        .query_one("select current_database()::text", &[])
        .expect("the database")
        .get(0)
}

/// Whether a session named `name` holds or waits for a lock on
/// `<schema>.spawn_events`.
fn locks_events(client: &mut postgres::Client, schema: &str, name: &str) -> bool {
    client
        .query_one(
            "select exists (select 1 from pg_locks l
                              join pg_stat_activity a on a.pid = l.pid
                             where a.application_name = $1
                               and l.relation = to_regclass($2)::oid)",
            &[&name, &format!("{schema}.spawn_events")],
        )
        .expect("the locks")
        .get(0)
}

/// The remote execution index (AR-5C: a remotely delivered task's
/// activity) is built as the node index is: after the schema's
/// transaction, concurrently, valid; a second migration leaves the very
/// index there; an invalid one is built again.
#[test]
fn the_remote_execution_index_is_built_after_the_schema_and_kept() {
    let (store, schema) = store("nodes_remote_execution_index");
    let mut client = admin(&schema);
    let built = execution_index(&mut client, &schema).expect("built by the migration");
    assert!(built.1, "valid");
    let sql = include_str!("../sql/schema.sql");
    assert!(!sql.contains("create index if not exists spawn_events_remote_execution"));
    store.migrate().expect("migrated again");
    assert_eq!(
        execution_index(&mut client, &schema),
        Some(built),
        "a second migration: the same index"
    );

    // A build cut short leaves an invalid index; here a unique one over two
    // rows of one key, as the schema's owner (no superuser) can cut one
    // short. The next migration drops it and builds the index anew.
    client
        .batch_execute("drop index spawn_events_remote_execution")
        .expect("dropped");
    for (name, ssh) in [("runner", "spawn-runner"), ("builder", "spawn-builder")] {
        store.node_record(&joined(name, ssh)).expect("joined");
    }
    assert!(
        counts(&mut client).0 >= 2,
        "two rows of the control session"
    );
    let error = client
        .batch_execute(
            "create unique index concurrently spawn_events_remote_execution
                 on spawn_events (session_id) where session_id = 'session_control'",
        )
        .expect_err("two rows of one key");
    assert_eq!(error.code(), Some(&SqlState::UNIQUE_VIOLATION), "{error}");
    let invalid = execution_index(&mut client, &schema).expect("left behind");
    assert!(!invalid.1, "the cut-short build: invalid");
    store.migrate().expect("migrated again");
    let rebuilt = execution_index(&mut client, &schema).expect("built again");
    assert!(
        rebuilt.1 && rebuilt.0 != invalid.0,
        "{rebuilt:?} after {invalid:?}"
    );
}

/// The remote execution index's build is serialized across connections by
/// its own advisory lock, tried between statements: a migration waiting on
/// it holds no snapshot, so the lock's holder builds the index
/// concurrently meanwhile, and the migration, let through, finds it valid
/// and keeps it.
#[test]
fn the_remote_execution_index_build_waits_without_blocking_a_concurrent_rebuild() {
    let (made, schema) = store("nodes_remote_execution_lock");
    let mut client = admin(&schema);
    assert!(
        execution_index(&mut client, &schema).is_some_and(|(_, valid)| valid),
        "built by the migration"
    );
    let name = session_name();
    let store = named_store(&schema, &name);

    // Another connection holds the build lock, and with it drops the index
    // and builds it concurrently while a migration tries for the lock. A
    // migration waiting in a statement would hold a snapshot the build
    // waits for: the two would wait on each other.
    let holders = std::thread::scope(|scope| {
        let mut lock = HeldLock::build(&schema);
        let migration = scope.spawn(|| store.migrate());
        let seen = seen_trying(
            &mut client,
            &name,
            "select pg_try_advisory_lock($1, hashtext($2))",
        );
        let built = lock.rebuild();
        let holders = execution_index(&mut client, &schema);
        let waited = !migration.is_finished();
        drop(lock);
        let migrated = migration.join().expect("no panic");
        assert!(seen, "the migration tries for the build lock");
        built.expect("built by the lock's holder while the migration waits");
        assert!(waited, "the migration waits while the lock is held");
        migrated.expect("migrated once let through");
        holders
    });
    let holders = holders.expect("the holder's index");
    assert!(holders.1, "valid");
    assert_eq!(
        execution_index(&mut client, &schema),
        Some(holders),
        "the holder's index kept"
    );
    drop(store);
    drop(made);
}

/// Migrations whose maintenance database is their target database (an
/// install's database `postgres`): two at once both finish, one building
/// the index; and one waiting for the migration lock tries for it between
/// statements, so it holds no snapshot and takes no lock on the events
/// (the schema's `alter table` is not reached): the lock's holder builds
/// the index concurrently meanwhile, and the migration keeps it.
#[test]
fn concurrent_migrations_targeting_the_maintenance_db_do_not_deadlock() {
    use spawn_postgres::testing::migrate_with_maintenance_db;
    let (first, schema) = store("nodes_migrate_in_target_db");
    let mut client = admin(&schema);
    let database: String = client
        .query_one("select current_database()::text", &[])
        .expect("the database")
        .get(0);
    let name = session_name();
    let second = named_store(&schema, &name);

    client
        .batch_execute("drop index spawn_events_remote_execution")
        .expect("dropped");
    std::thread::scope(|scope| {
        let one = scope.spawn(|| migrate_with_maintenance_db(&first, &database));
        let two = scope.spawn(|| migrate_with_maintenance_db(&second, &database));
        one.join().expect("no panic").expect("the first migrated");
        two.join().expect("no panic").expect("the second migrated");
    });
    assert!(
        execution_index(&mut client, &schema).is_some_and(|(_, valid)| valid),
        "built by one of them"
    );

    let holders = std::thread::scope(|scope| {
        let mut lock = HeldLock::migration(&schema);
        let migration = scope.spawn(|| migrate_with_maintenance_db(&second, &database));
        let seen = seen_trying(&mut client, &name, "select pg_try_advisory_lock($1)");
        let built = lock.rebuild();
        let holders = execution_index(&mut client, &schema);
        let touching = locks_events(&mut client, &schema, &name);
        let waited = !migration.is_finished();
        drop(lock);
        let migrated = migration.join().expect("no panic");
        assert!(seen, "the migration tries for the migration lock");
        built.expect("built by the lock's holder while the migration waits");
        assert!(
            !touching,
            "the waiting migration takes no lock on the events"
        );
        assert!(waited, "the migration waits while the lock is held");
        migrated.expect("migrated once let through");
        holders
    });
    let holders = holders.expect("the holder's index");
    assert!(holders.1, "valid");
    assert_eq!(
        execution_index(&mut client, &schema),
        Some(holders),
        "the holder's index kept"
    );
    drop(second);
    drop(first);
}

/// A migration without the server's lock (its maintenance database out of
/// reach) and one with it still go one at a time in their database: two at
/// once both finish, one building the index; and the one without it waits
/// for the database's own migration lock between statements, holding no
/// snapshot and taking no lock on the events (the schema's `alter table`
/// is not reached), while the lock's holder builds the index concurrently;
/// let through, it keeps the holder's index.
#[test]
fn a_fallback_migration_waits_for_a_normal_migrations_index_build() {
    use spawn_postgres::testing::migrate_with_maintenance_db;
    let (first, schema) = store("nodes_migrate_fallback");
    let mut client = admin(&schema);
    let database = current_database(&mut client);
    let name = session_name();
    let second = named_store(&schema, &name);

    client
        .batch_execute("drop index spawn_events_remote_execution")
        .expect("dropped");
    std::thread::scope(|scope| {
        let normal = scope.spawn(|| migrate_with_maintenance_db(&first, &database));
        let fallback = scope.spawn(|| migrate_with_maintenance_db(&second, NO_MAINTENANCE_DB));
        normal
            .join()
            .expect("no panic")
            .expect("the normal one migrated");
        fallback
            .join()
            .expect("no panic")
            .expect("the fallback one migrated");
    });
    assert!(
        execution_index(&mut client, &schema).is_some_and(|(_, valid)| valid),
        "built by one of them"
    );

    let holders = std::thread::scope(|scope| {
        let mut lock = HeldLock::database_migration(&schema);
        let migration = scope.spawn(|| migrate_with_maintenance_db(&second, NO_MAINTENANCE_DB));
        let seen = seen_trying(&mut client, &name, "select pg_try_advisory_lock($1)");
        let built = lock.rebuild();
        let holders = execution_index(&mut client, &schema);
        let touching = locks_events(&mut client, &schema, &name);
        let waited = !migration.is_finished();
        drop(lock);
        let migrated = migration.join().expect("no panic");
        assert!(seen, "the fallback migration tries for the database's lock");
        built.expect("built by the lock's holder while the migration waits");
        assert!(
            !touching,
            "the waiting migration takes no lock on the events"
        );
        assert!(waited, "the migration waits while the lock is held");
        migrated.expect("migrated once let through");
        holders
    });
    let holders = holders.expect("the holder's index");
    assert!(holders.1, "valid");
    assert_eq!(
        execution_index(&mut client, &schema),
        Some(holders),
        "the holder's index kept"
    );
    drop(second);
    drop(first);
}

/// A normal migration (holding the server's lock) also holds the target
/// database's lock across its index builds: while it is paused at the
/// remote execution index's build lock, a fallback migration waits on
/// `pg_try_advisory_lock($1)` without touching `spawn_events`, and both
/// finish once the build lock is released.
#[test]
fn a_normal_migration_blocks_a_fallback_migration_during_its_index_build() {
    use spawn_postgres::testing::migrate_with_maintenance_db;
    let (made, schema) = store("nodes_normal_blocks_fallback");
    let mut client = admin(&schema);
    let database = current_database(&mut client);
    let normal_name = session_name();
    let fallback_name = format!("{normal_name}_fb");
    let first = named_store(&schema, &normal_name);
    let second = named_store(&schema, &fallback_name);

    std::thread::scope(|scope| {
        let build_lock = HeldLock::build(&schema);
        let normal = scope.spawn(|| migrate_with_maintenance_db(&first, &database));
        let at_index = seen_trying(
            &mut client,
            &normal_name,
            "select pg_try_advisory_lock($1, hashtext($2))",
        );
        let fallback = scope.spawn(|| migrate_with_maintenance_db(&second, NO_MAINTENANCE_DB));
        let waiting = seen_trying(
            &mut client,
            &fallback_name,
            "select pg_try_advisory_lock($1)",
        );
        let touching = locks_events(&mut client, &schema, &fallback_name);
        let held_back = !fallback.is_finished();
        // Paused at its index build, the normal migration holds both the
        // server's lock and the database's.
        let has_server_lock = holds_lock(&mut client, &normal_name, MIGRATION_LOCK);
        let has_db_lock = holds_lock(&mut client, &normal_name, DATABASE_MIGRATION_LOCK);
        drop(build_lock);
        let normal_res = normal.join().expect("no panic");
        let fallback_res = fallback.join().expect("no panic");
        assert!(at_index, "the normal migration reached its index build");
        assert!(
            has_server_lock,
            "the normal migration holds the server's lock"
        );
        assert!(
            has_db_lock,
            "the normal migration holds the database's lock"
        );
        assert!(waiting, "the fallback migration waits on the database lock");
        assert!(
            !touching,
            "the fallback migration takes no lock on the events"
        );
        assert!(
            held_back,
            "the fallback migration waits until normal finishes"
        );
        normal_res.expect("the normal migration finished");
        fallback_res.expect("the fallback migration finished");
    });
    assert!(
        no_advisory_locks(&mut client, &[normal_name.as_str(), fallback_name.as_str()]),
        "no lock outlives the migrations"
    );
    assert!(
        execution_index(&mut client, &schema).is_some_and(|(_, valid)| valid),
        "valid"
    );
    drop(second);
    drop(first);
    drop(made);
}

/// A store whose search path goes on past its schema to another that has
/// the remote execution index builds its own in its schema: the other's
/// is neither taken for it nor touched.
#[test]
fn the_remote_execution_index_is_built_in_the_stores_own_schema() {
    let fallback = Schema::new("nodes_index_fallback");
    let (store, schema) = store("nodes_index_own_schema");
    let fallback_store = fallback.store();
    let mut client = admin(&schema);
    let theirs = execution_index(&mut client, &fallback).expect("the fallback's index");
    assert!(theirs.1, "valid");
    client
        .batch_execute("drop index spawn_events_remote_execution")
        .expect("dropped");
    assert_eq!(execution_index(&mut client, &schema), None);

    let both = spawn_postgres::PostgresStore::connect_with_options(
        &schema_url(&format!("{schema}%2C{fallback}")),
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a store with both schemas on its path");
    both.migrate().expect("migrated");
    drop(both);
    let ours = execution_index(&mut client, &schema).expect("built in the store's schema");
    assert!(ours.1 && ours.0 != theirs.0, "{ours:?} beside {theirs:?}");
    assert_eq!(
        execution_index(&mut client, &fallback),
        Some(theirs),
        "the fallback's index untouched"
    );
    drop(fallback_store);
    drop(store);
}

/// A join reached over tcp or udp: `endpoint` instead of `ssh`.
fn reached(name: &str, transport: &str, endpoint: &str) -> Value {
    let mut record = joined(name, "unused");
    record["ssh"] = Value::Null;
    record["transport"] = json!(transport);
    record["endpoint"] = json!(endpoint);
    record
}

/// `name`'s entry of a list the store read.
fn named(list: &Value, name: &str) -> Value {
    list.as_array()
        .into_iter()
        .flatten()
        .find(|node| node["name"] == name)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Issue #85: a join over tcp or udp names its endpoint, scheme matching
/// its transport; hops are joined nodes, at most 8, none twice, never the
/// node itself; a mode is one of three. Each refused with nothing recorded.
#[test]
fn a_tcp_or_udp_join_names_an_endpoint_and_its_hops_are_joined_nodes() {
    let (store, schema) = store("nodes_transport_checks");
    let mut client = admin(&schema);
    store
        .node_record(&reached("gw", "tcp", "tcp://gw.example:7000"))
        .expect("a tcp join");
    store
        .node_record(&joined("jump", "ckl@jump"))
        .expect("an ssh join");
    let before = counts(&mut client);
    let tcp = || reached("x", "tcp", "x:1");
    let nine = json!(["a", "b", "c", "d", "e", "f", "g", "h", "i"]);
    for (record, why) in [
        (reached("x", "quic", "x:1"), "transport is ssh, tcp or udp"),
        (reached("x", "tcp", "x"), "endpoint is [tcp://]host:port"),
        (
            reached("x", "tcp", "udp://x:1"),
            "endpoint is [tcp://]host:port",
        ),
        (reached("x", "udp", "x:0"), "endpoint is [udp://]host:port"),
        (reached("x", "udp", "x:65536"), "endpoint"),
        (reached("x", "tcp", "user@x:22"), "endpoint"),
        (reached("x", "tcp", "-oProxy:22"), "endpoint"),
        (reached("x", "tcp", "x y:22"), "endpoint"),
        (reached("x", "tcp", "[::1:22"), "endpoint"),
        (with(tcp(), "endpoint", Value::Null), "endpoint"),
        (with(tcp(), "ssh", json!("-oX")), "ssh destination"),
        (
            with(joined("x", "x"), "endpoint", json!("x:1")),
            "endpoint is null",
        ),
        (
            with(joined("x", "-x"), "transport", json!("ssh")),
            "ssh destination",
        ),
        (
            with(tcp(), "mode", json!("mesh")),
            "mode is direct, relay or hole_punch",
        ),
        (with(tcp(), "via", json!("gw")), "via is a list"),
        (with(tcp(), "via", json!(["-gw"])), "via is a list"),
        (with(tcp(), "via", nine), "via is a list of at most 8"),
        (with(tcp(), "via", json!(["x"])), "its own via"),
        (with(tcp(), "via", json!(["gw", "gw"])), "twice"),
        (with(tcp(), "via", json!(["gw", "nowhere"])), "hop nowhere"),
        (
            with(tcp(), "via", json!(["gw", "jump"])),
            "hop jump is reached over another transport",
        ),
        (
            with(joined("x", "x"), "via", json!(["gw"])),
            "hop gw is reached over another transport",
        ),
        (
            with(with(tcp(), "via", json!(["gw"])), "mode", json!("direct")),
            "direct node has no via",
        ),
    ] {
        let error = store.node_record(&record).expect_err(why);
        assert!(error.to_string().contains(why), "{why}: {error}");
    }
    assert_eq!(counts(&mut client), before, "nothing recorded");
}

/// No loop through the hops' own `via`: `a` joins via `b`; `b`, removed,
/// may not join again via `a`; a chain without a loop joins however deep.
#[test]
fn a_join_whose_hops_lead_back_to_it_is_refused() {
    let (store, _schema) = store("nodes_transport_loops");
    store.node_record(&reached("b", "tcp", "b:1")).expect("b");
    store
        .node_record(&with(reached("a", "tcp", "a:1"), "via", json!(["b"])))
        .expect("a via b");
    store
        .node_record(&json!({"type": "node.removed", "name": "b"}))
        .expect("b removed");
    let error = store
        .node_record(&with(reached("b", "tcp", "b:1"), "via", json!(["a"])))
        .expect_err("a loop");
    assert!(error.to_string().contains("makes a loop"), "{error}");
    let error = store
        .node_record(&with(reached("c", "tcp", "c:1"), "via", json!(["a", "b"])))
        .expect_err("b is not joined");
    assert!(error.to_string().contains("hop b"), "{error}");
    store
        .node_record(&reached("b", "tcp", "b:1"))
        .expect("b again");
    store
        .node_record(&with(reached("c", "udp", "c:2"), "via", json!(["a"])))
        .expect("c via a via b");
    store
        .node_record(&with(
            reached("d", "udp", "d:2"),
            "via",
            json!(["c", "a", "b"]),
        ))
        .expect("d via c, a and b");
    store
        .node_record(&json!({"type": "node.removed", "name": "b"}))
        .expect("b removed again");
    let error = store
        .node_record(&with(reached("b", "tcp", "b:1"), "via", json!(["d"])))
        .expect_err("a longer loop");
    assert!(error.to_string().contains("makes a loop"), "{error}");
}

/// The readers say each join's transport, endpoint, hops and mode, an old
/// join's as ssh, its destination, none and direct; the reader login reads
/// the same; the loop's records take a tcp node as they take an ssh one.
#[test]
fn the_reads_say_how_each_node_is_reached_and_default_an_old_join() {
    let (store, schema) = store("nodes_transport_reads");
    let gw = store
        .node_record(&reached("gw", "tcp", "tcp://gw.example:7000"))
        .expect("a tcp join");
    store
        .node_record(&reached("relay-hk", "udp", "[2001:db8::7]:7001"))
        .expect("a udp join on a bracketed IPv6 address");
    store
        .node_record(&joined("legacy", "ckl@legacy"))
        .expect("an ssh join as before");
    let edge = with(
        reached("edge", "udp", "udp://10.0.0.9:9"),
        "via",
        json!(["gw", "relay-hk"]),
    );
    store
        .node_record(&with(edge, "mode", json!("hole_punch")))
        .expect("a udp join through two hops");
    store
        .node_record(&with(reached("c", "tcp", "c:2"), "via", json!(["gw"])))
        .expect("a relayed join");

    let nodes = store.nodes().expect("the nodes");
    let shape = |name: &str| {
        let node = named(&nodes, name);
        json!([
            node["transport"],
            node["endpoint"],
            node["via"],
            node["mode"]
        ])
    };
    assert_eq!(shape("legacy"), json!(["ssh", null, [], "direct"]));
    assert_eq!(named(&nodes, "legacy")["ssh"], "ckl@legacy");
    assert_eq!(
        shape("gw"),
        json!(["tcp", "tcp://gw.example:7000", [], "direct"])
    );
    assert_eq!(
        shape("edge"),
        json!(["udp", "udp://10.0.0.9:9", ["gw", "relay-hk"], "hole_punch"])
    );
    assert_eq!(shape("c"), json!(["tcp", "c:2", ["gw"], "relay"]));

    let members = store.node_members().expect("members");
    let legacy = named(&members, "legacy");
    assert_eq!(
        json!([
            legacy["transport"],
            legacy["endpoint"],
            legacy["via"],
            legacy["mode"]
        ]),
        json!(["ssh", "ckl@legacy", [], "direct"])
    );
    let member = named(&members, "gw");
    assert_eq!(
        (&member["join"], &member["endpoint"], &member["ssh"]),
        (&json!(gw), &json!("tcp://gw.example:7000"), &Value::Null)
    );
    store
        .node_record(
            &json!({"type": "node.heartbeat", "name": "gw", "join": gw, "load1": 0.1,
                              "mem_available": 1, "disk_free": 1}),
        )
        .expect("a heartbeat over tcp");
    let url =
        spawn_postgres::role_url_with_passfile(&common::schema_url(&schema), "spawn_reader", None)
            .expect("the reader's URL");
    let reader = spawn_postgres::PostgresStore::connect_with_options(
        &url,
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the reader connects");
    assert_eq!(reader.nodes().expect("read"), store.nodes().expect("read"));
}

const NODE_ID: &str = "3f1c2b4a5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f708";
const PUBKEY: &str = "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=";

/// A join reached through a coordinator (issue #87): `endpoint` the
/// coordinator's URL, mode relay, its identity, role and zone.
fn through_coord(name: &str, endpoint: &str) -> Value {
    let mut record = reached(name, "coord", endpoint);
    record["mode"] = json!("relay");
    record["node_id"] = json!(NODE_ID);
    record["pubkey"] = json!(PUBKEY);
    record["role"] = json!("peer");
    record["zone"] = json!("home-lab");
    record
}

/// Issue #87: a coord join names its coordinator's ws, wss or tcp URL, a
/// relay or hole_punch mode, and its optional identity, role and zone; the
/// reads project them (role `worker` when a join says none), the members
/// read with the public key that pins whom a probe is sealed to.
#[test]
fn a_coord_join_names_its_coordinator_and_its_identity_role_and_zone() {
    let (store, _schema) = store("nodes_coord_joins");
    let laptop = store
        .node_record(&through_coord(
            "laptop",
            "wss://coord.example.com/mesh?zone=eu",
        ))
        .expect("a coord join over wss");
    store
        .node_record(&with(
            through_coord("rack", "tcp://[2001:db8::9]:7443"),
            "mode",
            json!("hole_punch"),
        ))
        .expect("a coord join over tcp, hole_punch");
    let mut bare = reached("bare", "coord", "ws://10.0.0.5");
    bare["mode"] = json!("relay");
    store
        .node_record(&bare)
        .expect("a coord join without identity fields");
    // The optional fields on other transports too.
    store
        .node_record(&with(
            with(reached("gw", "tcp", "gw:7000"), "zone", json!("dc1")),
            "role",
            json!("worker"),
        ))
        .expect("a tcp join with a zone and role");
    // A coord node relayed by a tcp node.
    store
        .node_record(&with(
            through_coord("behind", "ws://coord.example:8080"),
            "via",
            json!(["gw"]),
        ))
        .expect("a coord join via a tcp node");

    let nodes = store.nodes().expect("the nodes");
    let node = named(&nodes, "laptop");
    assert_eq!(
        json!([
            node["join"],
            node["transport"],
            node["endpoint"],
            node["mode"],
            node["node_id"],
            node["role"],
            node["zone"]
        ]),
        json!([
            laptop,
            "coord",
            "wss://coord.example.com/mesh?zone=eu",
            "relay",
            NODE_ID,
            "peer",
            "home-lab"
        ])
    );
    let bare = named(&nodes, "bare");
    assert_eq!(
        json!([bare["node_id"], bare["role"], bare["zone"]]),
        json!([null, "worker", null])
    );
    assert_eq!(named(&nodes, "rack")["mode"], "hole_punch");
    assert_eq!(named(&nodes, "gw")["zone"], "dc1");
    let members = store.node_members().expect("members");
    let member = named(&members, "laptop");
    assert_eq!(
        json!([
            member["transport"],
            member["endpoint"],
            member["node_id"],
            member["pubkey"],
            member["role"],
            member["zone"],
            member["mode"]
        ]),
        json!([
            "coord",
            "wss://coord.example.com/mesh?zone=eu",
            NODE_ID,
            PUBKEY,
            "peer",
            "home-lab",
            "relay"
        ])
    );
    let bare = named(&members, "bare");
    assert!(
        bare.get("role").is_none() && bare.get("node_id").is_none(),
        "{bare}"
    );
    assert_eq!(named(&members, "behind")["via"], json!(["gw"]));
}

/// Issue #87: a coord join with a bad coordinator URL, a direct (or no)
/// mode, an ssh hop, or a malformed identity, role or zone is refused with
/// nothing recorded.
#[test]
fn a_bad_coord_join_or_identity_is_refused() {
    let (store, schema) = store("nodes_coord_checks");
    let mut client = admin(&schema);
    store
        .node_record(&joined("jump", "ckl@jump"))
        .expect("an ssh join");
    let before = counts(&mut client);
    let coord = || through_coord("x", "wss://coord.example/mesh");
    for (record, why) in [
        (
            through_coord("x", "coord.example:443"),
            "coordinator's ws://",
        ),
        (
            through_coord("x", "udp://coord.example:443"),
            "coordinator's ws://",
        ),
        (
            through_coord("x", "http://coord.example"),
            "coordinator's ws://",
        ),
        (
            through_coord("x", "wss://user@coord.example"),
            "coordinator's ws://",
        ),
        (
            through_coord("x", "wss://coord.example:0"),
            "the port 1 to 65535",
        ),
        (
            through_coord("x", "wss://coord.example:70000"),
            "the port 1 to 65535",
        ),
        (
            through_coord("x", "wss://coord example"),
            "coordinator's ws://",
        ),
        (
            through_coord("x", "wss://-coord.example"),
            "coordinator's ws://",
        ),
        (
            through_coord("x", "wss://coord.example/a b"),
            "coordinator's ws://",
        ),
        (
            through_coord("x", &format!("wss://c.example/{}", "a".repeat(250))),
            "coordinator's ws://",
        ),
        (
            with(coord(), "endpoint", Value::Null),
            "coordinator's ws://",
        ),
        (
            with(coord(), "mode", json!("direct")),
            "relay or hole_punch",
        ),
        (with(coord(), "mode", Value::Null), "relay or hole_punch"),
        (
            with(coord(), "via", json!(["jump"])),
            "reached over another transport",
        ),
        (with(coord(), "node_id", json!("ABC")), "node_id is 64"),
        (
            with(coord(), "node_id", json!(NODE_ID.to_uppercase())),
            "node_id is 64",
        ),
        (with(coord(), "node_id", json!(7)), "node_id is 64"),
        (with(coord(), "pubkey", json!("short")), "pubkey"),
        (
            with(coord(), "pubkey", json!(format!("{PUBKEY}!"))),
            "pubkey",
        ),
        (
            with(coord(), "role", json!("primary")),
            "role is worker or peer",
        ),
        (with(coord(), "zone", json!("-eu")), "zone is 1 to 63"),
        (
            with(coord(), "zone", json!("a".repeat(64))),
            "zone is 1 to 63",
        ),
        (
            with(reached("x", "tcp", "x:1"), "zone", json!("a b")),
            "zone",
        ),
        (with(reached("x", "tcp", "x:1"), "role", json!(1)), "role"),
    ] {
        let error = store.node_record(&record).expect_err(why);
        assert!(error.to_string().contains(why), "{why}: {error}");
    }
    assert_eq!(counts(&mut client), before, "nothing recorded");
}

/// Issue #91: a node's `power` rides on its join and its heartbeats,
/// checked by `spawn_node_record`; the read gives the latest heartbeat's
/// power, its join's when no heartbeat holds one, and null for a node with
/// none and for every record from before power was read.
#[test]
fn a_nodes_power_rides_on_its_join_and_heartbeats_and_reads_back() {
    let (store, schema) = store("nodes_power");
    let mut client = admin(&schema);
    // An old join and heartbeat with no power: null, the rest as before.
    let old = store
        .node_record(&joined("desktop", "desktop-gr"))
        .expect("an old join");
    store
        .node_record(&with(beat(old), "name", json!("desktop")))
        .expect("an old heartbeat");
    let desktop = only(&store);
    assert_eq!(desktop["power"], Value::Null, "{desktop}");
    assert_eq!(desktop["heartbeat"]["power"], Value::Null);
    assert_eq!(desktop["heartbeat"]["load1"], 7.6);

    let battery = json!({"on_ac": false, "battery_pct": 85, "charging": false,
                         "remaining_mins": 272});
    let join = store
        .node_record(&with(
            with(joined("mac24", "ckl@mac24"), "power", battery.clone()),
            "os",
            json!("macOS"),
        ))
        .expect("a mac joins with its power");
    let named = |name: &str| {
        store
            .nodes()
            .expect("the nodes")
            .as_array()
            .expect("a list")
            .iter()
            .find(|node| node["name"] == name)
            .cloned()
            .expect("listed")
    };
    assert_eq!(named("mac24")["power"], battery, "the join's power");
    assert_eq!(named("mac24")["heartbeat"], Value::Null);

    // A heartbeat with no power keeps the join's.
    store
        .node_record(&with(beat(join), "name", json!("mac24")))
        .expect("a heartbeat without power");
    assert_eq!(named("mac24")["power"], battery);
    let low = json!({"on_ac": false, "battery_pct": 15, "charging": false,
                     "remaining_mins": 31});
    store
        .node_record(&with(
            with(beat(join), "name", json!("mac24")),
            "power",
            low.clone(),
        ))
        .expect("a heartbeat with power");
    assert_eq!(named("mac24")["power"], low, "the latest heartbeat's power");
    assert_eq!(named("mac24")["heartbeat"]["power"], low);

    // A bad power is refused, naming the field, nothing recorded.
    let (before, _) = counts(&mut client);
    for bad in [
        json!("on battery"),
        json!({"battery_pct": 15, "charging": false}),
        json!({"on_ac": "no", "battery_pct": 15, "charging": false}),
        json!({"on_ac": false, "battery_pct": 101, "charging": false}),
        json!({"on_ac": false, "battery_pct": 1.5, "charging": false}),
        json!({"on_ac": false, "battery_pct": -1, "charging": false}),
        json!({"on_ac": false, "battery_pct": 15, "charging": false, "remaining_mins": -3}),
    ] {
        let error = client
            .query_one(
                "select spawn_node_record($1)",
                &[&with(
                    with(beat(join), "name", json!("mac24")),
                    "power",
                    bad.clone(),
                )],
            )
            .expect_err("a bad power");
        assert_eq!(
            error.code(),
            Some(&SqlState::INVALID_PARAMETER_VALUE),
            "{bad}"
        );
        let message = error
            .as_db_error()
            .map(|db| db.message().to_string())
            .unwrap_or_default();
        assert!(message.contains("power"), "{bad}: {message}");
    }
    assert_eq!(counts(&mut client).0, before, "nothing recorded");
    // An explicit null is no power.
    store
        .node_record(&with(
            with(beat(join), "name", json!("mac24")),
            "power",
            Value::Null,
        ))
        .expect("a null power");
    assert_eq!(named("mac24")["power"], Value::Null);
}
