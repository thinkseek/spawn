//! Restart and reassign (objective 42): `spawn_task_restart` records a
//! delivered task's `task.restarted` (numbered per task, naming who, why
//! and the running execution); `spawn_task_reassign` cancels a delivered
//! task and assigns it again to a fresh ephemeral worker in one
//! transaction, each record naming the other; both refuse any task that is
//! not delivered, naming its state, and record nothing. The page's
//! `spawn_human` login does either through `spawn_human_task` alone, with
//! `by` `human`; the recovery's records take the causes `restarted` and
//! `reassigned`; the session's links say what replaced what.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use std::collections::BTreeMap;

use postgres::Client;
use postgres::error::SqlState;
use serde_json::{Value, json};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, IdempotencyKey, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::{
    DeliveryFence, HumanTask, MoveRefusal, PostgresStore, RemoteJobKind, RemoteJobSpec,
    role_url_with_passfile,
};

mod common;
use common::{admin, schema_url, store};

/// Every control record of `kind`, oldest first, with the transaction
/// that wrote it.
fn records(client: &mut Client, kind: &str) -> Vec<(Value, String)> {
    client
        .query(
            "select kind -> 'detail' -> 'record', xmin::text from spawn_events
              where session_id = 'session_control'
                and kind -> 'detail' -> 'record' ->> 'type' = $1 order by id",
            &[&kind],
        )
        .expect("the records")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

fn task_row(client: &mut Client, task: i64) -> Value {
    client
        .query_one(
            "select to_jsonb(t) from mission_tasks t where id = $1",
            &[&task],
        )
        .expect("the task")
        .get(0)
}

fn refusal<T: std::fmt::Debug>(result: Result<T, spawn_core::port::StoreError>) -> String {
    result.expect_err("refused").to_string()
}

/// A mission with one ephemeral task (`label`), delivered.
fn delivered(store: &PostgresStore, label: &str) -> (i64, i64) {
    let mission = store.mission_add("Work", &json!([]), "human").expect("add");
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            label,
            "Do the work and report.",
            "cheap",
        )
        .expect("assign");
    store.task_delivered(task, 1).expect("delivered");
    (mission, task)
}

#[test]
fn a_restart_is_recorded_per_task_and_only_for_a_delivered_task() {
    let (store, schema) = store("restart_records");
    let mut client = admin(&schema);
    let mission = store.mission_add("Work", &json!([]), "human").expect("add");
    let task = store
        .task_assign(mission, "ephemeral", "restarted", "Do it.", "default")
        .expect("assign");
    let error = refusal(store.task_restart(task, Some("too early")));
    assert!(error.contains("is assigned, not delivered"), "{error}");
    store.task_delivered(task, 1).expect("delivered");

    let answer = store
        .task_restart(task, Some("  stalled on a hung tool  "))
        .expect("restarted");
    let session = format!("session_worker_restarted_{task}");
    let agent = format!("agent_worker_restarted_{task}");
    assert_eq!(
        answer,
        json!({"task": task, "session_id": session, "agent_id": agent})
    );
    store.task_restart(task, None).expect("restarted again");
    let restarts = records(&mut client, "task.restarted");
    assert_eq!(restarts.len(), 2);
    let (first, _) = &restarts[0];
    assert_eq!(first["task"], task);
    assert_eq!(first["session_id"], session.as_str());
    assert_eq!(first["by"], "human", "the owner's CLI is a person's");
    assert_eq!(first["reason"], "stalled on a hung tool");
    assert_eq!(first["n"], 1);
    assert_eq!(
        first["execution_id"],
        Value::Null,
        "no execution runs: the worker is resumed at once"
    );
    assert_eq!(restarts[1].0["n"], 2, "numbered per task");
    assert_eq!(restarts[1].0["reason"], Value::Null);
    assert_eq!(
        task_row(&mut client, task)["state"],
        "delivered",
        "the task stays delivered"
    );

    // The dispatcher reads the latest restart with the task.
    let rows = store.delivery_rows().expect("rows");
    let row = rows
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == task))
        .expect("the task's row");
    assert_eq!(row["restart"]["n"], 2);

    store
        .task_reported(task, "## Outcome\ndone")
        .expect("reported");
    let error = refusal(store.task_restart(task, Some("again")));
    assert!(error.contains("is reported, not delivered"), "{error}");
    let error = refusal(store.task_restart(task + 1000, Some("again")));
    assert!(error.contains("does not exist"), "{error}");
    assert_eq!(
        records(&mut client, "task.restarted").len(),
        2,
        "a refusal records nothing"
    );
}

#[test]
fn a_reassign_cancels_and_assigns_again_in_one_transaction_each_naming_the_other() {
    let (store, schema) = store("reassign_records");
    let mut client = admin(&schema);
    let (mission, old) = delivered(&store, "moved");
    let answer = store
        .task_reassign(old, Some("stuck on the tests"))
        .expect("reassigned");
    let new = answer["task"].as_i64().expect("the new task");
    assert!(new > old);
    let session = format!("session_worker_moved_{new}");
    assert_eq!(
        answer,
        json!({"task": new, "session_id": session,
               "agent_id": format!("agent_worker_moved_{new}")})
    );
    let (cancelled, cancel_xact) = records(&mut client, "task.cancelled")
        .pop()
        .expect("the cancel");
    let (assigned, assign_xact) = records(&mut client, "task.assigned")
        .pop()
        .expect("the new task");
    assert_eq!(cancel_xact, assign_xact, "one transaction");
    assert_eq!(cancelled["id"], old);
    assert_eq!(cancelled["by"], "human");
    assert_eq!(cancelled["reason"], "stuck on the tests");
    assert_eq!(cancelled["reassigned_as"], new);
    assert_eq!(assigned["id"], new);
    assert_eq!(assigned["reassign_of"], old);
    assert_eq!(assigned["kind"], "ephemeral");
    assert_eq!(assigned["mission_id"], mission);
    assert_eq!(assigned["brief"], "Do the work and report.");
    assert_eq!(assigned["model"], "cheap");
    assert_eq!(assigned["created_by"], "human");
    assert_eq!(task_row(&mut client, old)["state"], "cancelled");
    let row = task_row(&mut client, new);
    assert_eq!(row["state"], "assigned");
    assert_eq!(row["reassign_of"], old);
    assert_eq!(row["session_id"], session.as_str());

    // The dispatcher reads both ends.
    let rows = store.delivery_rows().expect("rows");
    let find = |id: i64| {
        rows.as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id).cloned())
            .expect("the row")
    };
    let old_session = format!("session_worker_moved_{old}");
    assert_eq!(find(old)["reassigned_as"], new);
    assert_eq!(find(old)["reassigned_to_session"], session.as_str());
    assert_eq!(find(new)["reassign_of"], old);
    assert_eq!(find(new)["reassign_from_session"], old_session.as_str());

    // The session's links, both ways.
    let links = store.session_links(&old_session).expect("links");
    assert_eq!(
        links["reassigned_to"],
        json!({"task": new, "session_id": session})
    );
    assert_eq!(links["reassigned_from"], Value::Null);
    let links = store.session_links(&session).expect("links");
    assert_eq!(
        links["reassigned_from"],
        json!({"task": old, "session_id": old_session})
    );
    assert_eq!(links["restart_of"], json!({}));

    // Only a delivered task is reassigned, and a refusal records nothing.
    let error = refusal(store.task_reassign(old, Some("again")));
    assert!(error.contains("is cancelled, not delivered"), "{error}");
    let error = refusal(store.task_reassign(new, Some("again")));
    assert!(error.contains("is assigned, not delivered"), "{error}");
    assert_eq!(records(&mut client, "task.cancelled").len(), 1);
}

/// The new task starts from the old worker's last checkpoint (not a
/// set-aside), named as a reassign's.
#[test]
fn a_reassigned_task_starts_from_the_old_workers_last_checkpoint() {
    let (store, _schema) = store("reassign_fork");
    let (_, old) = delivered(&store, "forked");
    let agent = format!("agent_worker_forked_{old}");
    let session = format!("session_worker_forked_{old}");
    let commit = |reason: CheckpointReason, n: u32| {
        let commit = CommitId::new(format!("{n:040x}")).expect("valid commit");
        store
            .append(NewEvent {
                agent_id: AgentId::new(&agent).expect("valid agent"),
                session_id: SessionId::new(&session).expect("valid session"),
                execution_id: None,
                source: Source::Bridge,
                source_event_id: Some(format!("commit:{n}")),
                kind: EventKind::ArtifactCommitted {
                    reason,
                    artifact: ArtifactRef {
                        project: "missions".to_string(),
                        branch: BranchName::new(&agent).expect("valid branch"),
                        commit,
                    },
                    files: Vec::new(),
                },
            })
            .expect("append");
    };
    commit(CheckpointReason::ToolCompleted, 1);
    commit(CheckpointReason::ExecutionEnded, 2);
    let new = store.task_reassign(old, None).expect("reassigned")["task"]
        .as_i64()
        .expect("the new task");
    assert_eq!(
        store.objective_fork(new).expect("the fork"),
        json!({"task": old, "commit": format!("{:040x}", 2), "reassign": true})
    );
}

#[test]
fn the_page_restarts_and_reassigns_through_its_own_function_alone() {
    let (store, schema) = store("restart_human");
    let mut client = admin(&schema);
    let (_, task) = delivered(&store, "paged");
    let session = SessionId::new(format!("session_worker_paged_{task}")).expect("session");
    let key = |value: &str| IdempotencyKey::new(value.to_string()).expect("valid key");
    let page = PostgresStore::connect_with_options(
        &role_url_with_passfile(&schema_url(&schema), "spawn_human", None)
            .expect("the human login's URL"),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the human login connects");
    let HumanTask::Moved(answer) = page
        .human_task(
            &session,
            "restart",
            Some("from the page"),
            &key("k-restart-1"),
        )
        .expect("restarted")
    else {
        panic!("the session holds a delivered task");
    };
    assert_eq!(answer["task"], task);
    let (restart, _) = records(&mut client, "task.restarted")
        .pop()
        .expect("the restart");
    assert_eq!(restart["by"], "human");
    assert_eq!(restart["reason"], "from the page");
    assert_eq!(restart["key"], "k-restart-1");

    let supervisor = SessionId::new("session_supervisor").expect("session");
    let HumanTask::Refused(why) = page
        .human_task(&supervisor, "restart", Some("no task"), &key("k-no-task"))
        .expect("answered")
    else {
        panic!("the supervisor holds no delivered task");
    };
    assert_eq!(why, MoveRefusal::NotMovable);
    assert!(
        why.words().contains("or its task or mission changed"),
        "a refusal that may come from a closure raced with the page never claims only that no task runs"
    );
    assert!(
        page.human_task(&session, "stop", None, &key("k-bad-action"))
            .is_err(),
        "a closed set of actions"
    );
    assert_eq!(records(&mut client, "task.restarted").len(), 1);

    // The page's login calls no other mission function; the owner does not
    // call the page's.
    let mut raw = Client::connect(
        &role_url_with_passfile(&schema_url(&schema), "spawn_human", None)
            .expect("the login's URL"),
        postgres::NoTls,
    )
    .expect("connects");
    let error = raw
        .query_one("select spawn_task_restart($1, $2)", &[&task, &"x"])
        .expect_err("not the page's");
    assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    let error = raw
        .query_one(
            "select spawn_human_task($1, $2, $3, $4)",
            &[&session.as_str(), &"restart", &"x", &""],
        )
        .expect_err("empty key refused");
    assert_eq!(error.code(), Some(&SqlState::INVALID_PARAMETER_VALUE));
    let error = client
        .query_one(
            "select spawn_human_task($1, $2, $3, $4)",
            &[&session.as_str(), &"restart", &"x", &"k-owner"],
        )
        .expect_err("only the page");
    assert_eq!(error.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));

    let HumanTask::Moved(answer) = page
        .human_task(
            &session,
            "reassign",
            Some("moved from the page"),
            &key("k-reassign-1"),
        )
        .expect("reassigned")
    else {
        panic!("the session holds a delivered task");
    };
    assert_ne!(answer["task"], task);
    let (cancelled, _) = records(&mut client, "task.cancelled")
        .pop()
        .expect("the cancel");
    assert_eq!(cancelled["by"], "human");
    assert_eq!(cancelled["reassigned_as"], answer["task"]);
    assert_eq!(cancelled["key"], "k-reassign-1");
}

#[test]
fn human_restart_and_reassign_enforce_idempotency_replay_and_conflict() {
    let (store, schema) = store("restart_human_idem");
    let mut client = admin(&schema);
    let (_, task) = delivered(&store, "paged");
    let (_, other_task) = delivered(&store, "other_paged");
    let session = SessionId::new(format!("session_worker_paged_{task}")).expect("session");
    let other_session =
        SessionId::new(format!("session_worker_other_paged_{other_task}")).expect("other session");
    let key = |value: &str| IdempotencyKey::new(value.to_string()).expect("valid key");
    let page = PostgresStore::connect_with_options(
        &role_url_with_passfile(&schema_url(&schema), "spawn_human", None)
            .expect("the human login's URL"),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the human login connects");

    let HumanTask::Moved(answer) = page
        .human_task(
            &session,
            "restart",
            Some("from the page"),
            &key("k-restart-1"),
        )
        .expect("restarted")
    else {
        panic!("the session holds a delivered task");
    };
    let HumanTask::Moved(replayed) = page
        .human_task(
            &session,
            "restart",
            Some(" from the page "),
            &key("k-restart-1"),
        )
        .expect("replayed restart")
    else {
        panic!("replay returns first result");
    };
    assert_eq!(replayed, answer);
    assert_eq!(records(&mut client, "task.restarted").len(), 1);

    for (target_session, action, reason, label) in [
        (&session, "reassign", "from the page", "cross-action"),
        (&other_session, "restart", "from the page", "cross-session"),
        (&session, "restart", "different reason", "different reason"),
    ] {
        let HumanTask::Refused(conflict) = page
            .human_task(target_session, action, Some(reason), &key("k-restart-1"))
            .expect("conflict answered")
        else {
            panic!("{label} reuse refused");
        };
        assert_eq!(conflict, MoveRefusal::KeyUsed, "{label}");
    }
    assert_eq!(records(&mut client, "task.restarted").len(), 1);

    let HumanTask::Moved(reassigned) = page
        .human_task(
            &session,
            "reassign",
            Some("moved from the page"),
            &key("k-reassign-1"),
        )
        .expect("reassigned")
    else {
        panic!("the session holds a delivered task");
    };
    let HumanTask::Moved(replayed_reassign) = page
        .human_task(
            &session,
            "reassign",
            Some("moved from the page"),
            &key("k-reassign-1"),
        )
        .expect("replayed reassign")
    else {
        panic!("replayed reassign returns the created replacement task");
    };
    assert_eq!(replayed_reassign, reassigned);
    assert_eq!(records(&mut client, "task.cancelled").len(), 1);
    assert_eq!(records(&mut client, "task.assigned").len(), 3);

    for (action, reason, label) in [
        ("reassign", "changed reason", "different reassign reason"),
        ("restart", "moved from the page", "reassign-as-restart"),
    ] {
        let HumanTask::Refused(conflict) = page
            .human_task(&session, action, Some(reason), &key("k-reassign-1"))
            .expect("conflict answered")
        else {
            panic!("{label} refused");
        };
        assert_eq!(conflict, MoveRefusal::KeyUsed, "{label}");
    }
    assert_eq!(records(&mut client, "task.cancelled").len(), 1);
}

/// The supervisor's login restarts and reassigns, named as it is.
#[test]
fn the_supervisor_restarts_and_reassigns_under_its_own_name() {
    let (store, schema) = store("restart_supervisor");
    let mut client = admin(&schema);
    let (_, task) = delivered(&store, "supervised");
    let supervisor = PostgresStore::connect_with_options(
        &role_url_with_passfile(&schema_url(&schema), "spawn_supervisor", None)
            .expect("the login's URL"),
        &spawn_postgres::ConnectOptions::default(),
    )
    .expect("the supervisor's login connects");
    supervisor
        .task_restart(task, Some("stalled"))
        .expect("restarted");
    assert_eq!(
        records(&mut client, "task.restarted")
            .pop()
            .expect("the restart")
            .0["by"],
        "spawn_supervisor"
    );
    let new = supervisor
        .task_reassign(task, Some("still stalled"))
        .expect("reassigned")["task"]
        .clone();
    let (cancelled, _) = records(&mut client, "task.cancelled")
        .pop()
        .expect("the cancel");
    assert_eq!(cancelled["by"], "spawn_supervisor");
    assert_eq!(cancelled["reassigned_as"], new);
}

/// The recovery's records take the two new causes, on the final path.
#[test]
fn an_interruption_may_be_restarted_or_reassigned() {
    let (store, _schema) = store("restart_causes");
    for cause in ["restarted", "reassigned"] {
        store
            .host_record(&json!({
                "type": "execution.interrupted", "agent_id": "agent_worker_a_1",
                "session_id": "session_worker_a_1", "execution_id": format!("exec_{cause}"),
                "cause": cause, "evidence": {"to_session": "session_worker_a_2"},
                "path": "final", "attempt": 1, "due_ms": null, "fact_event_id": 1,
            }))
            .unwrap_or_else(|error| panic!("{cause}: {error}"));
    }
    let error = refusal(store.host_record(&json!({
        "type": "execution.interrupted", "agent_id": "agent_worker_a_1",
        "session_id": "session_worker_a_1", "execution_id": "exec_x",
        "cause": "moved", "evidence": {}, "path": "final", "attempt": 1,
    })));
    assert!(error.contains("not an interruption cause"), "{error}");
}

fn deliver_remote_restart_task(
    store: &spawn_postgres::PostgresStore,
    mission: i64,
    label: &str,
    job_id: &str,
) -> i64 {
    let base = "c".repeat(40);
    let task = store
        .task_assign(mission, "ephemeral", label, "Do it.", "default")
        .expect("assign");
    let agent = format!("agent_worker_{label}_{task}");
    let session = format!("session_worker_{label}_{task}");
    let spec = RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(mission),
        task_id: Some(task),
        spec: json!({"timeout_s": 3600, "inputs": {"engine": "claude",
                     "terminal": job_id, "workspace": {"repo": "spawn", "base": &base},
                     "prompt_mode": "oneshot", "initial_prompt": "Do it."},
                     "artifact_urls": [{"role": "baseline_bundle",
                     "url": format!("/node/v1/artifacts/sha256:{}", "a".repeat(64)),
                     "digest": format!("sha256:{}", "a".repeat(64)), "size": 4096}]}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_claude".to_string(), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some(base),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    };
    assert!(
        store
            .task_delivered_remote(
                task,
                &DeliveryFence {
                    revisions: 0,
                    agent_id: &agent,
                    session_id: &session
                },
                &spec
            )
            .expect("delivered")
    );
    task
}

#[test]
fn remote_restart_accepts_non_running_agent_jobs_and_refuses_active_or_locked() {
    let (store, schema) = store("restart_remote_states");
    let mut client = admin(&schema);
    let mission = store
        .mission_add("Remote", &json!([]), "human")
        .expect("add");

    for (idx, state) in ["completed", "cancelled", "fallback_local", "dead_letter"]
        .iter()
        .enumerate()
    {
        let job_id = format!("agent-restart-ok-{idx}");
        let task = deliver_remote_restart_task(&store, mission, &format!("ok{idx}"), &job_id);
        client
            .execute(
                "update spawn_remote_jobs set state = $1 where job_id = $2",
                &[state, &job_id],
            )
            .expect("set state");
        let answer = store
            .task_restart(task, Some("remote recovery"))
            .unwrap_or_else(|e| panic!("{state} should restart: {e}"));
        assert_eq!(answer["redispatch"], true, "{state}");
        assert_eq!(answer["old_remote_job"], job_id);
        assert_eq!(task_row(&mut client, task)["state"], "assigned");
    }

    for (idx, state) in ["queued", "leased", "result_pending"].iter().enumerate() {
        let job_id = format!("agent-restart-no-{idx}");
        let task = deliver_remote_restart_task(&store, mission, &format!("no{idx}"), &job_id);
        client
            .execute(
                "update spawn_remote_jobs \
                 set state = $1, \
                     node_id = case when $1 in ('leased', 'result_pending') then 'node-a' end, \
                     lease_expires_ms = case when $1 in ('leased', 'result_pending') then 9999999999999 end \
                 where job_id = $2",
                &[state, &job_id],
            )
            .expect("set state");
        let err = refusal(store.task_restart(task, Some("too early")));
        assert!(
            err.contains("cannot be restarted locally"),
            "{state}: {err}"
        );
    }

    let locked_job = "agent-restart-locked";
    let locked_task = deliver_remote_restart_task(&store, mission, "locked", locked_job);
    client
        .execute(
            "update spawn_remote_jobs set state = 'completed' where job_id = $1",
            &[&locked_job],
        )
        .expect("set completed");
    client
        .execute(
            "insert into spawn_remote_return_locks \
             (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id, fence_token, deadline_ms) \
             values ($1, $2, 1, $3, 1, 'w', 'f', 9999999999999)",
            &[&locked_task, &locked_job, &"d".repeat(40)],
        )
        .expect("lock");
    let err = refusal(store.task_restart(locked_task, None));
    assert!(err.contains("reserved return publication"), "{err}");
}
