//! A task assigned with its contract, and a handoff recorded against its
//! latest contract, on a real PostgreSQL (`SPAWN_TEST_DATABASE_URL`): a
//! contract the store refuses (a lease collision, credential-shaped text)
//! leaves no task assigned, and a handoff sealed under a contract revised
//! since, even by a revision committed while the report waited for the
//! mission's lock, is not taken; nor is a prose report of a task whose
//! first contract came while the report waited for that lock. A contract
//! takes its leases in the repository its worker mounts, the only source it
//! may name, so a resident working across missions collides where it
//! works, and a contracted task is stolen only by a resident mounting that
//! repository. A reported task keeps the contract its report passed (or
//! none, for prose) until it is sent back. A command's idempotency key is
//! read by its id, what a start names the task it delivers by, and a
//! session's held contracted tasks, what a resume naming no task works on.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use postgres::Client;
use serde_json::json;
use spawn_core::command::{CommandAction, Submission};
use spawn_core::coord::LeaseMode::Exclusive;
use spawn_core::coord::{Canonical, HandoffPacket, TaskContract, Text};
use spawn_core::id::{AgentId, CommandId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::{CommandQueue, StoreError};
use spawn_postgres::{Assignment, PostgresStore};

mod common;
use common::coord::{PACKET, contract, lease, sealed, text};
use common::{admin, store};

const SOURCE: &str = "/tmp/spawn-coord-repo";

/// Another mission's repository.
const OTHER: &str = "/tmp/spawn-coord-other-repo";

fn mission(store: &PostgresStore) -> i64 {
    store
        .mission_add("assign", &json!(["/tmp/spawn-coord-repo"]), "human")
        .expect("a mission")
}

fn count(client: &mut Client, query: &str, mission: i64) -> i64 {
    client
        .query_one(query, &[&mission])
        .expect("a count")
        .get(0)
}

/// The mission's tasks, and its `task.assigned` records.
fn assigned(client: &mut Client, mission: i64) -> (i64, i64) {
    (
        count(
            client,
            "select count(*) from mission_tasks where mission_id = $1",
            mission,
        ),
        count(
            client,
            "select count(*) from spawn_events where session_id = 'session_control'
                and kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned'
                and kind -> 'detail' -> 'record' ->> 'mission_id' = $1::bigint::text",
            mission,
        ),
    )
}

#[test]
fn a_contract_refused_at_assignment_leaves_no_task_assigned() {
    let (store, schema) = store("coord_assign_atomic");
    let m = mission(&store);
    let mut client = admin(&schema);
    let holder = store
        .task_assign_contracted(
            &Assignment::new(m, "ephemeral", "a", "a", "default"),
            |task| Ok(contract(task, m, SOURCE, 1, &[lease("src/a/", Exclusive)])),
        )
        .expect("assigned with its contract");
    let held = store
        .task_contract_held(holder.task)
        .expect("read")
        .expect("its contract");
    assert_eq!(held.contract, holder.contract);
    assert_eq!(assigned(&mut client, m), (1, 1));

    let collision = store.task_assign_contracted(
        &Assignment::new(m, "ephemeral", "b", "b", "default"),
        |task| {
            Ok(contract(
                task,
                m,
                SOURCE,
                1,
                &[lease("src/a/x.rs", Exclusive)],
            ))
        },
    );
    match collision {
        Err(StoreError::Rejected(message)) => assert!(
            message.contains(&format!("those task {} holds", holder.task)),
            "{message}"
        ),
        other => panic!("a lease collision, not {other:?}"),
    }
    assert_eq!(
        assigned(&mut client, m),
        (1, 1),
        "the collision rolled the assignment back: no task, no record"
    );

    let secret = store.task_assign_contracted(
        &Assignment::new(m, "ephemeral", "c", "c", "default"),
        |task| {
            let mut leaky = contract(task, m, SOURCE, 1, &[]);
            leaky.goal = Text::new("run PGPASSWORD=hunter2hunter2 psql").expect("a goal");
            Ok(leaky)
        },
    );
    assert!(
        matches!(&secret, Err(StoreError::Rejected(why)) if why.contains("credential")),
        "{secret:?}"
    );
    let unbuilt = store.task_assign_contracted(
        &Assignment::new(m, "ephemeral", "d", "d", "default"),
        |_| Err("no contract".to_string()),
    );
    assert!(unbuilt.is_err());
    assert_eq!(assigned(&mut client, m), (1, 1), "neither left a task");
}

/// The golden packet, sealed for `task` under `under`.
fn packet(task: i64, under: &TaskContract) -> HandoffPacket {
    let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
    packet.task = task;
    packet.contract = under.digest().expect("a digest");
    packet
}

#[test]
fn a_handoff_sealed_under_a_revised_contract_is_refused_even_mid_revision() {
    let (store, schema) = store("coord_assign_stale");
    let m = mission(&store);
    let first = store
        .task_assign_contracted(
            &Assignment::new(m, "ephemeral", "w", "w", "default"),
            |task| Ok(contract(task, m, SOURCE, 1, &[lease("src/a/", Exclusive)])),
        )
        .expect("assigned");
    let t = first.task;
    store.task_delivered(t, 1).expect("delivered");

    // Revision 2 holds the mission's lock, uncommitted, while the report of
    // a packet sealed under revision 1 waits for it.
    let second = contract(t, m, SOURCE, 2, &[lease("src/b/", Exclusive)]);
    let mut revising = admin(&schema);
    let mut held = revising.transaction().expect("begin");
    held.query_one("select spawn_task_contract($1)", &[&text(&second)])
        .expect("revision 2, uncommitted");
    let stale = packet(t, &first.contract);
    let (sent, received) = mpsc::channel();
    let waiting = thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let result = store.task_reported_handoff(&stale);
            sent.send(()).expect("signal");
            result
        });
        thread::sleep(Duration::from_millis(500));
        assert!(
            received.try_recv().is_err(),
            "the report waits for the mission's lock"
        );
        held.commit().expect("commit revision 2");
        waiter.join().expect("the waiter")
    });
    match waiting {
        Err(error) => assert!(error.to_string().contains("not its latest"), "{error}"),
        Ok(taken) => panic!("a stale handoff was answered {taken}"),
    }
    let task_state: String = admin(&schema)
        .query_one("select state from mission_tasks where id = $1", &[&t])
        .expect("the task")
        .get(0);
    assert_eq!(task_state, "delivered", "nothing was recorded");
    assert!(
        store
            .task_reported_handoff(&packet(t, &second))
            .expect("sealed under the latest"),
        "the same report under revision 2 is taken"
    );
}

#[test]
fn a_commands_idempotency_key_is_read_by_its_id() {
    let (store, _schema) = store("coord_command_key");
    let submission = Submission {
        agent_id: AgentId::new("agent_worker_7").expect("an agent"),
        session_id: SessionId::new("session_worker_7").expect("a session"),
        idempotency_key: IdempotencyKey::new("deliver-7-0").expect("a key"),
        action: CommandAction::Start {
            engine: "claude".to_string(),
            prompt: "a stub".to_string(),
            parent_session_id: None,
            from: None,
            model: None,
            charter: None,
            model_label: None,
        },
    };
    let command = store
        .submit(
            &Principal::new("spawn-dispatch").expect("a principal"),
            &submission,
        )
        .expect("submitted");
    assert_eq!(
        store.command_idempotency_key(command).expect("read"),
        Some("deliver-7-0".to_string())
    );
    assert_eq!(
        store
            .command_idempotency_key(CommandId(command.0 + 1_000))
            .expect("read"),
        None,
        "no command has that id"
    );
}

/// The state of task `task`.
fn state_of(client: &mut Client, task: i64) -> String {
    client
        .query_one("select state from mission_tasks where id = $1", &[&task])
        .expect("the task")
        .get(0)
}

#[test]
fn a_prose_report_is_refused_once_a_first_contract_comes_even_while_it_waited() {
    let (store, schema) = store("coord_assign_prose");
    let m = mission(&store);
    let t = store
        .task_assign(m, "ephemeral", "w", "brief only", "default")
        .expect("a brief-only task");
    store.task_delivered(t, 1).expect("delivered");

    // The dispatcher read the task brief-only; its first contract holds the
    // mission's lock, uncommitted, while the prose report waits for it.
    let first = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    let mut contracting = admin(&schema);
    let mut held = contracting.transaction().expect("begin");
    held.query_one("select spawn_task_contract($1)", &[&text(&first)])
        .expect("a first contract, uncommitted");
    let (sent, received) = mpsc::channel();
    let waited = thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let result = store.task_reported_with(t, "done", Some("c1"));
            sent.send(()).expect("signal");
            result
        });
        thread::sleep(Duration::from_millis(500));
        assert!(
            received.try_recv().is_err(),
            "the report waits for the mission's lock"
        );
        held.commit().expect("commit the contract");
        waiter.join().expect("the waiter")
    });
    match waited {
        Err(error) => assert!(error.to_string().contains("never prose"), "{error}"),
        Ok(taken) => panic!("prose for a contracted task was answered {taken}"),
    }
    let mut client = admin(&schema);
    assert_eq!(
        state_of(&mut client, t),
        "delivered",
        "nothing was recorded"
    );
    assert!(
        store
            .task_reported_handoff(&sealed(t, &first))
            .expect("sealed under it"),
        "a handoff sealed under the contract is the report"
    );
    // A task with no contract is reported by prose as it always was.
    let plain = store
        .task_assign(m, "ephemeral", "w", "plain", "default")
        .expect("a task");
    store.task_delivered(plain, 1).expect("delivered");
    assert!(store.task_reported(plain, "done").expect("prose"));
    assert_eq!(state_of(&mut client, plain), "reported");
}

#[test]
fn a_contract_takes_its_leases_in_the_repository_its_worker_mounts() {
    let (store, _schema) = store("coord_assign_repo");
    let one = mission(&store);
    let two = store
        .mission_add("two", &json!([OTHER]), "human")
        .expect("a mission on another repository");
    store.resident_propose("core", "Owns it").expect("propose");
    store.resident_approve("core").expect("approve");
    // The resident's first task is of mission one: it works in mission
    // one's repository, for its later tasks of mission two too.
    let first = store
        .task_assign(one, "resident", "core", "first", "default")
        .expect("a task");
    store
        .task_contract(&contract(
            first,
            one,
            SOURCE,
            1,
            &[lease("src/x.rs", Exclusive)],
        ))
        .expect("holds src/x.rs");
    let across = store
        .task_assign(two, "resident", "core", "across", "default")
        .expect("a task of another mission");
    let error = store
        .task_contract(&contract(
            across,
            two,
            OTHER,
            1,
            &[lease("src/x.rs", Exclusive)],
        ))
        .expect_err("its mission's source is not where its worker works");
    assert!(
        error.to_string().contains(&format!("mounts {SOURCE}")),
        "{error}"
    );
    match store.task_contract(&contract(
        across,
        two,
        SOURCE,
        1,
        &[lease("src/x.rs", Exclusive)],
    )) {
        Err(StoreError::Rejected(message)) => assert!(
            message.contains(&format!("those task {first} holds on {SOURCE}")),
            "{message}"
        ),
        other => panic!("expected a collision with task {first}, got {other:?}"),
    }
    // A fresh worker of mission two works in its repository, where
    // src/x.rs is free.
    let fresh = store
        .task_assign(two, "ephemeral", "w", "fresh", "default")
        .expect("a task");
    store
        .task_contract(&contract(
            fresh,
            two,
            OTHER,
            1,
            &[lease("src/x.rs", Exclusive)],
        ))
        .expect("another repository");
    // Assigned with a contract naming another repository: no task stays.
    let refused = store.task_assign_contracted(
        &Assignment::new(two, "ephemeral", "w", "refused", "default"),
        |task| Ok(contract(task, two, SOURCE, 1, &[])),
    );
    assert!(refused.is_err(), "{refused:?}");
}

#[test]
fn a_sessions_held_contracted_tasks_are_read_by_its_id() {
    let (store, schema) = store("coord_assign_held");
    let m = mission(&store);
    let [held, queued, plain] = ["held", "queued", "plain"].map(|brief| {
        store
            .task_assign(m, "ephemeral", "w", brief, "default")
            .expect("a task")
    });
    for task in [held, queued] {
        store
            .task_contract(&contract(task, m, SOURCE, 1, &[]))
            .expect("contracted");
    }
    for task in [held, plain] {
        store.task_delivered(task, 1).expect("delivered");
    }
    let mut client = admin(&schema);
    let mut session = |task: i64| -> String {
        client
            .query_one(
                "select session_id from mission_tasks where id = $1",
                &[&task],
            )
            .expect("the task")
            .get(0)
    };
    let (of_held, of_queued, of_plain) = (session(held), session(queued), session(plain));
    assert_eq!(store.contracted_tasks_held(&of_held).expect("read"), [held]);
    assert!(
        store
            .contracted_tasks_held(&of_queued)
            .expect("read")
            .is_empty(),
        "assigned, not yet held"
    );
    assert!(
        store
            .contracted_tasks_held(&of_plain)
            .expect("read")
            .is_empty(),
        "held, with no contract"
    );
}

fn session_of(client: &mut Client, task: i64) -> String {
    client
        .query_one(
            "select session_id from mission_tasks where id = $1",
            &[&task],
        )
        .expect("the task")
        .get(0)
}

#[test]
fn a_contracted_task_is_stolen_only_by_a_resident_mounting_its_repository() {
    let (store, schema) = store("coord_assign_steal");
    let one = mission(&store);
    let two = store
        .mission_add("two", &json!([OTHER]), "human")
        .expect("a mission on another repository");
    for name in ["ben", "ann", "cid"] {
        store
            .resident_propose_in(name, "Works the pool.", Some("core"))
            .expect("propose");
        store.resident_approve(name).expect("approve");
    }
    // ann's first task was of mission two, so she mounts its repository;
    // cid's was of mission one. Both are idle.
    for (who, m) in [("ann", two), ("cid", one)] {
        let earlier = store
            .task_assign(m, "resident", who, &format!("earlier of {who}"), "default")
            .expect("a task");
        store
            .task_cancel(earlier)
            .expect("cancelled, never delivered");
    }
    // ben is busy; his next task waits, contracted on mission one's
    // repository, where he works.
    let busy = store
        .task_assign(one, "resident", "ben", "busy", "default")
        .expect("a task");
    store.task_delivered(busy, 1).expect("delivered");
    let queued = store
        .task_assign(one, "resident", "ben", "queued", "default")
        .expect("a task");
    store
        .task_contract(&contract(
            queued,
            one,
            SOURCE,
            1,
            &[lease("src/q.rs", Exclusive)],
        ))
        .expect("contracted where ben works");

    let message = store
        .task_steal(queued, "ann", "human", Some("ann is idle"))
        .expect_err("ann mounts another repository")
        .to_string();
    assert!(
        message.contains(&format!("it mounts {OTHER}")) && message.contains(SOURCE),
        "{message}"
    );
    let mut client = admin(&schema);
    assert_eq!(
        session_of(&mut client, queued),
        "session_resident_ben",
        "the move is undone"
    );
    let stolen: i64 = client
        .query_one(
            "select count(*) from spawn_events where session_id = 'session_control'
                and kind -> 'detail' -> 'record' ->> 'type' = 'task.stolen'",
            &[],
        )
        .expect("a count")
        .get(0);
    assert_eq!(stolen, 0, "nothing recorded");

    // cid mounts mission one's repository: the move goes.
    let moved = store
        .task_steal(queued, "cid", "human", Some("cid is idle"))
        .expect("the same repository");
    assert_eq!(moved["to_session"], "session_resident_cid");
    assert_eq!(session_of(&mut client, queued), "session_resident_cid");
}

fn report_contract(client: &mut Client, task: i64) -> Option<String> {
    client
        .query_one(
            "select report_contract from mission_tasks where id = $1",
            &[&task],
        )
        .expect("the task")
        .get(0)
}

#[test]
fn a_reported_task_keeps_the_contract_its_report_passed_until_it_is_sent_back() {
    let (store, schema) = store("coord_assign_reported");
    let m = mission(&store);
    let mut client = admin(&schema);

    // Reported by prose, with no contract: none comes while it waits.
    let prose = store
        .task_assign(m, "ephemeral", "w", "brief only", "default")
        .expect("a task");
    store.task_delivered(prose, 1).expect("delivered");
    assert!(store.task_reported(prose, "done").expect("prose"));
    assert_eq!(report_contract(&mut client, prose), None);
    let first = contract(prose, m, SOURCE, 1, &[lease("src/p.rs", Exclusive)]);
    let refused = store
        .task_contract(&first)
        .expect_err("a first contract on a reported task");
    assert!(
        refused.to_string().contains("send it back first"),
        "{refused}"
    );
    assert_eq!(state_of(&mut client, prose), "reported");
    assert!(store.task_contract_held(prose).expect("read").is_none());
    store
        .task_review(prose, false, "redo it under a contract", None)
        .expect("sent back");
    store
        .task_contract(&first)
        .expect("sent back: it takes one");

    // Reported by a handoff sealed under revision 1: revision 2 waits.
    let sealed_task = store
        .task_assign(m, "ephemeral", "w", "contracted", "default")
        .expect("a task");
    let one = contract(sealed_task, m, SOURCE, 1, &[lease("src/s.rs", Exclusive)]);
    store.task_contract(&one).expect("revision 1");
    store.task_delivered(sealed_task, 1).expect("delivered");
    assert!(
        store
            .task_reported_handoff(&sealed(sealed_task, &one))
            .expect("sealed")
    );
    assert_eq!(
        report_contract(&mut client, sealed_task),
        Some(one.digest().expect("a digest").to_string()),
        "the report names the contract it was sealed under"
    );
    let mut two = contract(sealed_task, m, SOURCE, 2, &[lease("src/s.rs", Exclusive)]);
    two.goal = Text::new("A revised goal").expect("a goal");
    let refused = store
        .task_contract(&two)
        .expect_err("a revision of a reported task");
    assert!(
        refused.to_string().contains("send it back first"),
        "{refused}"
    );
    store
        .task_review(sealed_task, false, "revise it", None)
        .expect("sent back");
    store.task_contract(&two).expect("sent back: it is revised");
    // A refold gives the same report contract.
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(
        report_contract(&mut client, sealed_task),
        Some(one.digest().expect("a digest").to_string())
    );
}

fn configure_objective_mission(store: &PostgresStore) -> i64 {
    let m = mission(store);
    store
        .resident_propose_in("rsi", "Objective resident", Some("workers"))
        .expect("propose");
    store.resident_approve("rsi").expect("approve");
    store
        .mission_configure(
            m,
            Some("/tmp/gate.sh"),
            "gate",
            None,
            Some(&json!({"backlog": "/tmp/backlog", "resident": "rsi", "workers": 4})),
            &[],
        )
        .expect("configure");
    m
}

fn assign_objective_contract(
    store: &PostgresStore,
    m: i64,
    objective: i32,
    scenario: &str,
    build: impl FnOnce(i64) -> Result<TaskContract, String>,
) -> Result<spawn_postgres::Contracted, StoreError> {
    store.objective_assign_contracted(
        m,
        objective,
        Some(scenario),
        &format!("Objective {objective}"),
        None,
        "default",
        2,
        None,
        None,
        build,
    )
}

#[test]
fn an_objective_assigned_with_a_refused_contract_leaves_no_task_assigned() {
    let (store, schema) = store("coord_objective_assign_atomic");
    let m = configure_objective_mission(&store);
    let mut client = admin(&schema);

    let holder = assign_objective_contract(&store, m, 1, "/scenarios/001.sh", |task| {
        Ok(contract(task, m, SOURCE, 1, &[lease("src/a/", Exclusive)]))
    })
    .expect("assigned with its contract");
    let held = store
        .task_contract_held(holder.task)
        .expect("read")
        .expect("its contract");
    assert_eq!((held.revision, &held.contract), (1, &holder.contract));
    assert_eq!(assigned(&mut client, m), (1, 1));
    let row = client
        .query_one(
            "select objective, scenario from mission_tasks where id = $1",
            &[&holder.task],
        )
        .expect("task row");
    assert_eq!(row.get::<_, Option<i32>>(0), Some(1));
    assert_eq!(
        row.get::<_, Option<String>>(1).as_deref(),
        Some("/scenarios/001.sh")
    );

    let collision = assign_objective_contract(&store, m, 2, "/scenarios/002.sh", |task| {
        Ok(contract(
            task,
            m,
            SOURCE,
            1,
            &[lease("src/a/x.rs", Exclusive)],
        ))
    });
    match collision {
        Err(StoreError::Rejected(message)) => assert!(
            message.contains("23P01")
                && message.contains(&format!("those task {} holds", holder.task)),
            "{message}"
        ),
        other => panic!("a lease collision, not {other:?}"),
    }
    assert_eq!(
        assigned(&mut client, m),
        (1, 1),
        "the collision rolled the objective assignment back: no task, no record"
    );

    let secret = assign_objective_contract(&store, m, 2, "/scenarios/002.sh", |task| {
        let mut leaky = contract(task, m, SOURCE, 1, &[]);
        leaky.goal = Text::new("run PGPASSWORD=hunter2hunter2 psql").expect("a goal");
        Ok(leaky)
    });
    assert!(
        matches!(&secret, Err(StoreError::Rejected(why)) if why.contains("credential")),
        "{secret:?}"
    );
    let unbuilt = assign_objective_contract(&store, m, 2, "/scenarios/002.sh", |_| {
        Err("no contract".into())
    });
    assert!(
        matches!(&unbuilt, Err(StoreError::Rejected(why)) if why.contains("no contract")),
        "{unbuilt:?}"
    );
    assert_eq!(
        assigned(&mut client, m),
        (1, 1),
        "none of the refused contracts left a task"
    );

    // Rolled-back attempts did not leave objective 2 open or in flight: a disjoint lease commits.
    let second = assign_objective_contract(&store, m, 2, "/scenarios/002.sh", |task| {
        Ok(contract(task, m, SOURCE, 1, &[lease("src/b/", Exclusive)]))
    })
    .expect("disjoint objective succeeds");
    let held_second = store
        .task_contract_held(second.task)
        .expect("read")
        .expect("second contract");
    assert_eq!(held_second.contract, second.contract);
    assert_eq!(assigned(&mut client, m), (2, 2));
}
