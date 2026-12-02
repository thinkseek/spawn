#![cfg(test)]

//! The coordination records on the control stream (`task.contracted`,
//! `task.drifted`, `decision.recorded`) and `task.reported`'s handoff, read
//! from the golden `spawn-context-v1` vectors: strict reading checks every
//! digest against the record's canonical bytes, legacy prose reports read
//! as they always did, and the replay folds none of them into an episode.

use serde_json::{Value, json};

use super::{ControlRecord, ControlRecordError, ControlRecordKind, parse_stream};
use crate::control::{ReportBody, replay_task_episodes};
use crate::coord::{
    Canonical, DecisionRecord, DriftRecord, HandoffPacket, MAGIC, Sha256, TaskContract,
};

const CONTRACT: &[u8] = include_bytes!("../../../testdata/context-v1/task-contract.ctx");
const PACKET: &[u8] = include_bytes!("../../../testdata/context-v1/handoff-packet.ctx");
const DECISION: &[u8] = include_bytes!("../../../testdata/context-v1/decision.ctx");
const DRIFT: &[u8] = include_bytes!("../../../testdata/context-v1/drift-main-moved.ctx");

/// The packet's commit and summary (`handoff-packet.ctx`).
const PACKET_COMMIT: &str = "9e2d4d28121a6dd8a2fa56adce3d8ddaa71de16e";
const PACKET_SUMMARY: &str = "Stub prompt written; prompts stay under 2 KiB.";

/// A golden vector's JSON and its digest.
fn golden(bytes: &[u8]) -> (Value, String) {
    let json = bytes.strip_prefix(MAGIC).expect("golden magic");
    (
        serde_json::from_slice(json).expect("golden json"),
        Sha256::of(bytes).to_string(),
    )
}

pub(super) fn contracted() -> Value {
    let (contract, digest) = golden(CONTRACT);
    json!({"type": "task.contracted", "id": 612, "revision": 1, "digest": digest,
           "contract": contract})
}

pub(super) fn drifted() -> Value {
    let (mut drift, _) = golden(DRIFT);
    let task = drift["task"].take();
    let map = drift.as_object_mut().expect("drift object");
    map.remove("task");
    map.insert("type".to_string(), json!("task.drifted"));
    map.insert("id".to_string(), task);
    drift
}

pub(super) fn decided() -> Value {
    let (decision, digest) = golden(DECISION);
    json!({"type": "decision.recorded", "digest": digest, "decision": decision})
}

fn reported_packet() -> Value {
    let (handoff, digest) = golden(PACKET);
    json!({"type": "task.reported", "id": 612, "report": PACKET_SUMMARY,
           "commit": PACKET_COMMIT, "handoff": handoff, "handoff_digest": digest})
}

/// `value` with `field` set to `to`.
fn with(value: &Value, field: &str, to: Value) -> Value {
    let mut value = value.clone();
    value[field] = to;
    value
}

/// `value` without `field`.
fn without(value: &Value, field: &str) -> Value {
    let mut value = value.clone();
    value.as_object_mut().expect("object").remove(field);
    value
}

fn assert_refused(value: &Value, snippet: &str) {
    match ControlRecord::from_value_strict(value) {
        Err(ControlRecordError::Invariant { message, .. }) => {
            assert!(message.contains(snippet), "{message} ~ {snippet}");
        }
        other => panic!("expected an invariant refusal ~ {snippet}, got {other:?}"),
    }
    ControlRecord::from_value(value).expect("the loose reading still parses it");
}

/// A mission whose task works under the golden contract, drifts, takes a
/// decision and reports a sealed handoff, beside a second task the
/// mission's close cancels.
pub(super) fn coord_stream() -> Vec<(i64, i64, ControlRecord)> {
    parse_stream(&[
        (
            1,
            100,
            json!({"type": "mission.added", "id": 7, "text": "context", "sources": []}),
        ),
        (
            2,
            110,
            json!({"type": "task.assigned", "id": 612, "mission_id": 7, "kind": "ephemeral", "agent_id": "agent_worker_a_612", "session_id": "session_worker_a_612", "brief": "stub prompt"}),
        ),
        (3, 120, contracted()),
        (
            4,
            130,
            json!({"type": "task.assigned", "id": 613, "mission_id": 7, "kind": "ephemeral", "agent_id": "agent_worker_b_613", "session_id": "session_worker_b_613", "brief": "other"}),
        ),
        (
            5,
            140,
            json!({"type": "task.delivered", "id": 612, "command_id": 1}),
        ),
        (6, 150, drifted()),
        (7, 160, decided()),
        (8, 170, reported_packet()),
        (
            9,
            180,
            json!({"type": "task.reviewed", "id": 612, "accepted": true, "revision": 0}),
        ),
        (
            10,
            190,
            json!({"type": "mission.closed", "id": 7, "state": "done", "summary": "s"}),
        ),
    ])
}

#[test]
fn task_contracted_reads_its_golden_contract_and_writes_it_back() {
    let value = contracted();
    let record = ControlRecord::from_value_strict(&value).expect("strict");
    assert_eq!(record.kind(), ControlRecordKind::TaskContracted);
    let ControlRecord::TaskContracted(read) = &record else {
        panic!("not task.contracted: {record:?}");
    };
    assert_eq!(
        read.contract,
        TaskContract::decode(CONTRACT).expect("golden")
    );
    assert_eq!(read.digest, Sha256::of(CONTRACT));
    assert_eq!(record.to_value().expect("to_value"), value);
}

#[test]
fn task_contracted_refuses_a_header_that_is_not_its_contracts() {
    let value = contracted();
    assert_refused(
        &with(&value, "digest", json!(Sha256::of(b"other").to_string())),
        "is not the digest of the contract",
    );
    assert_refused(&with(&value, "id", json!(613)), "binds task 612 revision 1");
    assert_refused(
        &with(&value, "revision", json!(2)),
        "binds task 612 revision 1",
    );
    let mut zero = with(&value, "revision", json!(0));
    zero["contract"]["revision"] = json!(0);
    assert_refused(&zero, "start at 1");
    let mut unknown = value;
    unknown["contract"]["scope"] = json!("all");
    assert!(
        ControlRecord::from_value(&unknown).is_err(),
        "a contract is closed"
    );
}

#[test]
fn task_drifted_is_its_golden_drift_record() {
    let value = drifted();
    let record = ControlRecord::from_value_strict(&value).expect("strict");
    let ControlRecord::TaskDrifted(read) = &record else {
        panic!("not task.drifted: {record:?}");
    };
    assert_eq!(read.drift(), DriftRecord::decode(DRIFT).expect("golden"));
    assert_eq!(record.to_value().expect("to_value"), value);
    // Twenty paths of 4 KiB: no spawn-context-v1 record holds them.
    let paths: Vec<String> = (0..20)
        .map(|n| format!("p{n:02}/{}", "x".repeat(4000)))
        .collect();
    let oversized = with(&value, "action", json!({"type": "rebase", "paths": paths}));
    assert_refused(&oversized, "the drift has no canonical bytes");
}

#[test]
fn decision_recorded_checks_its_digest() {
    let value = decided();
    let record = ControlRecord::from_value_strict(&value).expect("strict");
    let ControlRecord::DecisionRecorded(read) = &record else {
        panic!("not decision.recorded: {record:?}");
    };
    assert_eq!(
        read.decision,
        DecisionRecord::decode(DECISION).expect("golden")
    );
    assert_eq!(record.to_value().expect("to_value"), value);
    assert_refused(
        &with(&value, "digest", json!(Sha256::of(CONTRACT).to_string())),
        "is not the digest of the decision",
    );
}

#[test]
fn a_legacy_prose_report_reads_as_prose() {
    for value in [
        json!({"type": "task.reported", "id": 3, "report": "done", "commit": "c0"}),
        json!({"type": "task.reported", "id": 3, "report": "done", "commit": null}),
        json!({"type": "task.reported", "id": 3, "report": "done"}),
    ] {
        let record = ControlRecord::from_value_strict(&value).expect("strict");
        let ControlRecord::TaskReported(read) = &record else {
            panic!("not task.reported: {record:?}");
        };
        assert_eq!(read.body().expect("body"), ReportBody::Prose);
        let written = record.to_value().expect("to_value");
        assert!(written.get("handoff").is_none() && written.get("handoff_digest").is_none());
    }
}

#[test]
fn a_sealed_report_reads_as_its_packet() {
    let value = reported_packet();
    let record = ControlRecord::from_value_strict(&value).expect("strict");
    let ControlRecord::TaskReported(read) = &record else {
        panic!("not task.reported: {record:?}");
    };
    let packet = HandoffPacket::decode(PACKET).expect("golden");
    assert_eq!(
        read.body().expect("body"),
        ReportBody::Packet {
            handoff: &packet,
            digest: Sha256::of(PACKET),
        }
    );
    assert_eq!(record.to_value().expect("to_value"), value);
}

#[test]
fn a_sealed_report_refuses_a_handoff_that_is_not_its_own() {
    let value = reported_packet();
    assert_refused(&without(&value, "handoff_digest"), "recorded together");
    assert_refused(&without(&value, "handoff"), "recorded together");
    assert_refused(
        &with(
            &value,
            "handoff_digest",
            json!(Sha256::of(b"x").to_string()),
        ),
        "is not the digest of the handoff",
    );
    assert_refused(&with(&value, "id", json!(613)), "reports task 612, not 613");
    assert_refused(
        &with(&value, "report", json!("something else")),
        "not the handoff's summary",
    );
    assert_refused(
        &with(&value, "commit", json!("c".repeat(40))),
        "not the handoff's commit",
    );
    assert_refused(&without(&value, "commit"), "not the handoff's commit");
}

#[test]
fn the_three_coordination_kinds_are_named_both_ways() {
    for (name, kind) in [
        ("task.contracted", ControlRecordKind::TaskContracted),
        ("task.drifted", ControlRecordKind::TaskDrifted),
        ("decision.recorded", ControlRecordKind::DecisionRecorded),
    ] {
        assert_eq!(ControlRecordKind::parse(name), Some(kind));
        assert_eq!(kind.as_str(), name);
        assert!(ControlRecordKind::ALL.contains(&kind));
        assert!(ControlRecord::ALL_KINDS.contains(&name));
    }
    // 71 kinds through `legacy.imported`; issue #417 appends the three
    // follow-up ledger kinds (`follow_up.set/cancelled/told`) at the tail.
    assert_eq!(ControlRecordKind::ALL.len(), 74);
}

#[test]
fn a_contract_and_a_drift_are_stages_of_their_task_and_move_nothing_else() {
    let stream = coord_stream();
    let coordination = [
        ControlRecordKind::TaskContracted,
        ControlRecordKind::TaskDrifted,
        ControlRecordKind::DecisionRecorded,
    ];
    let bare: Vec<_> = stream
        .iter()
        .filter(|(_, _, record)| !coordination.contains(&record.kind()))
        .cloned()
        .collect();
    assert_eq!(bare.len() + 3, stream.len());
    let mut episodes = replay_task_episodes(&stream);
    let ep = &episodes[0];
    assert_eq!(ep.task_id, 612);
    assert_eq!(ep.last_report.as_deref(), Some(PACKET_SUMMARY));
    assert_eq!(ep.last_report_commit.as_deref(), Some(PACKET_COMMIT));
    let kinds: Vec<ControlRecordKind> = ep.stages.iter().map(|stage| stage.kind).collect();
    assert_eq!(
        kinds,
        [
            ControlRecordKind::TaskAssigned,
            ControlRecordKind::TaskContracted,
            ControlRecordKind::TaskDelivered,
            ControlRecordKind::TaskDrifted,
            ControlRecordKind::TaskReported,
            ControlRecordKind::TaskReviewed,
        ]
    );
    for ep in &mut episodes {
        ep.stages
            .retain(|stage| !coordination.contains(&stage.kind));
    }
    assert_eq!(episodes, replay_task_episodes(&bare));
}

#[test]
fn a_contract_or_a_drift_leaves_its_tasks_update_time_alone() {
    let stream = coord_stream();
    // Each prefix ends with the stage: the task was last moved before it.
    for (k, kind, moved_at) in [
        (3, ControlRecordKind::TaskContracted, 110),
        (6, ControlRecordKind::TaskDrifted, 140),
    ] {
        assert_eq!(stream[k - 1].2.kind(), kind);
        let episodes = replay_task_episodes(&stream[..k]);
        let ep = episodes.iter().find(|ep| ep.task_id == 612).expect("612");
        assert_eq!(ep.stages.last().map(|stage| stage.kind), Some(kind));
        assert_eq!(ep.updated_at_ms, moved_at, "prefix {k}");
    }
}
