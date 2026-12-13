//! When leases pass from one task to another, and when they go, on a real
//! PostgreSQL (`SPAWN_TEST_DATABASE_URL`): only a closed task of the same
//! mission and the same (real) objective that went over its budget hands
//! its leases to the task continuing it (`spawn_coord_handover_predecessor`,
//! one rule for the collision check, the fold and `spawn_objective_assign`'s
//! `p_continues`), so an open task named as continued keeps its leases
//! against its continuation and two open tasks never hold colliding ones;
//! a cancelled or landed task, or one of no objective, is never continued;
//! and a task of no objective that goes over budget, or of an objective
//! retired or solved after it (of its own mission: an `objective.solved`
//! names the mission by `id`), gives its leases up, live and on refold.

use postgres::Client;
use serde_json::json;
use spawn_core::coord::FileLockLease;
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;

mod common;
use common::coord::{contract, lease, refusal};
use common::{admin, store};

const SOURCE: &str = "/tmp/spawn-coord-repo";

fn mission(store: &PostgresStore, text: &str) -> i64 {
    store
        .mission_add(text, &json!(["/tmp/spawn-coord-repo"]), "human")
        .expect("a mission")
}

/// A gated objective mission, accepted by its gate, of resident `alpha`.
fn objective_mission(store: &PostgresStore) -> i64 {
    objective_mission_of(store, "alpha")
}

/// A gated objective mission with its own approved resident.
fn objective_mission_of(store: &PostgresStore, resident: &str) -> i64 {
    store
        .resident_propose_in(resident, "Primary resident", Some("workers"))
        .expect("propose");
    store.resident_approve(resident).expect("approve");
    let m = mission(store, "objectives");
    store
        .mission_configure(
            m,
            Some("/tmp/gate.sh"),
            "gate",
            None,
            Some(&json!({"backlog": "/tmp/backlog", "resident": resident, "workers": 2})),
            &[],
        )
        .expect("configure");
    m
}

fn task(store: &PostgresStore, mission: i64, brief: &str) -> i64 {
    store
        .task_assign(mission, "ephemeral", "w", brief, "default")
        .expect("a task")
}

/// `task`'s first contract on [`SOURCE`], holding `leases`.
fn hold(
    store: &PostgresStore,
    mission: i64,
    task: i64,
    leases: &[FileLockLease],
) -> Result<i64, StoreError> {
    store.task_contract(&contract(task, mission, SOURCE, 1, leases))
}

/// Delivered, then over its budget.
fn overrun(store: &PostgresStore, task: i64) {
    store.task_delivered(task, 1).expect("deliver");
    store
        .integrator_record(&json!({"type": "task.over_budget", "id": task,
                                   "reason": "tool cap reached", "tool_calls": 6,
                                   "budget": {"tool_calls": 5}}))
        .expect("over budget");
}

fn assert_collides(result: Result<i64, StoreError>, holder: i64) {
    match result {
        Err(StoreError::Rejected(message)) => assert!(
            message.contains(&format!("those task {holder} holds on {SOURCE}")),
            "{message} ~ {holder}"
        ),
        other => panic!("expected a collision with task {holder}, got {other:?}"),
    }
}

/// `spawn_objective_assign` continuing `continues`, as the owner.
fn continuing(
    client: &mut Client,
    mission: i64,
    objective: Option<i32>,
    continues: i64,
) -> Result<i64, postgres::Error> {
    client
        .query_one(
            "select spawn_objective_assign($1, $2, null, 'continued', $3)",
            &[&mission, &objective, &continues],
        )
        .map(|row| row.get(0))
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

/// The pairs of leases two tasks hold that collide: none, ever.
fn collisions(client: &mut Client) -> i64 {
    client
        .query_one(
            "select count(*) from coord_leases a join coord_leases b
                on a.source = b.source and a.task < b.task
               and spawn_coord_leases_conflict(a.kind, a.path, a.mode, b.kind, b.path, b.mode)",
            &[],
        )
        .expect("the collisions")
        .get(0)
}

#[test]
fn an_open_task_named_as_continued_keeps_its_leases_against_its_continuation() {
    let (store, schema) = store("coord_handover_open");
    let m = objective_mission(&store);
    let open = store
        .objective_assign(m, 2, Some("002.sh"), "Objective 2")
        .expect("assign");
    hold(&store, m, open, &[lease("src/x.rs", Exclusive)]).expect("holds src/x.rs");
    // No continuation of an open task, of another objective's, or of none.
    for (objective, continues) in [(2, open), (3, open), (3, open + 1_000)] {
        let error = store
            .objective_assign_continuing(m, objective, None, "continued", Some(continues))
            .expect_err("refused");
        assert!(
            error.to_string().contains("nothing continues it"),
            "{error}"
        );
    }
    // A row that names the open task as continued all the same, as a
    // store that never checked could have written it.
    let next = task(&store, m, "next");
    let mut client = admin(&schema);
    client
        .execute(
            "update mission_tasks set objective = 2, continues = $1 where id = $2",
            &[&open, &next],
        )
        .expect("name the open task");
    // Over budget too, so only its being open keeps its leases.
    client
        .execute(
            "update mission_tasks set over_budget = true where id = $1",
            &[&open],
        )
        .expect("mark it over budget");
    assert_collides(hold(&store, m, next, &[lease("src/x.rs", Exclusive)]), open);
    assert_collides(hold(&store, m, next, &[lease("src/", Shared)]), open);
    assert_eq!(
        leases_of(&mut client, open),
        1,
        "the open task keeps its lease"
    );
    assert_eq!(leases_of(&mut client, next), 0);
    hold(&store, m, next, &[lease("src/y.rs", Exclusive)]).expect("apart");
    assert_eq!(
        leases_of(&mut client, open),
        1,
        "next's contract takes nothing over"
    );
    assert_eq!(leases_of(&mut client, next), 1);
    assert_eq!(collisions(&mut client), 0);
}

#[test]
fn only_an_over_budget_task_of_the_same_objective_is_continued() {
    let (store, schema) = store("coord_handover_eligible");
    let m = objective_mission(&store);
    let mut client = admin(&schema);
    let cancelled = store
        .objective_assign(m, 1, None, "Objective 1")
        .expect("assign 1");
    store.task_cancel(cancelled).expect("cancel");
    let landed = store
        .objective_assign(m, 2, None, "Objective 2")
        .expect("assign 2");
    store.task_delivered(landed, 1).expect("deliver");
    assert!(
        store
            .task_reported_with(landed, "done", Some("c1"))
            .expect("report")
    );
    for record in [
        json!({"type": "task.gated", "id": landed, "revision": 0, "verdict": "accepted",
               "class": "code", "base": "b1", "candidate": "c1", "metric": "1.0"}),
        json!({"type": "task.landed", "id": landed, "from": "b1", "to": "c1"}),
    ] {
        store.integrator_record(&record).expect("gate and land");
    }
    let plain = task(&store, m, "no objective");
    overrun(&store, plain);
    let over = store
        .objective_assign(m, 4, None, "Objective 4")
        .expect("assign 4");
    overrun(&store, over);
    let state: String = client
        .query_one("select state from mission_tasks where id = $1", &[&landed])
        .expect("the task")
        .get(0);
    assert_eq!(state, "landed");
    for (label, objective, continues) in [
        ("an ordinary cancel", Some(1), cancelled),
        ("a landing", Some(2), landed),
        ("a task of no objective", Some(3), plain),
        ("no objective named", None, over),
        ("another objective", Some(5), over),
    ] {
        let error = continuing(&mut client, m, objective, continues).expect_err(label);
        let (code, message) = refusal(&error);
        assert_eq!(code, "22023", "{label}: {message}");
        assert!(
            message.contains("nothing continues it"),
            "{label}: {message}"
        );
    }
    let next = continuing(&mut client, m, Some(4), over).expect("an over-budget objective task");
    let predecessor: Option<i64> = client
        .query_one("select spawn_coord_handover_predecessor($1)", &[&next])
        .expect("the predecessor")
        .get(0);
    assert_eq!(predecessor, Some(over));
}

#[test]
fn a_task_of_no_objective_over_budget_gives_up_its_leases() {
    let (store, schema) = store("coord_handover_plain");
    let m = mission(&store, "plain");
    let plain = task(&store, m, "plain");
    hold(&store, m, plain, &[lease("src/x.rs", Exclusive)]).expect("holds src/x.rs");
    overrun(&store, plain);
    let mut client = admin(&schema);
    assert_eq!(leases_of(&mut client, plain), 0, "nothing continues it");
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(leases_of(&mut client, plain), 0, "nor after a refold");
    let other = task(&store, m, "other");
    hold(&store, m, other, &[lease("src/x.rs", Exclusive)]).expect("the path is free");
    assert_eq!(leases_of(&mut client, other), 1);
}

#[test]
fn an_overrun_of_a_retired_objective_gives_up_its_leases() {
    let (store, schema) = store("coord_handover_retired");
    let m = objective_mission(&store);
    let over = store
        .objective_assign(m, 2, None, "Objective 2")
        .expect("assign");
    hold(&store, m, over, &[lease("src/x.rs", Exclusive)]).expect("holds src/x.rs");
    overrun(&store, over);
    let mut client = admin(&schema);
    assert_eq!(leases_of(&mut client, over), 1, "kept for a continuation");
    store
        .objective_retire(
            &json!({"type": "objective.retired", "id": m, "objective": 2,
                                  "kind": "obsolete", "by": "owner", "reason": "superseded"}),
        )
        .expect("retire");
    assert_eq!(leases_of(&mut client, over), 0, "no continuation comes");
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(leases_of(&mut client, over), 0, "nor after a refold");
    let error = continuing(&mut client, m, Some(2), over).expect_err("a retired objective");
    assert_eq!(refusal(&error).0, "22023");
    let other = task(&store, m, "other");
    hold(&store, m, other, &[lease("src/x.rs", Exclusive)]).expect("the path is free");
}

#[test]
fn an_objective_solved_frees_the_overruns_of_its_own_mission_only() {
    let (store, schema) = store("coord_handover_solved");
    let mut client = admin(&schema);
    let widen = |client: &mut Client, table: &str| {
        client
            .execute(
                "select setval(pg_get_serial_sequence($1, 'id'), 1000)",
                &[&table],
            )
            .expect("move the ids on")
    };
    let m1 = objective_mission(&store);
    widen(&mut client, "mission_tasks");
    let first = store
        .objective_assign(m1, 3, None, "Objective 3")
        .expect("assign");
    // The solved mission's id is the other mission's overrun's task id.
    widen(&mut client, "mission_missions");
    let m2 = objective_mission_of(&store, "beta");
    assert_eq!((first, m2), (1_001, 1_001));
    let second = store
        .objective_assign(m2, 3, None, "Objective 3")
        .expect("assign");
    let held = task(&store, m2, "unrelated");
    for (t, m, path) in [
        (first, m1, "src/one.rs"),
        (second, m2, "src/two.rs"),
        (held, m2, "src/x.rs"),
    ] {
        hold(&store, m, t, &[lease(path, Exclusive)]).expect("free");
    }
    overrun(&store, first);
    overrun(&store, second);
    store
        .integrator_record(
            &json!({"type": "objective.solved", "id": m2, "objective": 3,
                                   "task": second, "scenario": "003.sh", "base": "b1",
                                   "log": "passes at the base"}),
        )
        .expect("solved");
    for when in ["live", "after a refold"] {
        let leases = [first, second, held].map(|t| leases_of(&mut client, t));
        assert_eq!(
            leases,
            [1, 0, 1],
            "{when}: only m2's overrun gives up its lease"
        );
        client
            .batch_execute("select spawn_control_refold()")
            .expect("refold");
    }
    // m1's overrun still waits for its continuation; m2's path is free.
    let other = task(&store, m2, "other");
    assert_collides(
        hold(&store, m2, other, &[lease("src/one.rs", Shared)]),
        first,
    );
    hold(&store, m2, other, &[lease("src/two.rs", Exclusive)]).expect("src/two.rs is free");
}
