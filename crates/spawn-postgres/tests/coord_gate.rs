//! A mission's gate and its accepted tasks' leases, on a real PostgreSQL
//! (`SPAWN_TEST_DATABASE_URL`): removing the gate closes the accepted tasks
//! and frees their leases; restoring it opens them again, so they take
//! their latest contract's leases back, unless one collides with a lease
//! another task took meanwhile or with another reopened task's, which
//! refuses the gate with 23P01 and leaves the mission ungated, until the
//! owner cancels one of a colliding pair; a stale verdict that accepts a
//! task by review once the gate is gone frees its leases; and a late
//! acceptance once the gate is gone is refused, so the task stays
//! `reported` (never `landing`, which no gate lands) for a person to judge.
//! Live and on refold alike.

use postgres::Client;
use serde_json::json;
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{Acceptance, Canonical, FileLockLease, NonEmpty};
use spawn_core::port::StoreError;
use spawn_postgres::{PostgresStore, ReviewAttribution};

mod common;
use common::coord::{contract, lease, refusal, report};
use common::{admin, store};

const GATE: &str = "/tmp/gate.sh";

/// The repository every task here is worked in: its mission's source.
const SOURCE: &str = "/tmp/spawn-coord-repo";

fn mission(store: &PostgresStore, text: &str) -> i64 {
    store
        .mission_add(text, &json!(["/tmp/spawn-coord-repo"]), "human")
        .expect("a mission")
}

fn task(store: &PostgresStore, mission: i64, brief: &str) -> i64 {
    store
        .task_assign(mission, "ephemeral", "w", brief, "default")
        .expect("a task")
}

/// `task`'s first contract on `source`, holding `leases`.
fn hold(
    store: &PostgresStore,
    mission: i64,
    task: i64,
    source: &str,
    leases: &[FileLockLease],
) -> Result<i64, StoreError> {
    let mut c = contract(task, mission, source, 1, leases);
    c.acceptance = NonEmpty::new(vec![Acceptance::Review {}]).expect("review acceptance");
    store.task_contract(&c)
}

/// Accept an already-reported task using signed attribution when contracted.
fn accept_reported(store: &PostgresStore, task: i64) {
    if let Some(held) = store.task_contract_held(task).expect("contract") {
        let handoff_digest = common::coord::sealed(task, &held.contract)
            .digest()
            .expect("handoff digest")
            .to_string();
        let sig = "R".repeat(86);
        store
            .task_review_attributed(
                task,
                true,
                "",
                None,
                ReviewAttribution {
                    by: "human-reviewer",
                    handoff_digest: Some(&handoff_digest),
                    attestation_signature: Some(&sig),
                },
            )
            .expect("accept contracted");
    } else {
        store.task_review(task, true, "", None).expect("accept");
    }
}

/// Delivered, reported (sealed, when it has a contract) and accepted by
/// review.
fn accept(store: &PostgresStore, task: i64) {
    store.task_delivered(task, 1).expect("deliver");
    assert!(report(store, task));
    accept_reported(store, task);
}

/// `spawn_mission_configure` with `gate`, by review, as the owner.
fn configure(client: &mut Client, mission: i64, gate: Option<&str>) -> Result<(), postgres::Error> {
    configure_by(client, mission, gate, "review")
}

/// `spawn_mission_configure` with `gate`, accepted by `accept`, as the owner.
fn configure_by(
    client: &mut Client,
    mission: i64,
    gate: Option<&str>,
    accept: &str,
) -> Result<(), postgres::Error> {
    client
        .execute(
            "select spawn_mission_configure($1, $2, $3, null, null)",
            &[&mission, &gate, &accept],
        )
        .map(drop)
}

fn assert_refused_gate(client: &mut Client, mission: i64, holder: i64) {
    let error = configure(client, mission, Some(GATE)).expect_err("the gate is refused");
    let (code, message) = refusal(&error);
    assert_eq!(code, "23P01", "{message}");
    assert!(
        message.contains(&format!("with task {holder} ")),
        "{message}"
    );
    let gate: Option<String> = client
        .query_one(
            "select gate from mission_missions where id = $1",
            &[&mission],
        )
        .expect("the mission")
        .get(0);
    assert_eq!(gate, None, "the mission stays ungated");
}

fn leases_of(client: &mut Client, task: i64) -> i64 {
    client
        .query_one(
            "select count(*) from coord_leases where task = $1",
            &[&task],
        )
        .expect("the leases")
        .get(0)
}

fn refold(client: &mut Client) {
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
}

#[test]
fn a_gate_removed_frees_accepted_leases_and_restored_takes_them_back_or_is_refused() {
    let (store, schema) = store("coord_gate_restore");
    let m = mission(&store, "gated");
    let mut client = admin(&schema);
    configure(&mut client, m, Some(GATE)).expect("a gate");
    let accepted = task(&store, m, "accepted");
    hold(&store, m, accepted, SOURCE, &[lease("src/x.rs", Exclusive)]).expect("holds src/x.rs");
    accept(&store, accepted);
    assert_eq!(leases_of(&mut client, accepted), 1, "a gate still lands it");

    configure(&mut client, m, None).expect("the gate removed");
    assert_eq!(leases_of(&mut client, accepted), 0, "nothing lands it now");
    refold(&mut client);
    assert_eq!(leases_of(&mut client, accepted), 0, "nor after a refold");

    // Meanwhile another task takes an overlapping lease: no gate comes back.
    let other = task(&store, m, "other");
    hold(&store, m, other, SOURCE, &[lease("src/", Shared)]).expect("the path is free");
    assert_refused_gate(&mut client, m, other);
    assert_eq!(leases_of(&mut client, accepted), 0);

    store.task_cancel(other).expect("cancel");
    configure(&mut client, m, Some(GATE)).expect("the gate restored");
    assert_eq!(leases_of(&mut client, accepted), 1, "taken back");
    refold(&mut client);
    assert_eq!(leases_of(&mut client, accepted), 1, "taken back on refold");
    let late = task(&store, m, "late");
    match hold(&store, m, late, SOURCE, &[lease("src/x.rs", Shared)]) {
        Err(StoreError::Rejected(message)) => assert!(
            message.contains(&format!("those task {accepted} holds on {SOURCE}")),
            "{message}"
        ),
        other => panic!("expected a collision with task {accepted}, got {other:?}"),
    }
}

#[test]
fn a_gate_is_refused_when_two_reopened_tasks_collide() {
    let (store, schema) = store("coord_gate_pair");
    let m = mission(&store, "ungated");
    let mut client = admin(&schema);
    // Accepted with no gate, each closes and frees its lease for the next.
    let [first, second] = ["first", "second"].map(|brief| task(&store, m, brief));
    for t in [first, second] {
        hold(&store, m, t, SOURCE, &[lease("src/a.rs", Exclusive)]).expect("free");
        accept(&store, t);
        assert_eq!(leases_of(&mut client, t), 0, "closed: no gate lands it");
    }
    assert_refused_gate(&mut client, m, second);
    assert_eq!(leases_of(&mut client, first), 0);
    assert_eq!(leases_of(&mut client, second), 0);
    refold(&mut client);
    assert_eq!(
        leases_of(&mut client, first) + leases_of(&mut client, second),
        0
    );
    // The owner settles the pair: a contracted accepted task is cancelled,
    // and the gate comes back with the other's leases.
    store
        .task_cancel(second)
        .expect("cancel a contracted accepted task");
    configure(&mut client, m, Some(GATE)).expect("the gate restored");
    assert_eq!(leases_of(&mut client, first), 1, "taken back");
    assert_eq!(leases_of(&mut client, second), 0, "cancelled");
    refold(&mut client);
    assert_eq!(leases_of(&mut client, first), 1, "taken back on refold");
    assert_eq!(leases_of(&mut client, second), 0);
    // An accepted task with no contract, on an ungated mission, is closed.
    let plain = mission(&store, "plain");
    let done = task(&store, plain, "done");
    accept(&store, done);
    let error = store.task_cancel(done).expect_err("accepted is final");
    assert!(error.to_string().contains("already closed"), "{error}");
}

/// A task holding `src/x.rs`, reported on a mission its gate accepts, and
/// then the gate removed (accepted by review): still `reported`, so open.
fn reported_past_its_gate(store: &PostgresStore, client: &mut Client) -> i64 {
    let m = mission(store, "gated");
    configure_by(client, m, Some(GATE), "gate").expect("a gate it accepts by");
    let reported = task(store, m, "reported");
    hold(store, m, reported, SOURCE, &[lease("src/x.rs", Exclusive)]).expect("holds");
    store.task_delivered(reported, 1).expect("deliver");
    assert!(
        report(store, reported),
        "a handoff sealed under its contract"
    );
    configure(client, m, None).expect("the gate removed, accepted by review");
    assert_eq!(leases_of(client, reported), 1, "still reported: open");
    reported
}

fn state_of(client: &mut Client, task: i64) -> String {
    client
        .query_one("select state from mission_tasks where id = $1", &[&task])
        .expect("the task")
        .get(0)
}

/// After a refold too, `freed` holds no lease and `src/x.rs` is free.
fn assert_freed(store: &PostgresStore, client: &mut Client, freed: i64) {
    assert_eq!(leases_of(client, freed), 0, "closed: nothing lands it");
    refold(client);
    assert_eq!(leases_of(client, freed), 0, "nor after a refold");
    let m: i64 = client
        .query_one(
            "select mission_id from mission_tasks where id = $1",
            &[&freed],
        )
        .expect("the task")
        .get(0);
    let other = task(store, m, "other");
    hold(store, m, other, SOURCE, &[lease("src/x.rs", Exclusive)]).expect("the path is free");
}

#[test]
fn a_stale_verdict_after_the_gate_is_gone_frees_the_leases() {
    let (store, schema) = store("coord_gate_stale");
    let mut client = admin(&schema);
    let reported = reported_past_its_gate(&store, &mut client);
    // The gate's judging from before lands now: stale, so review accepts it.
    store
        .integrator_record(&json!({"type": "task.gated", "id": reported, "revision": 0,
                                   "verdict": "stale", "base": "b", "reason": "stale",
                                   "log": "no verdict"}))
        .expect("a stale verdict");
    assert_eq!(state_of(&mut client, reported), "accepted");
    assert_freed(&store, &mut client, reported);
}

#[test]
fn a_late_acceptance_after_the_gate_is_gone_is_refused() {
    let (store, schema) = store("coord_gate_late_accept");
    let mut client = admin(&schema);
    let reported = reported_past_its_gate(&store, &mut client);
    // The gate's judging from before ends in an acceptance: no gate lands it.
    let error = store
        .integrator_record(&json!({"type": "task.gated", "id": reported, "revision": 0,
                                   "verdict": "accepted", "class": "code", "base": "b",
                                   "candidate": "c", "metric": "1.0"}))
        .expect_err("no gate's acceptance");
    assert!(
        error.to_string().contains("of a mission with no gate"),
        "{error}"
    );
    assert_eq!(state_of(&mut client, reported), "reported", "never landing");
    assert_eq!(leases_of(&mut client, reported), 1, "still open");
    refold(&mut client);
    assert_eq!(state_of(&mut client, reported), "reported");
    assert_eq!(leases_of(&mut client, reported), 1);
    // A person judges it instead: accepted, it closes and lets its path go.
    accept_reported(&store, reported);
    assert_eq!(state_of(&mut client, reported), "accepted");
    assert_freed(&store, &mut client, reported);
}
