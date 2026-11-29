#![cfg(test)]

use super::super::Cause;
use super::super::Path;
use super::super::classify::classify;
use super::super::facts::{Facts, RecordedEndCause, Stop, StopAction};
use super::super::records::{
    Interrupted, Recorded, RecordedSchedule, RecoverySchedule, Sent, SentOutcome,
};
use super::super::rows::{Executed, Execution, FactsRow};
use super::super::state::{LoopStart, Recovery};
use serde_json::{Value, json};
use spawn_core::port::TerminalServer;

/// `resume_path` takes the record's own path (GitHub #76): a `stopped`
/// recorded as `resume` is revived, a `final` one (a person's stop, or
/// a wait made final) never is, and a record that names no path takes
/// its cause's own.
#[test]
fn the_way_back_is_the_recorded_path_and_a_final_one_is_never_revived() {
    let parse_interrupted = |cause: &str, path: Option<&str>| -> Interrupted {
        let record = match path {
            Some("final") => json!({"type": "execution.interrupted", "cause": cause,
                                    "path": "final", "attempt": 1, "due_ms": null}),
            Some(path) => json!({"type": "execution.interrupted", "cause": cause,
                                 "path": path, "attempt": 1, "due_ms": 1_000}),
            None => json!({"type": "execution.interrupted", "cause": cause, "attempt": 1}),
        };
        let parsed: Recorded = serde_json::from_value(json!({
            "event_id": 1,
            "at_ms": 1_000,
            "record": record,
        }))
        .expect("valid interrupted record");
        match parsed {
            Recorded::Interrupted(interrupted) => interrupted,
            Recorded::Cleared { .. } => panic!("expected interrupted"),
        }
    };
    assert_eq!(
        parse_interrupted("stopped", Some("resume")).effective_path(),
        Path::Resume
    );
    assert_eq!(
        parse_interrupted("stopped", Some("final")).effective_path(),
        Path::Final
    );
    assert_eq!(
        parse_interrupted("stopped", None).effective_path(),
        Path::Final
    );
    assert_eq!(
        parse_interrupted("stopped", Some("handoff")).effective_path(),
        Path::Handoff
    );
    assert_eq!(
        parse_interrupted("stopped", Some("wait")).effective_path(),
        Path::Wait
    );
    // A model wait whose retries are spent is recorded final: skipped.
    assert_eq!(
        parse_interrupted("model_unavailable", Some("final")).effective_path(),
        Path::Final
    );
    assert_eq!(
        parse_interrupted("model_unavailable", None).effective_path(),
        Path::Wait
    );
}

#[test]
fn an_execution_reads_the_server_its_terminal_started_on() {
    let row: Execution = serde_json::from_value(json!({
        "id": "exec_7",
        "started_at_ms": 1_000,
        "terminal_server": {"pid": 812, "started_at_ms": 2_000},
    }))
    .expect("an execution with its server");
    assert!(row.is_live());
    assert_eq!(
        row.terminal_server,
        Some(TerminalServer {
            pid: 812,
            started_at_ms: 2_000,
        })
    );
    let old: Execution = serde_json::from_value(json!({
        "id": "exec_7",
        "started_at_ms": 1_000,
        "terminal_server": null,
    }))
    .expect("an execution from before the record");
    assert!(old.is_live());
    assert_eq!(old.terminal_server, None);
}

#[test]
fn execution_boundary_rejects_impossible_states_and_facts_row_fails_closed() {
    for end_cause in ["exited", "stopped", "lost"] {
        let parsed: Execution = serde_json::from_value(json!({
            "id": "exec_1",
            "started_at_ms": 1_000,
            "ended_at_ms": 2_000,
            "cause": end_cause,
            "exit_code": 1,
            "signal": 9,
            "evidence": "pane gone",
            "end_event_id": 42,
        }))
        .expect("valid ended execution");
        assert!(!parsed.is_live());
        assert_eq!(parsed.end().expect("ended").event_id, 42);
    }

    // Running execution with any execution.ended field is rejected.
    for bad in [
        json!({"id": "exec_1", "started_at_ms": 1_000, "cause": "exited"}),
        json!({"id": "exec_1", "started_at_ms": 1_000, "exit_code": 0}),
        json!({"id": "exec_1", "started_at_ms": 1_000, "signal": 9}),
        json!({"id": "exec_1", "started_at_ms": 1_000, "evidence": "lost"}),
        json!({"id": "exec_1", "started_at_ms": 1_000, "end_event_id": 90}),
        // Ended execution missing cause, unknown cause, or non-positive/missing end_event_id.
        json!({"id": "exec_1", "started_at_ms": 1_000, "ended_at_ms": 2_000, "end_event_id": 90}),
        json!({"id": "exec_1", "started_at_ms": 1_000, "ended_at_ms": 2_000, "cause": "bogus", "end_event_id": 90}),
        json!({"id": "exec_1", "started_at_ms": 1_000, "ended_at_ms": 2_000, "cause": "exited"}),
        json!({"id": "exec_1", "started_at_ms": 1_000, "ended_at_ms": 2_000, "cause": "exited", "end_event_id": 0}),
    ] {
        assert!(
            serde_json::from_value::<Execution>(bad.clone()).is_err(),
            "expected illegal execution rejected: {bad}"
        );
    }

    // FactsRow with execution: null succeeds (never ran); malformed execution fails closed.
    let never_ran: FactsRow = serde_json::from_value(json!({
        "session_id": "session_worker_1",
        "agent_id": "agent_worker_1",
        "execution": null,
    }))
    .expect("null execution is legal");
    assert!(never_ran.execution.is_none());

    let malformed_row = serde_json::from_value::<FactsRow>(json!({
        "session_id": "session_worker_1",
        "agent_id": "agent_worker_1",
        "execution": {"id": "exec_1", "started_at_ms": 1_000, "ended_at_ms": 2_000},
    }));
    assert!(
        malformed_row.is_err(),
        "malformed execution in FactsRow must fail closed instead of swallowing"
    );
}

#[test]
fn recorded_boundary_enforces_schedule_and_rejects_illegal_combinations() {
    for (path, due_ms, expected) in [
        (
            "resume",
            json!(1_000),
            RecoverySchedule::Resume { due_ms: 1_000 },
        ),
        (
            "handoff",
            json!(2_000),
            RecoverySchedule::Handoff { due_ms: 2_000 },
        ),
        (
            "wait",
            json!(3_000),
            RecoverySchedule::Wait { due_ms: 3_000 },
        ),
        ("final", Value::Null, RecoverySchedule::Final),
    ] {
        let parsed: Recorded = serde_json::from_value(json!({
            "event_id": 10,
            "at_ms": 500,
            "record": {
                "type": "execution.interrupted",
                "cause": "crashed",
                "path": path,
                "attempt": 1,
                "due_ms": due_ms,
                "fact_event_id": 7,
                "evidence": {},
            }
        }))
        .expect("valid schedule");
        match parsed {
            Recorded::Interrupted(interrupted) => {
                assert_eq!(interrupted.schedule, RecordedSchedule::Explicit(expected));
                assert_eq!(interrupted.explicit_path(), Some(expected.path()));
                assert_eq!(interrupted.effective_path(), expected.path());
            }
            Recorded::Cleared { .. } => panic!("expected Interrupted"),
        }
    }

    let cleared: Recorded = serde_json::from_value(json!({
        "event_id": 11,
        "at_ms": 600,
        "record": {"type": "execution.cleared", "cause": "disk_full", "waited_ms": 100}
    }))
    .expect("valid cleared record");
    assert_eq!(
        cleared,
        Recorded::Cleared {
            event_id: 11,
            at_ms: 600
        }
    );

    for bad_record in [
        json!({"type": "execution.interrupted", "cause": "stopped", "path": "final", "attempt": 1, "due_ms": 1_000}),
        json!({"type": "execution.interrupted", "cause": "crashed", "path": "resume", "attempt": 1, "due_ms": "soon"}),
        json!({"type": "execution.interrupted", "cause": "crashed", "path": "resume", "attempt": 0, "due_ms": 1_000}),
        json!({"type": "execution.interrupted", "cause": "unknown_cause", "path": "final", "attempt": 1}),
        json!({"type": "execution.interrupted", "cause": "crashed", "path": "loop_forever", "attempt": 1, "due_ms": 1_000}),
        json!({"type": "host.disk", "state": "low"}),
        json!({"cause": "crashed"}),
        json!(42),
    ] {
        let err = serde_json::from_value::<Recorded>(json!({
            "event_id": 1,
            "at_ms": 1_000,
            "record": bad_record,
        }));
        assert!(
            err.is_err(),
            "expected illegal recovery record rejected: {bad_record}"
        );
    }
}

#[test]
fn sent_boundary_enforces_outcome_invariants() {
    let pending: Sent = serde_json::from_value(json!({
        "key": "recover-exec_1-1",
        "created_at_ms": 100,
        "finished_at_ms": null,
        "succeeded": null,
    }))
    .expect("pending sent");
    assert_eq!(pending.outcome, SentOutcome::Pending);

    let cancelled: Sent = serde_json::from_value(json!({
        "key": "recover-exec_1-1",
        "created_at_ms": 100,
        "finished_at_ms": 200,
        "succeeded": null,
    }))
    .expect("cancelled sent");
    assert_eq!(
        cancelled.outcome,
        SentOutcome::Cancelled {
            finished_at_ms: 200
        }
    );

    for (ok, expected) in [
        (
            true,
            SentOutcome::Succeeded {
                finished_at_ms: 300,
            },
        ),
        (
            false,
            SentOutcome::Failed {
                finished_at_ms: 300,
            },
        ),
    ] {
        let parsed: Sent = serde_json::from_value(json!({
            "key": "recover-exec_1-1",
            "created_at_ms": 100,
            "finished_at_ms": 300,
            "succeeded": ok,
        }))
        .expect("finished sent");
        assert_eq!(parsed.outcome, expected);
    }

    for succeeded in [true, false] {
        assert!(
            serde_json::from_value::<Sent>(json!({
                "key": "recover-exec_1-1",
                "created_at_ms": 100,
                "finished_at_ms": null,
                "succeeded": succeeded,
            }))
            .is_err()
        );
    }
}

#[test]
fn executed_stop_action_and_loop_start_enforce_invariants() {
    // Executed: legal running, legal ended with last_cause, reject duration without ended_at_ms & invalid cause.
    let ok_exec: Executed = serde_json::from_value(json!({
        "id": "exec_1",
        "started_at_ms": 100,
        "ended_at_ms": 500,
        "duration_ms": 400,
        "progress": true,
        "key": "recover-exec_0-1",
        "last_cause": "model_unavailable",
    }))
    .expect("valid executed");
    assert_eq!(ok_exec.last_cause, Some(Cause::ModelUnavailable));
    assert!(
        serde_json::from_value::<Executed>(json!({
            "id": "exec_1",
            "started_at_ms": 100,
            "ended_at_ms": null,
            "duration_ms": 400,
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<Executed>(json!({
            "id": "exec_1",
            "started_at_ms": 100,
            "last_cause": "bogus",
        }))
        .is_err()
    );

    // StopAction: stop & discard allowed, others rejected.
    for (action, expected) in [("stop", StopAction::Stop), ("discard", StopAction::Discard)] {
        let stop: Stop = serde_json::from_value(json!({
            "command_id": 1,
            "principal": "human",
            "key": "human-1",
            "action": action,
        }))
        .expect("valid stop action");
        assert_eq!(stop.action, expected);
    }
    assert!(
        serde_json::from_value::<Stop>(json!({
            "command_id": 1,
            "principal": "human",
            "key": "human-1",
            "action": "input",
        }))
        .is_err()
    );

    // Recovery LoopStart invariants.
    let mut recovery = Recovery::new();
    assert_eq!(recovery.earlier_boot_id(), None);
    recovery.start = LoopStart::Recorded {
        earlier_boot_id: Some("boot-abc".to_string()),
    };
    assert_eq!(recovery.earlier_boot_id(), Some("boot-abc"));
}

#[test]
fn historical_2026_11_08_shapes_decode_cleanly() {
    // 1. Historical `execution.ended` with `cause: "memory_limit"` (4492e363..47717497).
    let legacy_exec: Execution = serde_json::from_value(json!({
        "id": "exec_1436",
        "started_at_ms": 1_762_560_000_000_i64,
        "ended_at_ms": 1_762_560_005_000_i64,
        "cause": "memory_limit",
        "exit_code": null,
        "signal": 9,
        "evidence": "systemd oom-kill",
        "end_event_id": 77,
    }))
    .expect("historical memory_limit execution.ended must decode");
    let ended = legacy_exec.end().expect("ended");
    assert_eq!(ended.cause, RecordedEndCause::MemoryLimit);
    assert_eq!(json!(ended.cause), json!("memory_limit"));
    assert_eq!(
        classify(&Facts {
            end: Some(ended),
            ..Facts::default()
        }),
        Cause::Crashed
    );

    // 2. Historical non-`final` `execution.interrupted` without `due_ms` (or `due_ms: null`).
    for (path, due_field, expected_path) in [
        ("resume", None, Path::Resume),
        ("handoff", Some(Value::Null), Path::Handoff),
        ("wait", None, Path::Wait),
    ] {
        let mut rec = json!({
            "type": "execution.interrupted",
            "cause": "memory_limit",
            "path": path,
            "attempt": 1,
            "fact_event_id": 77,
            "evidence": {},
        });
        if let Some(due) = due_field {
            rec["due_ms"] = due;
        }
        let parsed: Recorded = serde_json::from_value(json!({
            "event_id": 88,
            "at_ms": 1_762_560_006_000_i64,
            "record": rec,
        }))
        .expect("historical non-final record without due_ms must decode");
        match parsed {
            Recorded::Interrupted(interrupted) => {
                assert_eq!(
                    interrupted.schedule,
                    RecordedSchedule::Legacy {
                        path: Some(expected_path),
                        due_ms: None,
                    }
                );
                assert_eq!(interrupted.explicit_path(), Some(expected_path));
                assert_eq!(interrupted.effective_path(), expected_path);
                assert_eq!(interrupted.due_ms(), None);
            }
            Recorded::Cleared { .. } => panic!("expected Interrupted"),
        }
    }
}
