#![cfg(test)]

use super::super::Cause;
use super::super::facts::{End, ExecutionState, RecordedEndCause, ToolFailure, Turn};
use super::super::pending::{Fact, pending};
use super::super::records::{
    Interrupted, Recorded, RecordedSchedule, RecoverySchedule, Sent, SentOutcome,
};
use super::super::rows::Execution;
use super::{stop, turn};
use serde_json::Value;

fn execution(ended: Option<i64>) -> Execution {
    Execution {
        id: "exec_7".to_string(),
        engine: None,
        model_label: None,
        started_at_ms: 1_000,
        workspace: None,
        terminal_server: None,
        state: match ended {
            None => ExecutionState::Running,
            Some(ended_at_ms) => ExecutionState::Ended(End {
                event_id: 90,
                ended_at_ms,
                cause: RecordedEndCause::Exited,
                exit_code: Some(0),
                signal: None,
                evidence: None,
            }),
        },
    }
}

fn recorded_interrupted(
    schedule: RecoverySchedule,
    attempt: u32,
    fact: i64,
    event_id: i64,
) -> Recorded {
    Recorded::Interrupted(Interrupted {
        event_id,
        at_ms: 1_000,
        cause: Cause::Crashed,
        schedule: RecordedSchedule::Explicit(schedule),
        attempt,
        fact_event_id: fact,
        evidence: Value::Null,
    })
}

/// The clear of an interruption: what shows its cause gone, recorded after it.
fn cleared_after(_wait: &Recorded, event_id: i64) -> Recorded {
    Recorded::Cleared {
        event_id,
        at_ms: 1_400,
    }
}

/// A restarted loop reads the same records and finds nothing to record
/// twice: the fact behind the latest interruption is explained, and the
/// next one is not.
#[test]
fn a_restarted_loop_records_nothing_twice() {
    let execution = execution(Some(2_000));
    let turns = vec![
        Turn {
            event_id: 50,
            ..turn(Some(529), Some("overloaded"), "API Error: 529")
        },
        Turn {
            event_id: 60,
            at_ms: 1_500,
            ..turn(Some(529), Some("overloaded"), "API Error: 529")
        },
    ];
    // Nothing recorded: the first failed turn is the next fact.
    match pending(&[], &turns, &[], &execution, &[], &[]) {
        Some(Fact::Turn { turn, cause }) => {
            assert_eq!(turn.event_id, 50);
            assert_eq!(cause, Cause::ModelUnavailable);
        }
        _ => panic!("the first failed turn"),
    }
    // That turn recorded: the second one.
    let first = recorded_interrupted(RecoverySchedule::Wait { due_ms: 1_000 }, 1, 50, 10);
    match pending(
        std::slice::from_ref(&first),
        &turns,
        &[],
        &execution,
        &[],
        &[],
    ) {
        Some(Fact::Turn { turn, cause }) => {
            assert_eq!(turn.event_id, 60);
            assert_eq!(cause, Cause::ModelUnavailable);
        }
        _ => panic!("the second failed turn"),
    }
    // Both, their wait cleared, and the end after them.
    let second = recorded_interrupted(RecoverySchedule::Wait { due_ms: 1_000 }, 2, 60, 11);
    let clear = cleared_after(&second, 12);
    match pending(
        &[first.clone(), second.clone(), clear.clone()],
        &turns,
        &[],
        &execution,
        &[],
        &[],
    ) {
        Some(Fact::End(end)) => assert_eq!(end.event_id, 90),
        _ => panic!("the end"),
    }
    // An open wait explains the end: its revival resumes it.
    assert!(
        pending(
            &[first.clone(), second.clone()],
            &turns,
            &[],
            &execution,
            &[],
            &[]
        )
        .is_none(),
        "an open wait's end is its revival's, not a new interruption"
    );
    // The end recorded: nothing, however often the loop reads it.
    let ended = recorded_interrupted(RecoverySchedule::Resume { due_ms: 1_000 }, 3, 90, 13);
    assert!(
        pending(
            &[first, second, clear, ended],
            &turns,
            &[],
            &execution,
            &[],
            &[]
        )
        .is_none(),
        "a restarted loop records the same interruption once"
    );
}

/// A full disk's tool failure is an interruption of its own: the engine
/// ends the turn with Claude Code's ENOSPC message and waits at its
/// prompt, and no failed turn or end says so. Any other failed tool is
/// the work's, and no fact at all.
#[test]
fn a_full_disks_tool_failure_is_a_fact_and_the_earliest_one_wins() {
    let full = ToolFailure {
        event_id: 55,
        at_ms: 1_000,
        text: "Disk full: a test write failed with ENOSPC (the volume, or the user's quota \
               on it, has no space left)"
            .to_string(),
    };
    assert_eq!(full.cause(), Some(Cause::DiskFull));
    let other = ToolFailure {
        event_id: 56,
        at_ms: 1_100,
        text: "exit 1".to_string(),
    };
    assert_eq!(other.cause(), None, "a failed tool is the work's");
    let execution = execution(Some(2_000));
    // The disk's failure is the next fact, ahead of the end at 90.
    match pending(&[], &[], std::slice::from_ref(&full), &execution, &[], &[]) {
        Some(Fact::Tool { tool, cause }) => {
            assert_eq!(tool.event_id, 55);
            assert_eq!(cause, Cause::DiskFull);
        }
        _ => panic!("the disk's tool failure"),
    }
    // An ordinary failed tool explains nothing: the end is next.
    match pending(&[], &[], std::slice::from_ref(&other), &execution, &[], &[]) {
        Some(Fact::End(end)) => assert_eq!(end.event_id, 90),
        _ => panic!("the end"),
    }
    // The first of a failed turn and a disk failure in the log is the
    // fact, whichever it is.
    let earlier = Turn {
        event_id: 50,
        ..turn(Some(529), Some("overloaded"), "API Error: 529")
    };
    assert!(matches!(
        pending(
            &[],
            std::slice::from_ref(&earlier),
            std::slice::from_ref(&full),
            &execution,
            &[],
            &[]
        ),
        Some(Fact::Turn { .. })
    ));
    let later = Turn {
        event_id: 60,
        ..turn(Some(529), Some("overloaded"), "API Error: 529")
    };
    assert!(matches!(
        pending(
            &[],
            std::slice::from_ref(&later),
            std::slice::from_ref(&full),
            &execution,
            &[],
            &[]
        ),
        Some(Fact::Tool { .. })
    ));
}

#[test]
fn an_open_wait_explains_its_execution_until_a_person_stops_it() {
    let execution = execution(Some(2_000));
    let waiting = recorded_interrupted(RecoverySchedule::Wait { due_ms: 1_000 }, 1, 50, 10);
    // The wait is open: the end is its revival's, not a new interruption.
    assert!(
        pending(
            std::slice::from_ref(&waiting),
            &[],
            &[],
            &execution,
            &[],
            &[]
        )
        .is_none()
    );
    // A person's Stop since: it is.
    let stopped = stop("bb-stop-3", 7);
    assert!(matches!(
        pending(
            std::slice::from_ref(&waiting),
            &[],
            &[],
            &execution,
            &[stopped],
            &[]
        ),
        Some(Fact::End(_))
    ));
    // A handoff's own Stop explains the end it made.
    let handoff = recorded_interrupted(RecoverySchedule::Handoff { due_ms: 1_000 }, 1, 50, 10);
    let sent = Sent {
        key: "recover-exec_7-1-stop".to_string(),
        created_at_ms: 1,
        outcome: SentOutcome::Succeeded { finished_at_ms: 2 },
    };
    assert!(
        pending(&[handoff], &[], &[], &execution, &[], &[sent]).is_none(),
        "the handoff's stop is no interruption of its own"
    );
}
