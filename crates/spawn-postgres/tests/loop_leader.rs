//! `spawn loop`'s leader lock (`PostgresStore::loop_leader_try_lock`): one
//! session per schema holds it, a second loop's session sees `false` and
//! stays a standby, and the lock passes to the standby only once the
//! leader's session is gone (closed, or killed as a SIGKILL leaves it). The
//! try writes nothing, and its namespace never meets the Bridge's lock.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use std::time::{Duration, Instant};

use postgres::Client;
use spawn_core::port::CommandQueue;
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, store};

/// How long a closed or killed session may take to leave the server.
const GONE_WITHIN: Duration = Duration::from_secs(10);

/// The events of the schema `client` reads.
fn events(client: &mut Client) -> i64 {
    client
        .query_one("select count(*) from spawn_events", &[])
        .expect("count the events")
        .get(0)
}

/// The server sessions holding this schema's leader lock.
fn leader_pids(client: &mut Client) -> Vec<i32> {
    client
        .query(
            "select l.pid from pg_locks l
              where l.locktype = 'advisory' and l.granted
                and l.database = (select oid from pg_database where datname = current_database())
                and l.classid = 1399957339::oid
                and l.objid = hashtext(current_schema() || ':loop')::oid
                and l.objsubid = 2",
            &[],
        )
        .expect("the leader lock's holders")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Ask `standby` for the lock until it takes it, within [`GONE_WITHIN`].
fn taken_within(standby: &PostgresStore) -> bool {
    let deadline = Instant::now() + GONE_WITHIN;
    loop {
        if standby.loop_leader_try_lock().expect("the try") {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn one_session_per_schema_holds_the_leader_lock_and_the_try_writes_nothing() {
    let (leader, schema) = store("loop_leader_one");
    let standby = schema.store();
    let mut client = admin(&schema);
    let before = events(&mut client);
    assert!(leader.loop_leader_try_lock().expect("the first try"));
    assert!(
        !standby
            .loop_leader_try_lock()
            .expect("the second loop's try")
    );
    assert!(
        !standby.loop_leader_try_lock().expect("asked again"),
        "a standby stays a standby while the leader's session lives"
    );
    assert_eq!(leader_pids(&mut client).len(), 1, "one holder");
    assert_eq!(events(&mut client), before, "a try appends no event");
    // Another schema has a leader of its own.
    let (other, _other_schema) = store("loop_leader_other");
    assert!(other.loop_leader_try_lock().expect("another schema's try"));
}

#[test]
fn the_lock_passes_to_the_standby_only_once_the_leader_session_closes() {
    let (leader, schema) = store("loop_leader_close");
    let standby = schema.store();
    assert!(leader.loop_leader_try_lock().expect("the leader's try"));
    assert!(!standby.loop_leader_try_lock().expect("the standby's try"));
    // The loop's exit: its store, and the session with it, is dropped.
    drop(leader);
    assert!(
        taken_within(&standby),
        "the standby takes the lock once the leader's session is gone"
    );
    let late = schema.store();
    assert!(
        !late.loop_leader_try_lock().expect("a third loop's try"),
        "the standby leads now"
    );
    assert_eq!(leader_pids(&mut admin(&schema)).len(), 1);
}

#[test]
fn a_killed_leader_session_frees_the_lock_and_answers_no_more() {
    let (leader, schema) = store("loop_leader_killed");
    let standby = schema.store();
    assert!(leader.loop_leader_try_lock().expect("the leader's try"));
    let mut client = admin(&schema);
    let holders = leader_pids(&mut client);
    assert_eq!(holders.len(), 1);
    // As a SIGKILL of the loop, or a server that drops the connection.
    let terminated: bool = client
        .query_one("select pg_terminate_backend($1)", &[&holders[0]])
        .expect("terminate the leader's session")
        .get(0);
    assert!(terminated);
    assert!(
        taken_within(&standby),
        "the standby takes the lock once the killed session is gone"
    );
    assert!(
        leader.loop_leader_try_lock().is_err(),
        "the old leader's store fails, so its loop reconnects and asks again"
    );
}

#[test]
fn the_leader_lock_and_a_bridge_lock_never_collide() {
    let (leader, schema) = store("loop_leader_bridge");
    let standby = schema.store();
    assert!(leader.loop_leader_try_lock().expect("the leader's try"));
    let (_ownership, _) = leader
        .recover_worker("loop-leader-worker")
        .expect("the leader's Bridge takes its worker lock beside the leader lock");
    assert!(
        standby.recover_worker("loop-leader-worker").is_err(),
        "the worker lock is still the Bridge's own"
    );
    assert!(!standby.loop_leader_try_lock().expect("the standby's try"));
    let mut client = admin(&schema);
    assert_eq!(leader_pids(&mut client).len(), 1);
    let bridges: i64 = client
        .query_one(
            "select count(*) from pg_locks l
              where l.locktype = 'advisory' and l.granted
                and l.database = (select oid from pg_database where datname = current_database())
                and l.classid = 1399957338::oid
                and l.objid = hashtext(current_schema() || ':bridge:loop-leader-worker')::oid",
            &[],
        )
        .expect("the worker lock")
        .get(0);
    assert_eq!(bridges, 1, "the Bridge's lock is in its own namespace");
}
