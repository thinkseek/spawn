#![cfg(test)]

use super::super::classify::{classify, retry_at, server_gone};
use super::super::facts::{Facts, Outage, StopFact, StopKind, Turn};
use super::super::names::CauseExt;
use super::super::pending::refused;
use super::super::schedule::way;
use super::super::{Cause, Path};
use super::{end, facts, stop, turn};
use serde_json::json;
use spawn_core::event::EndCause;
use spawn_core::port::{ServerSeen, TerminalServer};

/// A host restart is the server that ran the execution gone, told by
/// its identity, whatever answers when the end is read and whatever
/// order the ends are read in (objective 44).
#[test]
fn a_terminal_server_is_gone_when_the_one_that_ran_the_execution_is_gone() {
    // The server before the restart, and the one the first resume
    // started after it, 3.5 s into its launch.
    let before = TerminalServer {
        pid: 812,
        started_at_ms: 1_000_000,
    };
    let after = TerminalServer {
        pid: 812,
        started_at_ms: 9_000_000,
    };
    // Recorded at 5_000_000, before the restart; ran on `before`.
    let recorded = 5_000_000;
    // (a) No server answers: gone.
    assert!(server_gone(Some(&before), recorded, ServerSeen::Gone));
    assert!(server_gone(None, recorded, ServerSeen::Gone));
    // (a) Another server answers (a resume started it): gone, read
    // before or after that resume alike. The same pid is not the
    // same server.
    assert!(server_gone(
        Some(&before),
        recorded,
        ServerSeen::Answers(Some(after))
    ));
    let other_pid = TerminalServer { pid: 813, ..before };
    assert!(server_gone(
        Some(&before),
        recorded,
        ServerSeen::Answers(Some(other_pid))
    ));
    // (b) The server that ran it answers: not gone, a crash. Also for an
    // execution recorded before the slow launch that started its
    // server: its server is younger than its record, and is its own.
    assert!(!server_gone(
        Some(&before),
        recorded,
        ServerSeen::Answers(Some(before))
    ));
    let resumed_at = after.started_at_ms - 3_500;
    assert!(!server_gone(
        Some(&after),
        resumed_at,
        ServerSeen::Answers(Some(after))
    ));
    // (c) No identity recorded (before this change, or a failed
    // write): gone when the answering server started after the record,
    // not gone when it started before.
    assert!(server_gone(
        None,
        recorded,
        ServerSeen::Answers(Some(after))
    ));
    assert!(!server_gone(
        None,
        recorded,
        ServerSeen::Answers(Some(before))
    ));
    // A host that cannot tell which server answers keeps today's rule:
    // a crash, never a restart it cannot show.
    assert!(!server_gone(
        Some(&before),
        recorded,
        ServerSeen::Answers(None)
    ));
    assert!(!server_gone(None, recorded, ServerSeen::Answers(None)));
}

#[test]
fn a_signal_is_a_crash_and_a_clean_exit_is_an_exit() {
    let crashed = end(EndCause::Exited, None, Some(9));
    assert_eq!(classify(&facts(Some(&crashed))), Cause::Crashed);
    let nonzero = end(EndCause::Exited, Some(1), None);
    assert_eq!(classify(&facts(Some(&nonzero))), Cause::Crashed);
    let clean = end(EndCause::Exited, Some(0), None);
    assert_eq!(classify(&facts(Some(&clean))), Cause::Exited);
    // A terminal that disappeared while its server lives on is a crash.
    let gone = end(EndCause::Lost, None, None);
    assert_eq!(classify(&facts(Some(&gone))), Cause::Crashed);
    // A stop the Bridge recorded on its own (a workspace kept off its
    // branch) ends the session: nothing revives it.
    let stopped = end(EndCause::Stopped, None, None);
    assert_eq!(classify(&facts(Some(&stopped))), Cause::Stopped);
}

#[test]
fn the_more_specific_fact_wins() {
    let nonzero = end(EndCause::Exited, Some(1), None);
    // A non-zero exit under the disk floor is a full disk, not a crash.
    let reading = crate::disk::Reading {
        place: crate::disk::Place {
            label: "workspace",
            path: std::path::PathBuf::from("/ws"),
        },
        free: 100 * 1024 * 1024,
    };
    let full = Facts {
        disk: Some(&reading),
        ..facts(Some(&nonzero))
    };
    assert_eq!(classify(&full), Cause::DiskFull);
    // A host restart outranks the full disk it may have found.
    let restarted = Facts {
        terminal_server_gone: true,
        ..full
    };
    assert_eq!(classify(&restarted), Cause::HostRestart);
    // A person's Stop outranks everything.
    let stopped = stop("bb-stop-1", 7);
    let by_person = Facts {
        stop: Some(StopFact {
            stop: &stopped,
            kind: StopKind::Other,
        }),
        terminal_server_gone: true,
        ..facts(Some(&nonzero))
    };
    assert_eq!(classify(&by_person), Cause::Stopped);
    // The budget outranks the end the integrator's Stop made.
    let over = json!({"event_id": 12, "record": {"budget": {"tool_calls": 150}}});
    let over_budget = Facts {
        over_budget: Some(&over),
        ..facts(Some(&nonzero))
    };
    assert_eq!(classify(&over_budget), Cause::Budget);
    // A memory kill outranks the signal a host restart would explain.
    let memory = json!({"scope": "agent_worker_x", "memory_max": 4096, "oom_kills": 1});
    let oom = Facts {
        memory: Some(&memory),
        terminal_server_gone: true,
        ..facts(Some(&nonzero))
    };
    assert_eq!(classify(&oom), Cause::MemoryLimit);
    // An end inside a database outage is the outage's.
    let outage = Outage {
        from_ms: 10,
        to_ms: 20,
        failed_passes: 3,
        error: "connection closed".to_string(),
    };
    let dark = Facts {
        outage: Some(&outage),
        ..facts(Some(&nonzero))
    };
    assert_eq!(classify(&dark), Cause::DatabaseUnavailable);
    // An end found at recovery with its terminal server gone.
    let lost_end = end(EndCause::Lost, None, None);
    let lost = Facts {
        terminal_server_gone: true,
        ..facts(Some(&lost_end))
    };
    assert_eq!(classify(&lost), Cause::HostRestart);
}

#[test]
fn the_model_causes_are_read_from_the_engines_tags() {
    assert_eq!(
        turn(Some(529), Some("overloaded"), "API Error: 529").cause(),
        Some(Cause::ModelUnavailable)
    );
    assert_eq!(
        turn(Some(503), None, "API Error: 503 no eligible upstream").cause(),
        Some(Cause::ModelUnavailable)
    );
    assert_eq!(
        turn(Some(429), Some("rate_limit"), "API Error: 429 quota").cause(),
        Some(Cause::ModelUnavailable)
    );
    // A dropped connection has no status at all.
    assert_eq!(
        turn(
            None,
            Some("unknown"),
            "API Error: Connection lost mid-response"
        )
        .cause(),
        Some(Cause::ModelUnavailable)
    );
    assert_eq!(
        turn(Some(401), Some("authentication_failed"), "API Error: 401").cause(),
        Some(Cause::ModelAuth)
    );
    assert_eq!(
        turn(Some(403), None, "API Error: 403 Request not allowed").cause(),
        Some(Cause::ModelAuth)
    );
    // Only the text: "Not logged in · Please run /login".
    assert_eq!(
        turn(None, None, "Not logged in · Please run /login").cause(),
        Some(Cause::ModelAuth)
    );
    assert_eq!(
        turn(Some(400), Some("invalid_request"), "Prompt is too long").cause(),
        Some(Cause::ContextExhausted)
    );
    // An engine that wrote no status (Claude Code before 2.1).
    assert_eq!(
        turn(None, None, "API Error: 529 {\"type\":\"error\"}").cause(),
        Some(Cause::ModelUnavailable)
    );
    assert_eq!(
        turn(None, None, "Prompt is too long").cause(),
        Some(Cause::ContextExhausted)
    );
    // A refused request of another kind is no interruption at all.
    assert_eq!(
        turn(
            Some(400),
            Some("invalid_request"),
            "max_tokens is too large"
        )
        .cause(),
        None
    );
}

#[test]
fn a_quota_message_that_names_a_time_sets_retry_at() {
    let at = 20 * 3_600_000; // 20:00 UTC
    let named = retry_at(
        "API Error: Request rejected (429) · upstream account quota usage limit has been \
         reached · available again at 22:00 UTC",
        at,
    );
    assert_eq!(named, Some(22 * 3_600_000));
    // A time already past is the next day's.
    assert_eq!(
        retry_at("available again at 09:30 UTC", 20 * 3_600_000),
        Some(86_400_000 + 9 * 3_600_000 + 30 * 60_000)
    );
    assert_eq!(retry_at("API Error: 529 Overloaded", at), None);
    assert_eq!(retry_at("available again at 99:00 UTC", at), None);
}

/// Objective 39: a request the model refuses for good (neither
/// transient, nor a login, nor an exhausted context) is a model error;
/// the engine's own end after it, with no progress since, is
/// `model_error` on the final path, below a person's Stop.
#[test]
fn an_end_after_a_refused_request_is_a_final_model_error() {
    let invalid = turn(
        Some(400),
        Some("invalid_request"),
        "API Error: 400 unexpected tool_use_id found in tool_result blocks",
    );
    assert!(invalid.model_error());
    assert!(turn(Some(404), None, "API Error: 404 model not found").model_error());
    assert!(turn(Some(413), None, "API Error: 413 request too large").model_error());
    for transient in [
        turn(Some(529), Some("overloaded"), "API Error: 529"),
        turn(Some(500), None, "API Error: 500"),
        turn(None, Some("rate_limit"), "API Error: rate limited"),
        turn(Some(401), Some("authentication_failed"), "API Error: 401"),
        turn(Some(400), None, "Prompt is too long"),
    ] {
        assert!(!transient.model_error(), "{transient:?}");
    }
    assert_eq!(Cause::ModelError.name(), "model_error");
    assert_eq!(Cause::ModelError.path(), Path::Final);
    assert_eq!(
        serde_json::from_value::<Cause>(json!("model_error")).expect("cause deserialize"),
        Cause::ModelError
    );

    // The latest failed turn before the end, with no progress after it.
    let turns = [invalid.clone()];
    assert_eq!(refused(&turns, 0, 0, Some(90)), Some(&invalid));
    assert_eq!(refused(&turns, 49, 0, Some(90)), Some(&invalid));
    assert_eq!(refused(&turns, 60, 0, None), None, "progress after it");
    assert_eq!(refused(&turns, 0, 50, None), None, "already recorded");
    assert_eq!(refused(&turns, 0, 0, Some(40)), None, "after the end");
    let later = Turn {
        event_id: 70,
        ..turn(Some(529), Some("overloaded"), "API Error: 529")
    };
    assert_eq!(
        refused(&[invalid.clone(), later], 0, 0, None),
        None,
        "a transient failure after it is the latest"
    );

    let nonzero = end(EndCause::Exited, Some(1), None);
    let after_refusal = Facts {
        model_error: Some(&invalid),
        ..facts(Some(&nonzero))
    };
    assert_eq!(classify(&after_refusal), Cause::ModelError);
    let clean = end(EndCause::Exited, Some(0), None);
    assert_eq!(
        classify(&Facts {
            model_error: Some(&invalid),
            ..facts(Some(&clean))
        }),
        Cause::ModelError
    );
    let stopped = stop("bb-stop-1", 7);
    assert_eq!(
        classify(&Facts {
            stop: Some(StopFact {
                stop: &stopped,
                kind: StopKind::Other,
            }),
            ..after_refusal
        }),
        Cause::Stopped,
        "a person's Stop outranks every model cause"
    );
    assert_eq!(classify(&facts(Some(&nonzero))), Cause::Crashed);
    let (path, _) = way(Cause::ModelError, true, 0);
    assert_eq!(path, Path::Final);
}
