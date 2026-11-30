//! Loops' sessions over one real schema (`SPAWN_TEST_DATABASE_URL`): the
//! first leads and builds its runtime, the second stands by, builds
//! nothing and appends nothing, and the lead passes only once the leader's
//! session is gone. Giving a term up drops its runtime while the lock is
//! still held; a build that fails gives the lock up; shards lead apart; a
//! session where the event log resolves nowhere is a startup error.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use spawn_core::port::BridgeShard;
use spawn_postgres::testing::{TestSchema, test_connect_options};
use spawn_postgres::{LoopFence, PostgresStore};

use super::{ClaimError, Role, Session};

/// How long a closed or killed session may take to leave the server.
const GONE_WITHIN: Duration = Duration::from_secs(10);

/// A stand-in runtime: its fence, and on drop whether the scope's lock was
/// still held then (read on an owner connection of its own).
struct Probe {
    fence: LoopFence,
    url: String,
    held_at_drop: Arc<Mutex<Option<bool>>>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        let held = !holders(&mut owner(&self.url), self.fence.scope()).is_empty();
        *self
            .held_at_drop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(held);
    }
}

fn owner(url: &str) -> postgres::Client {
    postgres::Client::connect(url, postgres::NoTls).expect("an owner connection")
}

/// The sessions holding the leader lock of the scope keyed `scope`.
fn holders(client: &mut postgres::Client, scope: &str) -> Vec<i32> {
    client
        .query(
            "select l.pid from pg_locks l
              where l.locktype = 'advisory' and l.granted
                and l.database = (select oid from pg_database where datname = current_database())
                and l.classid = 1399957339::oid and l.objid = hashtext($1)::oid
                and l.objsubid = 2",
            &[&scope],
        )
        .expect("the lock's holders")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// A builder of [`Probe`]s for `claim`, recording into `seen`.
fn builder(
    schema: &TestSchema,
    seen: &Arc<Mutex<Option<bool>>>,
) -> impl Fn(&LoopFence) -> Result<Probe, String> {
    let url = schema.url().to_string();
    let seen = Arc::clone(seen);
    move |fence: &LoopFence| {
        Ok(Probe {
            fence: fence.clone(),
            url: url.clone(),
            held_at_drop: Arc::clone(&seen),
        })
    }
}

/// One claim as an unsharded loop, opening `schema`'s store when closed.
fn claimed(session: Session<Probe>, schema: &TestSchema) -> Session<Probe> {
    let seen = Arc::new(Mutex::new(None));
    session
        .claim(
            BridgeShard::All,
            || Ok(schema.store()),
            builder(schema, &seen),
        )
        .expect("a claim on a live server")
}

/// Claim again until `session` leads, within [`GONE_WITHIN`].
fn leads_within(mut session: Session<Probe>, schema: &TestSchema) -> Session<Probe> {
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
    let mut client = owner(schema.url());
    client
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .expect("the schema");
    client
}

fn events(client: &mut postgres::Client) -> i64 {
    client
        .query_one("select count(*) from spawn_events", &[])
        .expect("count the events")
        .get(0)
}

#[test]
fn a_second_loop_stands_by_builds_nothing_and_leads_once_the_first_closes() {
    let schema = TestSchema::new("loop_leader_session");
    let mut client = admin(&schema);
    let first = claimed(Session::Closed, &schema);
    assert_eq!(first.role(), Role::Leader);
    assert_eq!(first.fence().map(LoopFence::epoch), Some(1));
    assert!(first.runtime().is_some(), "a leader acts with its runtime");
    let before = events(&mut client);
    let second = claimed(Session::Closed, &schema);
    assert_eq!(second.role(), Role::Standby);
    assert!(second.runtime().is_none(), "a standby builds nothing");
    let second = claimed(second, &schema);
    assert_eq!(
        second.role(),
        Role::Standby,
        "asked again, it still stands by"
    );
    assert_eq!(events(&mut client), before, "standing by appends no event");
    drop(first);
    let second = leads_within(second, &schema);
    assert_eq!(second.role(), Role::Leader);
    assert_eq!(second.fence().map(LoopFence::epoch), Some(2));
    let third = claimed(Session::Closed, &schema);
    assert_eq!(third.role(), Role::Standby, "the second loop leads now");
}

#[test]
fn giving_a_term_up_drops_its_runtime_while_the_lock_is_still_held() {
    let schema = TestSchema::new("loop_leader_order");
    let seen = Arc::new(Mutex::new(None));
    let leader = Session::Closed
        .claim(
            BridgeShard::All,
            || Ok(schema.store()),
            builder(&schema, &seen),
        )
        .expect("leads");
    let scope = leader.fence().expect("a term").scope().to_string();
    drop(leader);
    assert_eq!(
        *seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        Some(true),
        "the runtime went first, the lock still held"
    );
    let deadline = Instant::now() + GONE_WITHIN;
    while !holders(&mut admin(&schema), &scope).is_empty() {
        assert!(Instant::now() < deadline, "the lock goes with the session");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_runtime_that_cannot_be_built_gives_the_lock_up() {
    let schema = TestSchema::new("loop_leader_build");
    let failed = Session::<Probe>::Closed.claim(
        BridgeShard::All,
        || Ok(schema.store()),
        |_| Err("Bridge worker spawn-worker is still owned by a live process".to_string()),
    );
    assert!(
        matches!(&failed, Err(ClaimError::Build(why)) if why.contains("still owned")),
        "the build's error comes back as one"
    );
    drop(failed);
    let next = leads_within(Session::Closed, &schema);
    assert_eq!(next.role(), Role::Leader, "the lock went with the session");
}

#[test]
fn a_leader_asks_nothing_and_an_open_that_fails_leaves_no_store() {
    let schema = TestSchema::new("loop_leader_keep");
    let first = claimed(Session::Closed, &schema);
    let first = first
        .claim(
            BridgeShard::All,
            || -> Result<PostgresStore, String> { panic!("a leader opens no store") },
            |_| -> Result<Probe, String> { panic!("a leader builds nothing again") },
        )
        .expect("a leader stays one");
    assert_eq!(first.role(), Role::Leader);
    let refused = Session::<Probe>::Closed.claim(
        BridgeShard::All,
        || Err("database unreachable: refused".to_string()),
        |_| panic!("nothing to build"),
    );
    assert!(
        matches!(&refused, Err(ClaimError::Store(why)) if spawn_core::port::is_unreachable(why)),
        "an outage stays an outage, so the loop paces itself on it"
    );
}

#[test]
fn shards_lead_apart_and_a_second_loop_of_one_shard_stands_by() {
    let schema = TestSchema::new("loop_leader_shards");
    let seen = Arc::new(Mutex::new(None));
    let as_shard = |index: u16, session: Session<Probe>| {
        session
            .claim(
                BridgeShard::partition(index, 2).expect("a shard"),
                || Ok(schema.store()),
                builder(&schema, &seen),
            )
            .expect("a claim")
    };
    let zero = as_shard(0, Session::Closed);
    let one = as_shard(1, Session::Closed);
    assert_eq!((zero.role(), one.role()), (Role::Leader, Role::Leader));
    assert_eq!(as_shard(0, Session::Closed).role(), Role::Standby);
}

#[test]
fn a_session_where_the_event_log_resolves_nowhere_is_a_startup_error() {
    let schema = TestSchema::new("loop_leader_unscoped");
    let _migrated = schema.store();
    let empty = TestSchema::new("loop_leader_unscoped_empty");
    admin(&schema)
        .batch_execute(&format!("create schema {}", empty.name()))
        .expect("an empty schema");
    let url = schema.url();
    let separator = if url.contains('?') { '&' } else { '?' };
    let in_empty = format!("{url}{separator}options=-csearch_path%3D{}", empty.name());
    let refused = Session::<Probe>::Closed.claim(
        BridgeShard::All,
        || {
            PostgresStore::connect_with_options(&in_empty, &test_connect_options())
                .map_err(|error| error.to_string())
        },
        |_| panic!("nothing to build"),
    );
    assert!(matches!(refused, Err(ClaimError::Unscoped)));
}

#[test]
fn a_standby_whose_session_died_fails_its_claim_and_the_next_one_reopens() {
    let schema = TestSchema::new("loop_leader_dead");
    let first = claimed(Session::Closed, &schema);
    let scope = first.fence().expect("a term").scope().to_string();
    let second = claimed(Session::Closed, &schema);
    assert_eq!(second.role(), Role::Standby);
    let mut client = admin(&schema);
    let leader_pid = holders(&mut client, &scope)[0];
    // Every session of this schema's stores but the leader's: the standby's.
    let standby: Vec<i32> = client
        .query(
            "select pid from pg_stat_activity
              where application_name = $1 and pid <> $2 and pid <> pg_backend_pid()",
            &[&schema.name(), &leader_pid],
        )
        .expect("the standby's session")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(standby.len(), 1, "one standby session: {standby:?}");
    let terminated: bool = client
        .query_one("select pg_terminate_backend($1)", &[&standby[0]])
        .expect("kill the standby's session")
        .get(0);
    assert!(terminated);
    // Termination is only asked by the call above: wait until the backend
    // is gone before the standby asks again.
    let deadline = Instant::now() + GONE_WITHIN;
    while client
        .query_opt(
            "select 1 from pg_stat_activity where pid = $1",
            &[&standby[0]],
        )
        .expect("pg_stat_activity")
        .is_some()
    {
        assert!(Instant::now() < deadline, "the standby's backend leaves");
        std::thread::sleep(Duration::from_millis(50));
    }
    let error = second
        .claim(
            BridgeShard::All,
            || unreachable!("a standby asks on its own session"),
            |_| panic!("nothing to build"),
        )
        .err()
        .expect("a dead session fails the claim");
    assert!(matches!(error, ClaimError::Store(_)), "{error}");
    let reopened = claimed(Session::Closed, &schema);
    assert_eq!(reopened.role(), Role::Standby);
    drop(first);
}

#[test]
fn only_a_session_with_no_scope_ends_the_loop_and_every_other_claim_error_is_paced() {
    assert!(ClaimError::Unscoped.ends_loop());
    for paced in [
        ClaimError::Store("database unreachable: refused".to_string()),
        ClaimError::Store("password authentication failed".to_string()),
        ClaimError::Build("model endpoint preflight failed".to_string()),
    ] {
        assert!(!paced.ends_loop(), "{paced}");
    }
}
