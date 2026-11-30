//! Two loops' sessions over one real schema (`SPAWN_TEST_DATABASE_URL`):
//! the first leads, the second stands by and appends nothing, and the lead
//! passes only once the leader's session is gone (closed, or killed as a
//! SIGKILL or a lost connection leaves it).

use std::time::{Duration, Instant};

use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use super::{Role, Session};

/// How long a closed or killed session may take to leave the server.
const GONE_WITHIN: Duration = Duration::from_secs(10);

/// One claim from `session`, opening `schema`'s store when it is closed.
fn claimed(session: Session, schema: &TestSchema) -> Session {
    session
        .claim(|| Ok(schema.store()))
        .expect("a claim on a live server")
}

/// Claim again until `session` leads, within [`GONE_WITHIN`].
fn leads_within(mut session: Session, schema: &TestSchema) -> Session {
    let deadline = Instant::now() + GONE_WITHIN;
    loop {
        session = claimed(session, schema);
        if session.role() == Role::Leader || Instant::now() >= deadline {
            return session;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// An owner connection in `schema`.
fn admin(schema: &TestSchema) -> postgres::Client {
    let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin");
    client
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .expect("the schema");
    client
}

#[test]
fn a_second_loop_stands_by_appends_nothing_and_leads_once_the_first_closes() {
    let schema = TestSchema::new("loop_leader_session");
    let first = claimed(Session::Closed, &schema);
    assert_eq!(first.role(), Role::Leader);
    let store = first.leading().expect("the leader's store").clone();
    let before = store.watermark().expect("the watermark");
    let second = claimed(Session::Closed, &schema);
    assert_eq!(second.role(), Role::Standby);
    assert!(
        second.leading().is_none(),
        "a standby has no store to act on"
    );
    let second = claimed(second, &schema);
    assert_eq!(
        second.role(),
        Role::Standby,
        "asked again on its own session, it still stands by"
    );
    assert_eq!(
        store.watermark().expect("the watermark"),
        before,
        "standing by appends no event"
    );
    // The first loop exits: its session, and the lock, close with it.
    drop(store);
    drop(first);
    let second = leads_within(second, &schema);
    assert_eq!(second.role(), Role::Leader);
    let third = claimed(Session::Closed, &schema);
    assert_eq!(third.role(), Role::Standby, "the second loop leads now");
}

#[test]
fn a_leader_opens_and_asks_nothing_and_an_open_that_fails_leaves_no_store() {
    let schema = TestSchema::new("loop_leader_keep");
    let first = claimed(Session::Closed, &schema);
    let first = first
        .claim(|| -> Result<PostgresStore, String> { panic!("a leader opens no store") })
        .expect("a leader stays one");
    assert_eq!(first.role(), Role::Leader);
    let refused = Session::Closed.claim(|| Err("database unreachable: refused".to_string()));
    assert!(
        refused
            .err()
            .is_some_and(|error| spawn_core::port::is_unreachable(&error)),
        "an outage stays an outage, so the loop paces itself on it"
    );
}

#[test]
fn a_standby_whose_session_died_fails_its_claim_and_the_next_one_reopens() {
    let schema = TestSchema::new("loop_leader_dead");
    let first = claimed(Session::Closed, &schema);
    let second = claimed(Session::Closed, &schema);
    assert_eq!(second.role(), Role::Standby);
    let mut client = admin(&schema);
    // Every session of this schema's stores but the leader's: the standby's.
    let leader_pid: i32 = client
        .query_one(
            "select l.pid from pg_locks l
              where l.locktype = 'advisory' and l.granted
                and l.database = (select oid from pg_database where datname = current_database())
                and l.classid = 1399957339::oid
                and l.objid = hashtext(current_schema() || ':loop')::oid",
            &[],
        )
        .expect("the leader's session")
        .get(0);
    client
        .execute(
            "select pg_terminate_backend(pid) from pg_stat_activity
              where application_name = $1 and pid <> $2 and pid <> pg_backend_pid()",
            &[&schema.name(), &leader_pid],
        )
        .expect("kill the standby's session");
    let error = second
        .claim(|| unreachable!("a standby asks on its own session"))
        .err()
        .expect("a dead session fails the claim");
    assert!(error.starts_with("leader lock: "), "{error}");
    // Its next pass opens a store again, and stands by again.
    let reopened = claimed(Session::Closed, &schema);
    assert_eq!(reopened.role(), Role::Standby);
    drop(first);
}
