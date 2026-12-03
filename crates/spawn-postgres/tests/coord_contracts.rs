//! Task contracts and their leases on a real PostgreSQL
//! (`SPAWN_TEST_DATABASE_URL`): `spawn_task_contract` refuses a lease that
//! collides with one another open task holds on the same source (23P01,
//! naming the holders), component by component and never shared with
//! shared; two connections racing for one exclusive lease leave exactly one
//! holder; a contract is its task's next revision, once; and leases go when
//! their task closes, but pass from a task over budget to its continuation.

use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::Duration;

use postgres::Client;
use serde_json::json;
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{FileLockLease, TaskContract};
use spawn_core::port::StoreError;
use spawn_postgres::{DeliveryFence, PostgresStore, RemoteJobKind, RemoteJobSpec};

mod common;
use common::coord::{contract, contract_on, lease, refusal, text};
use common::{admin, store};

/// The source every contract here is on, unless a case names another:
/// the repository its mission's tasks are worked in.
const SOURCE: &str = "/tmp/spawn-coord-repo";

/// Another mission's repository.
const OTHER: &str = "/tmp/spawn-coord-other-repo";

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

/// `task`'s first contract on [`SOURCE`], holding `leases`.
fn hold(
    store: &PostgresStore,
    mission: i64,
    task: i64,
    leases: &[FileLockLease],
) -> Result<i64, StoreError> {
    store.task_contract(&contract(task, mission, SOURCE, 1, leases))
}

fn assert_collides(result: Result<i64, StoreError>, holders: &str) {
    match result {
        Err(StoreError::Rejected(message)) => assert!(
            message.contains(&format!("those task {holders} holds on {SOURCE}")),
            "{message} ~ {holders}"
        ),
        other => panic!("expected a collision with task {holders}, got {other:?}"),
    }
}

/// The SQLSTATE `spawn_task_contract` refuses `contract` with.
fn refused(client: &mut Client, contract: &TaskContract) -> String {
    refusal(&contract_on(client, contract).expect_err("refused")).0
}

/// A `coord_leases` row: kind, path, mode.
fn row(kind: &str, path: &str, mode: &str) -> (String, String, String) {
    (kind.to_string(), path.to_string(), mode.to_string())
}

fn leases_of(schema: &str, task: i64) -> Vec<(String, String, String)> {
    admin(schema)
        .query(
            "select kind, path, mode from coord_leases where task = $1 order by kind, path",
            &[&task],
        )
        .expect("the leases")
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect()
}

#[test]
fn leases_collide_by_component_and_mode_and_never_shared_with_shared() {
    let (store, schema) = store("coord_lease_rules");
    let m = mission(&store, "leases");
    let [t1, t2, t3, t4, t5, t6] = ["a", "b", "c", "d", "e", "f"].map(|b| task(&store, m, b));
    hold(&store, m, t1, &[lease("src/a/", Exclusive)]).expect("t1 holds src/a/");
    hold(&store, m, t2, &[lease("src/ab/x.rs", Exclusive)]).expect("src/ab is not below src/a");
    assert_collides(
        hold(&store, m, t3, &[lease("src/a/x.rs", Shared)]),
        &t1.to_string(),
    );
    hold(&store, m, t3, &[lease("docs/registry.json", Shared)]).expect("a refusal spends nothing");
    hold(&store, m, t4, &[lease("docs/registry.json", Shared)]).expect("shared with shared");
    assert_collides(
        hold(&store, m, t5, &[lease("docs/registry.json", Exclusive)]),
        &format!("{t3}, {t4}"),
    );
    assert_collides(
        hold(&store, m, t5, &[lease("src/", Shared)]),
        &format!("{t1}, {t2}"),
    );
    hold(
        &store,
        m,
        t5,
        &[lease("src/b/", Exclusive), lease("docs/", Shared)],
    )
    .expect("apart, and shared over shared");
    assert_collides(
        hold(&store, m, t6, &[lease("src/b", Exclusive)]),
        &t5.to_string(),
    );
    // A task worked in another repository collides with nothing here; a
    // contract naming a source its worker does not mount is refused, so
    // its leases are never taken where no one checks them.
    let elsewhere = store
        .mission_add("elsewhere", &json!([OTHER]), "human")
        .expect("a mission");
    let there = task(&store, elsewhere, "there");
    store
        .task_contract(&contract(
            there,
            elsewhere,
            OTHER,
            1,
            &[lease("src/a/", Exclusive)],
        ))
        .expect("another repository collides with nothing here");
    let error = store
        .task_contract(&contract(t6, m, OTHER, 1, &[lease("src/a/", Exclusive)]))
        .expect_err("not the repository t6's worker mounts");
    assert!(
        error.to_string().contains(&format!("mounts {SOURCE}")),
        "{error}"
    );
    assert_eq!(
        leases_of(&schema, t5),
        [
            row("dir", "docs", "shared"),
            row("dir", "src/b", "exclusive")
        ]
    );
}

#[test]
fn two_connections_racing_for_one_exclusive_lease_leave_one_holder() {
    let (store, schema) = store("coord_lease_race");
    // Two missions on one source: the source's lock serializes them, not
    // either mission's.
    let (m1, m2) = (mission(&store, "race one"), mission(&store, "race two"));
    for round in 0..8 {
        let racers = [
            (task(&store, m1, &format!("a{round}")), m1),
            (task(&store, m2, &format!("b{round}")), m2),
        ];
        let path = format!("src/race{round}.rs");
        let barrier = Arc::new(Barrier::new(racers.len()));
        let handles: Vec<_> = racers
            .into_iter()
            .map(|(task, mission)| {
                let (barrier, schema) = (Arc::clone(&barrier), schema.to_string());
                let claim = contract(task, mission, SOURCE, 1, &[lease(&path, Exclusive)]);
                thread::spawn(move || {
                    let mut client = admin(&schema);
                    barrier.wait();
                    let result = contract_on(&mut client, &claim);
                    (task, result.map_err(|error| refusal(&error)))
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("a racer"))
            .collect();
        let winners: Vec<i64> = results
            .iter()
            .filter(|(_, result)| result.is_ok())
            .map(|(task, _)| *task)
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: {results:?}");
        let (code, message) = results
            .iter()
            .find_map(|(_, result)| result.as_ref().err())
            .expect("a loser");
        assert_eq!(code, "23P01", "round {round}: {message}");
        assert!(
            message.contains(&format!("those task {} holds", winners[0])),
            "round {round}: {message}"
        );
        assert_eq!(leases_of(&schema, winners[0]).len(), 1);
    }
}

#[test]
fn a_contract_waits_for_the_source_lock_and_sees_the_holder_it_waited_for() {
    let (store, schema) = store("coord_lease_wait");
    let (m1, m2) = (mission(&store, "wait one"), mission(&store, "wait two"));
    let (a, b) = (task(&store, m1, "a"), task(&store, m2, "b"));
    let mut first = admin(&schema);
    let mut held = first.transaction().expect("begin");
    held.query_one(
        "select spawn_task_contract($1)",
        &[&text(&contract(
            a,
            m1,
            SOURCE,
            1,
            &[lease("src/", Exclusive)],
        ))],
    )
    .expect("a holds src/, uncommitted");
    let (sent, received) = mpsc::channel();
    let waiting = contract(b, m2, SOURCE, 1, &[lease("src/x.rs", Shared)]);
    let schema_name = schema.to_string();
    let waiter = thread::spawn(move || {
        let mut client = admin(&schema_name);
        let result = contract_on(&mut client, &waiting).map_err(|error| refusal(&error));
        sent.send(()).expect("signal");
        result
    });
    thread::sleep(Duration::from_millis(500));
    assert!(
        received.try_recv().is_err(),
        "b waits for the source's lock while a's contract is uncommitted"
    );
    held.commit().expect("commit a");
    let (code, message) = waiter.join().expect("the waiter").expect_err("b collides");
    assert_eq!(code, "23P01");
    assert!(
        message.contains(&format!("those task {a} holds")),
        "{message}"
    );
}

#[test]
fn a_contract_is_its_tasks_next_revision_once_and_replaces_its_leases() {
    let (store, schema) = store("coord_revisions");
    let m = mission(&store, "revisions");
    let t = task(&store, m, "t");
    let first = contract(t, m, SOURCE, 1, &[lease("src/a.rs", Exclusive)]);
    let event = store.task_contract(&first).expect("revision 1");
    assert_eq!(
        store.task_contract(&first).expect("revision 1 again"),
        event,
        "the same bytes are the record already made"
    );
    let mut client = admin(&schema);
    let other = contract(t, m, SOURCE, 1, &[lease("src/b.rs", Exclusive)]);
    assert_eq!(
        refused(&mut client, &other),
        "23505",
        "other bytes, same revision"
    );
    assert_eq!(
        refused(&mut client, &contract(t, m, SOURCE, 3, &[])),
        "22023"
    );
    assert_eq!(
        refused(&mut client, &contract(t, m + 1, SOURCE, 2, &[])),
        "22023"
    );
    store
        .task_contract(&contract(
            t,
            m,
            SOURCE,
            2,
            &[lease("src/b.rs", Shared), lease("src/b.rs", Exclusive)],
        ))
        .expect("revision 2");
    assert_eq!(
        leases_of(&schema, t),
        [row("file", "src/b.rs", "exclusive")],
        "the latest revision's leases, a path leased both ways held exclusive"
    );
    let records: i64 = client
        .query_one(
            "select count(*) from spawn_events
              where session_id = 'session_control'
                and kind -> 'detail' -> 'record' ->> 'type' = 'task.contracted'",
            &[],
        )
        .expect("count")
        .get(0);
    assert_eq!(records, 2);
    store.task_cancel(t).expect("cancel");
    assert!(leases_of(&schema, t).is_empty(), "a cancel gives them up");
    assert_eq!(
        refused(&mut client, &contract(t, m, SOURCE, 3, &[])),
        "22023"
    );
}

#[test]
fn leases_pass_from_a_task_over_budget_to_its_continuation_and_go_when_it_ends() {
    let (store, schema) = store("coord_lease_lineage");
    store
        .resident_propose_in("alpha", "Primary resident", Some("workers"))
        .expect("propose");
    store.resident_approve("alpha").expect("approve");
    let m = mission(&store, "objectives");
    store
        .mission_configure(
            m,
            Some("/tmp/gate.sh"),
            "gate",
            Some(&json!({"tool_calls": 5})),
            Some(&json!({"backlog": "/tmp/backlog", "resident": "alpha", "workers": 2})),
        )
        .expect("configure");
    let over = store
        .objective_assign(m, 2, Some("002.sh"), "Objective 2")
        .expect("assign");
    hold(&store, m, over, &[lease("src/x.rs", Exclusive)]).expect("holds src/x.rs");
    store.task_delivered(over, 204).expect("deliver");
    store
        .integrator_record(&json!({"type": "task.over_budget", "id": over,
                                   "reason": "tool cap reached", "tool_calls": 6,
                                   "budget": {"tool_calls": 5}}))
        .expect("over budget");
    assert_eq!(
        leases_of(&schema, over).len(),
        1,
        "kept for the continuation"
    );
    let stranger = task(&store, m, "stranger");
    assert_collides(
        hold(&store, m, stranger, &[lease("src/", Shared)]),
        &over.to_string(),
    );
    let next = store
        .objective_assign_continuing(m, 2, Some("002.sh"), "Objective 2 cont", Some(over))
        .expect("continue");
    hold(&store, m, next, &[lease("src/x.rs", Exclusive)]).expect("the continuation takes them");
    assert!(leases_of(&schema, over).is_empty());
    assert_eq!(leases_of(&schema, next).len(), 1);
    store.task_delivered(next, 205).expect("deliver");
    store
        .integrator_record(&json!({"type": "task.aborted", "id": next, "reason": "gate timeout"}))
        .expect("abort");
    assert!(
        leases_of(&schema, next).is_empty(),
        "an abort gives them up"
    );
    hold(&store, m, stranger, &[lease("src/", Shared)]).expect("free again");
}

/// Task `task`'s attended agent job on a node (AR-5C `spawn task remote`).
fn agent_job(task: i64, mission: i64) -> RemoteJobSpec {
    let id = format!("agent-task-{task:06}");
    RemoteJobSpec {
        job_id: id.clone(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(mission),
        task_id: Some(task),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": id,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": "interactive"}}),
        requires: std::collections::BTreeMap::new(),
        cost: std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: Some("mac24".to_string()),
    }
}

/// A task delivered to a remote node (AR-5C) takes no new contract
/// (22023): its agent seals no handoff, so its return could never be
/// reported. A task assigned, or delivered to its session here, takes one
/// as before.
#[test]
fn a_task_delivered_to_a_remote_node_takes_no_new_contract() {
    let (store, schema) = store("coord_remote_contract");
    let m = mission(&store, "remote");
    let [remote, assigned, local] = ["r", "a", "l"].map(|b| task(&store, m, b));
    let worker = store
        .task_remote_facts(remote)
        .expect("the facts")
        .expect("the task");
    let fence = DeliveryFence {
        revisions: 0,
        agent_id: worker["agent_id"].as_str().expect("an agent"),
        session_id: worker["session_id"].as_str().expect("a session"),
    };
    assert!(
        store
            .task_delivered_remote(remote, &fence, &agent_job(remote, m))
            .expect("delivered to a node")
    );
    let mut client = admin(&schema);
    let to_node = contract(remote, m, SOURCE, 1, &[lease("src/r/", Exclusive)]);
    let (code, message) = refusal(&contract_on(&mut client, &to_node).expect_err("refused"));
    assert_eq!(code, "22023", "{message}");
    assert!(message.contains("delivered to a remote node"), "{message}");
    assert!(leases_of(&schema, remote).is_empty(), "no lease taken");
    hold(&store, m, assigned, &[lease("src/a/", Exclusive)]).expect("an assigned task takes one");
    store.task_delivered(local, 301).expect("delivered here");
    hold(&store, m, local, &[lease("src/l/", Exclusive)]).expect("a task delivered here takes one");
}

/// A task sent back from a node's work (AR-5C) takes a contract (Phase
/// 2A): its revision goes to a node with its context pack, and its handoff
/// is sealed from the returned commit, so the contract no longer strands
/// it. Its leases are taken as any task's.
#[test]
fn a_task_sent_back_from_a_remote_node_takes_a_contract() {
    let (store, schema) = store("coord_remote_revise_contract");
    let m = mission(&store, "remote revise");
    let remote = task(&store, m, "r");
    let worker = store
        .task_remote_facts(remote)
        .expect("the facts")
        .expect("the task");
    let fence = DeliveryFence {
        revisions: 0,
        agent_id: worker["agent_id"].as_str().expect("an agent"),
        session_id: worker["session_id"].as_str().expect("a session"),
    };
    let job = agent_job(remote, m);
    assert!(
        store
            .task_delivered_remote(remote, &fence, &job)
            .expect("delivered to a node")
    );
    assert!(
        store
            .task_reported_remote(remote, &job.job_id, "done", &"c".repeat(40))
            .expect("reported")
    );
    store
        .task_review(remote, false, "tests fail", None)
        .expect("sent back");
    let mut client = admin(&schema);
    let revised = contract(remote, m, SOURCE, 1, &[lease("src/r/", Exclusive)]);
    contract_on(&mut client, &revised).expect("a remote revision takes a contract");
    assert_eq!(
        leases_of(&schema, remote),
        vec![row("dir", "src/r", "exclusive")],
        "its lease is taken"
    );
    assert!(
        store
            .task_contract_held(remote)
            .expect("its contract")
            .is_some()
    );
}
