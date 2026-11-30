#![cfg(test)]

//! A report waiting for review cites a sealed handoff by its outcome and
//! digest, never a quote of it; a prose report (a brief-only task's) reads
//! as it always did.

use serde_json::json;
use spawn_core::coord::Sha256;

use super::super::news::{ReportNote, report_line};

fn note(handoff: &serde_json::Value) -> ReportNote {
    serde_json::from_value(json!({
        "id": 612, "mission_id": 7, "kind": "ephemeral", "session_id": "session_worker_612",
        "revisions": 2, "report": "Stub prompt written.\nPrompt tests pass.",
        "handoff": handoff,
    }))
    .expect("a report note, as mission news reads it")
}

#[test]
fn a_prose_report_is_quoted_as_before() {
    assert_eq!(
        report_line(&note(&serde_json::Value::Null)),
        "task #612 revision 2 (ephemeral, mission #7): `task accept --id 612 --revision 2` or \
         `task reject --id 612 --revision 2 --note ...`; the worker's report, quoted: «Stub \
         prompt written. Prompt tests pass.»"
    );
}

#[test]
fn a_sealed_handoff_is_cited_by_its_outcome_and_digest() {
    let digest = Sha256::of(b"a sealed handoff");
    let done = report_line(&note(
        &json!({ "digest": digest.to_string(), "outcome": {"type": "done"} }),
    ));
    assert_eq!(
        done,
        format!(
            "task #612 revision 2 (ephemeral, mission #7): `task accept --id 612 --revision 2` or \
             `task reject --id 612 --revision 2 --note ...`; outcome done; handoff {digest} \
             (`spawn context show {digest}` for its summary, facts and artifacts)"
        )
    );
    assert!(
        !done.contains('«'),
        "a sealed handoff is never quoted: {done}"
    );
    let blocked = report_line(&note(&json!({
        "digest": digest.to_string(),
        "outcome": {"type": "blocked", "on": [{"type": "dependency", "task": 611},
                                              {"type": "decision", "question": "Keep it?"}]},
    })));
    assert!(
        blocked.contains("outcome blocked (2 blocker(s), first task #611)"),
        "{blocked}"
    );
    let failed = report_line(&note(&json!({
        "digest": digest.to_string(),
        "outcome": {"type": "failed", "failure": {"type": "infeasible", "why": "no such API"}},
    })));
    assert!(
        failed.contains("outcome failed, infeasible: no such API"),
        "{failed}"
    );
}
