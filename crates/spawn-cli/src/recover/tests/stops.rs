#![cfg(test)]

use super::super::classify::{classify, stop_fact};
use super::super::facts::{Facts, Stop, StopAction, StopFact, StopKind};
use super::super::one::One;
use super::super::prompts::{CANCELLED_REVIVAL, handoff_interruption, resume_text_for};
use super::super::records::{Interrupted, RecordedSchedule, RecoverySchedule};
use super::super::revive::resume_prompt;
use super::super::schedule::{stopped_path, way};
use super::super::step::{kept, reassigned_away};
use super::super::{Cause, Path, RESUME_ATTEMPTS};
use super::{end, facts, stop};
use serde_json::{Value, json};
use spawn_core::event::EndCause;

/// A cancelled task's stop is the dispatcher's interrupt: the notice's
/// resume follows it, so the recovery must not record it as `final`
/// (`interrupt_end`). A person's stop, the supervisor's, the
/// dispatcher's other stops and the recovery's own still end it.
#[test]
fn only_a_dispatchers_cancel_stop_is_an_interrupt() {
    let stop = |principal: &str, key: &str| Stop {
        command_id: 1,
        principal: principal.to_string(),
        key: key.to_string(),
        action: StopAction::Stop,
        created_at_ms: 0,
        succeeded: Some(true),
        error: None,
    };
    let dispatcher = crate::dispatch::DISPATCHER;
    assert!(stop(dispatcher, "cancel-stop-63-exec_482").cancelled_task());
    assert!(!stop(dispatcher, "restart-18-1-stop").cancelled_task());
    assert!(!stop(dispatcher, "reassign-18-stop").cancelled_task());
    assert!(!stop(dispatcher, "pause-8-23954-exec_206").cancelled_task());
    assert!(!stop("bb-person", "cancel-stop-63-exec_482").cancelled_task());
    assert!(!stop("spawn-supervisor", "cancel-stop-63-exec_482").cancelled_task());
    assert!(!stop("spawn-liveness", "recover-exec_4-1-stop").cancelled_task());

    // Its end is `stopped`, on the way back of a resume; any other
    // stop's end stays final.
    let cancelled = stop(dispatcher, "cancel-stop-63-exec_482");
    let facts = Facts {
        stop: Some(StopFact {
            stop: &cancelled,
            kind: StopKind::CancelledTask,
        }),
        ..Facts::default()
    };
    assert!(facts.task_cancelled());
    let cause = classify(&facts);
    assert_eq!(cause, Cause::Stopped);
    let (path, evidence) = stopped_path(cause, true, true, 0);
    assert_eq!(path, Path::Resume);
    assert!(evidence.is_empty());
    assert_eq!(stopped_path(cause, false, true, 0).0, Path::Final);
    assert_eq!(stopped_path(Cause::Restarted, true, true, 0).0, Path::Final);

    // A cancel stop that failed and succeeded only on the dispatcher's
    // retry (`stop-<execution>-retry-<n>`) is still the cancelled
    // task's stop: the retry carries its purpose, as for `moved`.
    let failed = Stop {
        succeeded: Some(false),
        error: Some("kill-session refused".to_string()),
        ..stop(dispatcher, "cancel-stop-63-exec_482")
    };
    let retried = [failed.clone(), stop(dispatcher, "stop-exec_482-retry-1")];
    assert!(
        !retried[1].cancelled_task(),
        "the retry's own key says nothing"
    );
    let empty_work = crate::deliver::Work::default();
    assert_eq!(
        stop_fact(&retried, "session", &empty_work),
        Some(StopFact {
            stop: &retried[1],
            kind: StopKind::CancelledTask,
        })
    );
    assert_eq!(
        stop_fact(std::slice::from_ref(&cancelled), "session", &empty_work),
        Some(StopFact {
            stop: &cancelled,
            kind: StopKind::CancelledTask,
        })
    );
    // A retry of a restart's stop, a person's stop after the cancel
    // stop, or nothing that reached the engine: not a cancelled task's.
    let restart_retried = [
        stop(dispatcher, "restart-18-1-stop"),
        stop(dispatcher, "stop-exec_482-retry-1"),
    ];
    assert_eq!(
        stop_fact(&restart_retried, "session", &empty_work),
        Some(StopFact {
            stop: &restart_retried[1],
            kind: StopKind::Other,
        })
    );
    let person_after = [cancelled.clone(), stop("bb-person", "person-stop-1")];
    assert_eq!(
        stop_fact(&person_after, "session", &empty_work),
        Some(StopFact {
            stop: &person_after[1],
            kind: StopKind::Other,
        })
    );
    assert_eq!(stop_fact(&[failed], "session", &empty_work), None);
    assert_eq!(stop_fact(&[], "session", &empty_work), None);
}

/// A cancelled task's stop resumes under `way`'s bounds: with no native
/// session to resume (the Bridge would refuse every resume), or after
/// three failed resumes in a row, it is a handoff, never a resume
/// retried without end. With a native session and fewer failures it is
/// a resume.
#[test]
fn a_cancelled_tasks_stop_with_no_native_session_hands_off() {
    let (path, evidence) = stopped_path(Cause::Stopped, true, false, 0);
    assert_eq!(path, Path::Handoff);
    assert_eq!(evidence["native"], json!("none"));
    for failures in 0..RESUME_ATTEMPTS {
        let (path, evidence) = stopped_path(Cause::Stopped, true, true, failures);
        assert_eq!(path, Path::Resume, "{failures} failed resumes");
        assert!(evidence.is_empty());
    }
    let (path, evidence) = stopped_path(Cause::Stopped, true, true, RESUME_ATTEMPTS);
    assert_eq!(path, Path::Handoff);
    assert_eq!(evidence["resumes_failed"], json!(RESUME_ATTEMPTS));
    // Any other stop stays final, native session or not.
    assert_eq!(stopped_path(Cause::Stopped, false, false, 0).0, Path::Final);

    // The handoff's new native session is not told to carry on.
    let record = |evidence: Value| Interrupted {
        event_id: 1,
        at_ms: 1_000,
        cause: Cause::Stopped,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Handoff { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence,
    };
    let cancelled = record(
        json!({"principal": "spawn-dispatch", "task_cancelled": true,
                                  "native": "none"}),
    );
    let text = handoff_interruption(&cancelled, "");
    assert!(text.contains("Do not continue that task"), "{text}");
    assert!(!text.contains("carry on"), "{text}");
    let other = record(json!({"principal": "spawn-dispatch"}));
    assert!(handoff_interruption(&other, "").contains("carry on"));
}

/// The revival after a cancelled task's stop never tells the worker to
/// continue: its task is cancelled. Any other revival still does.
#[test]
fn the_revival_after_a_cancelled_tasks_stop_does_not_continue_it() {
    let record = |cause: Cause, evidence: Value| Interrupted {
        event_id: 1,
        at_ms: 1_000,
        cause,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Resume { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence,
    };
    let cancelled = record(
        Cause::Stopped,
        json!({"principal": "spawn-dispatch", "task_cancelled": true}),
    );
    assert!(cancelled.is_cancelled_stop());
    let text = One::input_text(&cancelled);
    assert_eq!(text, CANCELLED_REVIVAL);
    assert!(text.contains("Do not continue that task"), "{text}");
    assert!(!text.contains("Continue your task"), "{text}");
    let crashed = record(Cause::Crashed, json!({"exit_code": 1}));
    assert!(!crashed.is_cancelled_stop());
    assert!(One::input_text(&crashed).contains("Continue your task"));
    assert!(!record(Cause::Stopped, json!({"principal": "bb-person"})).is_cancelled_stop());
}

/// The recovery's resume of the supervisor (first attempt and retry
/// both word it with `resume_prompt`) ends with the cluster's capacity, as
/// its handoff does; a worker's resume reads no ledger and says nothing of
/// it.
#[test]
fn the_supervisors_recovery_resume_carries_the_cluster_capacity() {
    let last = Interrupted {
        event_id: 1,
        at_ms: 1_000,
        cause: Cause::Crashed,
        schedule: RecordedSchedule::Explicit(RecoverySchedule::Resume { due_ms: 1_000 }),
        attempt: 1,
        fact_event_id: 0,
        evidence: json!({"exit_code": 1}),
    };
    let section = "\n\nCLUSTER CAPACITY (from the nodes' last beats):\nnodes 1: active 1, \
draining 0, stale 0, offline 0\n";
    let supervisor = resume_prompt(
        crate::supervise::SUPERVISOR_SESSION,
        "exec_7",
        &last,
        || section.to_string(),
    );
    assert!(
        supervisor.starts_with(&resume_text_for("exec_7", &last)),
        "{supervisor}"
    );
    assert!(supervisor.ends_with(section), "{supervisor}");
    assert!(supervisor.contains("Continue your task"), "{supervisor}");
    let worker = resume_prompt("session_worker_a_7", "exec_7", &last, || {
        panic!("a worker's resume never reads the ledger")
    });
    assert_eq!(worker, resume_text_for("exec_7", &last));
    assert!(!worker.contains("CLUSTER CAPACITY"), "{worker}");
}

/// Mission rows with task 7 of `session_worker_a_7` delivered and
/// restarted once, and task 8 of `session_worker_b_8` reassigned as
/// task 9 of `session_worker_b_9`.
fn moved_work() -> crate::deliver::Work {
    let row = |id: i64, session: &str, state: &str| -> crate::deliver::TaskRow {
        serde_json::from_value(json!({
            "id": id, "mission_id": 1, "kind": "ephemeral",
            "agent_id": session.replace("session_", "agent_"), "session_id": session,
            "brief": "b", "state": state,
        }))
        .expect("a task row")
    };
    let mut restarted = row(7, "session_worker_a_7", "delivered");
    restarted.restart = Some(crate::deliver::Restart {
        n: 1,
        execution_id: Some("exec_a".to_string()),
        by: Some("human".to_string()),
        reason: None,
    });
    let mut old = row(8, "session_worker_b_8", "cancelled");
    old.reassigned_as = Some(9);
    old.reassigned_to_session = Some("session_worker_b_9".to_string());
    crate::deliver::Work {
        tasks: vec![restarted, old, row(9, "session_worker_b_9", "assigned")],
        ..crate::deliver::Work::default()
    }
}

fn dispatcher_stop(key: &str, command_id: i64) -> Stop {
    Stop {
        principal: "spawn-dispatch".to_string(),
        ..stop(key, command_id)
    }
}

/// The cause `restarted` or `reassigned` comes from the record the
/// dispatcher's own Stop names, never from a key alone: the same key
/// from anyone else, or one no record gives, is `stopped`.
#[test]
fn a_restart_or_reassign_is_told_from_its_record_and_the_dispatchers_stop() {
    let work = moved_work();
    let assert_fact = |stops: &[Stop], session: &str, expected: &Stop, kind: StopKind| {
        assert_eq!(
            stop_fact(stops, session, &work),
            Some(StopFact {
                stop: expected,
                kind,
            })
        );
    };
    let restart = dispatcher_stop("restart-7-1-stop", 40);
    assert_fact(
        std::slice::from_ref(&restart),
        "session_worker_a_7",
        &restart,
        StopKind::Restarted { task: 7, n: 1 },
    );
    let reassign = dispatcher_stop("reassign-8-stop", 41);
    let expected_reassigned = StopKind::Reassigned {
        task: 8,
        to_task: 9,
        to_session: Some("session_worker_b_9".to_string()),
    };
    assert_fact(
        std::slice::from_ref(&reassign),
        "session_worker_b_8",
        &reassign,
        expected_reassigned.clone(),
    );
    // A retry of the dispatcher's Stop carries its purpose.
    let retry = dispatcher_stop("stop-exec_b-retry-1", 42);
    assert_fact(
        &[reassign.clone(), retry.clone()],
        "session_worker_b_8",
        &retry,
        expected_reassigned,
    );
    // A person's Stop with the dispatcher's key is a person's.
    let fake = stop("restart-7-1-stop", 43);
    assert_fact(
        std::slice::from_ref(&fake),
        "session_worker_a_7",
        &fake,
        StopKind::Other,
    );
    // A restart no record gives (another n), or another session's.
    let wrong_n = dispatcher_stop("restart-7-2-stop", 44);
    assert_fact(
        std::slice::from_ref(&wrong_n),
        "session_worker_a_7",
        &wrong_n,
        StopKind::Other,
    );
    assert_fact(
        std::slice::from_ref(&restart),
        "session_worker_b_8",
        &restart,
        StopKind::Other,
    );
    // A later person's Stop is the one that ended it.
    let later_person = stop("bb-stop", 45);
    assert_fact(
        &[restart.clone(), later_person.clone()],
        "session_worker_a_7",
        &later_person,
        StopKind::Other,
    );

    let ended = end(EndCause::Stopped, None, None);
    let told = Facts {
        stop: stop_fact(std::slice::from_ref(&restart), "session_worker_a_7", &work),
        ..facts(Some(&ended))
    };
    assert_eq!(classify(&told), Cause::Restarted);
    assert_eq!(way(Cause::Restarted, true, 0).0, Path::Final);
    let reassigned = Facts {
        stop: stop_fact(std::slice::from_ref(&reassign), "session_worker_b_8", &work),
        ..facts(Some(&ended))
    };
    assert_eq!(classify(&reassigned), Cause::Reassigned);
    assert_eq!(way(Cause::Reassigned, true, 0).0, Path::Final);
    assert_eq!(
        classify(&Facts {
            stop: Some(StopFact {
                stop: &restart,
                kind: StopKind::Other,
            }),
            ..facts(Some(&ended))
        }),
        Cause::Stopped,
        "without the record it is a Stop like any other"
    );
    assert_eq!(
        serde_json::from_value::<Cause>(json!("restarted")).expect("restarted cause"),
        Cause::Restarted
    );
    assert_eq!(
        serde_json::from_value::<Cause>(json!("reassigned")).expect("reassigned cause"),
        Cause::Reassigned
    );
}

/// The recovery keeps a reassigned ephemeral worker (to record its end)
/// but never revives it.
#[test]
fn a_reassigned_worker_is_kept_to_record_its_end_and_never_revived() {
    let work = moved_work();
    let none = std::collections::BTreeMap::new();
    assert!(kept("agent_worker_b_8", "session_worker_b_8", &work, &none));
    assert!(reassigned_away("session_worker_b_8", &work));
    assert!(!reassigned_away("session_worker_a_7", &work));
    assert!(kept("agent_worker_a_7", "session_worker_a_7", &work, &none));
    assert!(!kept(
        "agent_worker_b_9",
        "session_worker_b_9",
        &work,
        &none
    ));
}

/// AR-5C: an ephemeral worker whose task went to a node did none of it
/// here: the recovery neither keeps it for that task nor ends it as
/// reassigned away.
#[test]
fn a_worker_whose_task_went_to_a_node_is_not_kept_for_it() {
    let mut work = moved_work();
    for task in &mut work.tasks {
        task.remote_job = Some(format!("agent-0123456789ab-k3x9q2m{}", task.id));
    }
    let none = std::collections::BTreeMap::new();
    assert!(!kept(
        "agent_worker_a_7",
        "session_worker_a_7",
        &work,
        &none
    ));
    assert!(!reassigned_away("session_worker_b_8", &work));
    assert!(!kept(
        "agent_worker_b_8",
        "session_worker_b_8",
        &work,
        &none
    ));
}
