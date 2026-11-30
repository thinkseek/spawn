//! `spawn loop`'s leader lock and fencing epoch (`loop_fence.rs`): one
//! session per scope leads, a second stands by and writes nothing, the lock
//! passes only once the leader's session is gone, and each lead moves the
//! scope's epoch. A scope is the schema `spawn_events` resolves in and a
//! Bridge shard: shards lead apart, and a search path with an empty schema
//! ahead of the fleet's still names the fleet's. A connection fenced at an
//! epoch a newer lead moved past writes nothing, refused with
//! `StoreError::Fenced`. The leader lock never meets the Bridge's.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use std::time::{Duration, Instant};

use postgres::Client;
use spawn_core::port::{BridgeShard, CommandQueue, StoreError};
use spawn_postgres::testing::test_connect_options;
use spawn_postgres::{Lead, LoopFence, LoopScope, PostgresStore};

mod common;
use common::{Schema, admin, schema_url, store, url};

/// How long a closed or killed session may take to leave the server.
const GONE_WITHIN: Duration = Duration::from_secs(10);

fn events(client: &mut Client) -> i64 {
    client
        .query_one("select count(*) from spawn_events", &[])
        .expect("count the events")
        .get(0)
}

/// `store`'s scope as an unsharded loop's.
fn scope(store: &PostgresStore) -> LoopScope {
    store
        .loop_scope(BridgeShard::All)
        .expect("resolve the scope")
        .expect("spawn_events resolves")
}

fn lead(store: &PostgresStore, scope: &LoopScope) -> Option<LoopFence> {
    match store.loop_lead(scope).expect("the try") {
        Lead::Leader(fence) => Some(fence),
        Lead::Standby => None,
    }
}

/// Try `standby` until it leads, within [`GONE_WITHIN`].
fn leads_within(standby: &PostgresStore, scope: &LoopScope) -> Option<LoopFence> {
    let deadline = Instant::now() + GONE_WITHIN;
    loop {
        if let Some(fence) = lead(standby, scope) {
            return Some(fence);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The server sessions holding `scope`'s leader lock.
fn holders(client: &mut Client, scope: &LoopScope) -> Vec<i32> {
    client
        .query(
            "select l.pid from pg_locks l
              where l.locktype = 'advisory' and l.granted
                and l.database = (select oid from pg_database where datname = current_database())
                and l.classid = 1399957339::oid
                and l.objid = hashtext($1)::oid
                and l.objsubid = 2",
            &[&scope.key()],
        )
        .expect("the leader lock's holders")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// One loop write (a `host.storage` sample) marked with `writer`.
fn write(store: &PostgresStore, writer: &str) -> Result<i64, StoreError> {
    store.host_record(&serde_json::json!({
        "type": "host.storage",
        "archive_bytes": 0, "archive_files": 0, "projects_bytes": 0, "projects_files": 0,
        "writer": writer,
    }))
}

#[test]
fn one_session_per_scope_leads_a_standby_writes_nothing_and_each_lead_moves_the_epoch() {
    let (first, schema) = store("loop_lead_one");
    let second = schema.store();
    let mut client = admin(&schema);
    let scope = scope(&first);
    assert_eq!(first.loop_epoch(&scope).expect("the epoch"), None);
    let before = events(&mut client);
    let fence = lead(&first, &scope).expect("the first loop leads");
    assert_eq!(fence.epoch(), 1);
    assert_eq!(fence.scope(), scope.key());
    assert_eq!(lead(&second, &scope), None, "the second loop stands by");
    assert_eq!(
        lead(&second, &scope),
        None,
        "and stays a standby, asked again"
    );
    assert_eq!(holders(&mut client, &scope).len(), 1);
    assert_eq!(events(&mut client), before, "a try appends no event");
    assert_eq!(first.loop_epoch(&scope).expect("the epoch"), Some(1));
    // The first loop exits: its session, and the lock, close with it.
    drop(first);
    let next = leads_within(&second, &scope).expect("the standby leads once it is gone");
    assert_eq!(next.epoch(), 2, "each lead moves the epoch one up");
    assert_eq!(
        lead(&schema.store(), &scope),
        None,
        "the second loop leads now"
    );
}

#[test]
fn each_shard_is_a_scope_of_its_own_and_unsharded_is_shard_zero_of_one() {
    let (zero, schema) = store("loop_lead_shards");
    let one = schema.store();
    let again = schema.store();
    let half = |store: &PostgresStore, index| {
        store
            .loop_scope(BridgeShard::partition(index, 2).expect("a shard"))
            .expect("resolve")
            .expect("spawn_events resolves")
    };
    let (zero_scope, one_scope) = (half(&zero, 0), half(&one, 1));
    assert_ne!(zero_scope.key(), one_scope.key());
    assert!(lead(&zero, &zero_scope).is_some(), "shard 0/2 leads");
    assert!(
        lead(&one, &one_scope).is_some(),
        "shard 1/2 leads beside it"
    );
    assert_eq!(
        lead(&again, &half(&again, 0)),
        None,
        "a second loop of shard 0/2 stands by"
    );
    let all = scope(&again);
    let zero_of_one = again
        .loop_scope(BridgeShard::partition(0, 1).expect("a shard"))
        .expect("resolve")
        .expect("spawn_events resolves");
    assert_eq!(all, zero_of_one, "unsharded is 0/1");
    assert_eq!(all.key(), format!("{}:0/1", all.schema_oid()));
}

#[test]
fn the_scope_is_where_spawn_events_resolves_not_the_first_schema_of_the_path() {
    let (plain, schema) = store("loop_lead_path");
    let empty = Schema::new("loop_lead_path_empty");
    admin(&schema)
        .batch_execute(&format!("create schema {}", &*empty))
        .expect("an empty schema");
    let ahead = PostgresStore::connect_with_options(
        &schema_url(&format!("{}%2C{}", &*empty, &*schema)),
        &test_connect_options(),
    )
    .expect("a session with the empty schema first");
    let mut probe = Client::connect(&url(), postgres::NoTls).expect("a probe connection");
    probe
        .batch_execute(&format!("set search_path to {}, {}", &*empty, &*schema))
        .expect("the same search path");
    let current: String = probe
        .query_one("select current_schema()", &[])
        .expect("current_schema")
        .get(0);
    assert_eq!(current, *empty, "current_schema() is the empty one");
    drop(probe);
    let (ahead_scope, plain_scope) = (scope(&ahead), scope(&plain));
    assert_eq!(ahead_scope, plain_scope, "both name the event log's schema");
    assert!(lead(&ahead, &ahead_scope).is_some());
    assert_eq!(lead(&plain, &plain_scope), None, "one leader for the fleet");
    // A session where the event log resolves nowhere leads nothing, and
    // says so as a value, never a panic.
    let nowhere = PostgresStore::connect_with_options(&schema_url(&empty), &test_connect_options())
        .expect("a session in the empty schema alone");
    assert_eq!(nowhere.loop_scope(BridgeShard::All).expect("resolve"), None);
    drop((ahead, nowhere));
}

#[test]
fn a_connection_fenced_at_a_past_epoch_writes_nothing_and_is_refused_typed() {
    let (leader, schema) = store("loop_lead_fence");
    let scope = scope(&leader);
    let fence = lead(&leader, &scope).expect("leads");
    let runtime = schema
        .store()
        .fenced(&fence)
        .expect("fence the runtime's store");
    let derived = runtime.new_connection().expect("a connection made from it");
    let mut client = admin(&schema);
    write(&runtime, "A").expect("the leader's term writes");
    write(&derived, "A").expect("so does a connection made from its store");
    write(&leader, "A").expect("and its lock session, which carries the fence");
    // Its lock session dies; the runtime's connections live on.
    let pid = holders(&mut client, &scope)[0];
    client
        .execute("select pg_terminate_backend($1)", &[&pid])
        .expect("terminate the leader's session");
    let successor = schema.store();
    let next = leads_within(&successor, &scope).expect("a successor leads");
    assert_eq!(next.epoch(), 2);
    let before = events(&mut client);
    for store in [&runtime, &derived] {
        match write(store, "A") {
            Err(StoreError::Fenced(why)) => assert!(why.contains("epoch 2"), "{why}"),
            other => panic!("a stale term's write is refused as fenced, not {other:?}"),
        }
    }
    assert!(
        spawn_core::port::is_fenced(&write(&runtime, "A").expect_err("refused").to_string()),
        "its text says so too"
    );
    assert_eq!(events(&mut client), before, "the stale term wrote nothing");
    write(&successor, "B").expect("the successor's lock session writes");
    let unfenced =
        PostgresStore::connect_with_options(&schema_url(&schema), &test_connect_options())
            .expect("an unfenced store");
    write(&unfenced, "serve").expect("a connection with no fence is never checked");
    assert_eq!(events(&mut client), before + 2);
}

#[test]
fn a_killed_leader_session_frees_the_lock_and_its_store_answers_no_more() {
    let (leader, schema) = store("loop_lead_killed");
    let standby = schema.store();
    let scope = scope(&leader);
    assert!(lead(&leader, &scope).is_some());
    let mut client = admin(&schema);
    let pid = holders(&mut client, &scope)[0];
    let terminated: bool = client
        .query_one("select pg_terminate_backend($1)", &[&pid])
        .expect("terminate the leader's session")
        .get(0);
    assert!(terminated);
    assert!(leads_within(&standby, &scope).is_some());
    let error = leader
        .loop_lead(&scope)
        .expect_err("the old session is gone");
    assert!(
        matches!(error, StoreError::Unreachable(_)),
        "an outage, so the loop paces itself and opens a new session: {error:?}"
    );
}

#[test]
fn the_leader_lock_and_a_bridge_lock_never_collide() {
    let (leader, schema) = store("loop_lead_bridge");
    let standby = schema.store();
    let scope = scope(&leader);
    assert!(lead(&leader, &scope).is_some());
    let (_ownership, _) = leader
        .recover_worker("loop-leader-worker")
        .expect("the leader's Bridge takes its worker lock beside the leader lock");
    assert!(standby.recover_worker("loop-leader-worker").is_err());
    assert_eq!(lead(&standby, &scope), None);
    assert_eq!(holders(&mut admin(&schema), &scope).len(), 1);
}
