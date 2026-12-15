//! Pure digests of a coordination DAG: causal events and plan rollups.

use std::collections::BTreeMap;

use super::super::digest::Sha256;
use super::types::{DagEventKind, GateEvidence, NodeOutcome};

const ROLLUP_DOMAIN: &[u8] = b"spawn-dag-rollup-v1";
const EVENT_DOMAIN: &[u8] = b"spawn-dag-event-v1";

const EVENT_START_NODE: u8 = 0;
const EVENT_RECORD_GATE: u8 = 1;
const EVENT_ESCALATE_NODE: u8 = 2;
const EVENT_VERIFY_WAVE: u8 = 3;
const EVENT_FINALIZE_ROLLUP: u8 = 4;

const GATE_FMT_CLIPPY_TEST: u8 = 0;
const GATE_BOUNDARY_GUARD: u8 = 1;
const GATE_BLIND_VECTOR_SUITE: u8 = 2;

const STATUS_PENDING: u8 = 0;
const STATUS_RUNNING: u8 = 1;
const STATUS_GATE_REJECTED: u8 = 2;
const STATUS_VERIFIED: u8 = 3;
const STATUS_ESCALATED: u8 = 4;

fn len_bytes(bytes: usize) -> [u8; 8] {
    u64::try_from(bytes).unwrap_or(u64::MAX).to_be_bytes()
}

fn push_len_prefixed(preimage: &mut Vec<u8>, field: &[u8]) {
    preimage.extend_from_slice(&len_bytes(field.len()));
    preimage.extend_from_slice(field);
}

fn push_outcome(preimage: &mut Vec<u8>, outcome: &NodeOutcome) {
    match outcome {
        NodeOutcome::Pending {} => push_len_prefixed(preimage, &[STATUS_PENDING]),
        NodeOutcome::Running { attempt, worker } => {
            push_len_prefixed(preimage, &[STATUS_RUNNING]);
            push_len_prefixed(preimage, &attempt.to_be_bytes());
            push_len_prefixed(preimage, worker.as_bytes());
        }
        NodeOutcome::GateRejected {
            attempts_used,
            diagnostic_digest,
            reason,
        } => {
            push_len_prefixed(preimage, &[STATUS_GATE_REJECTED]);
            push_len_prefixed(preimage, &attempts_used.to_be_bytes());
            push_len_prefixed(preimage, diagnostic_digest.as_bytes());
            push_len_prefixed(preimage, reason.as_bytes());
        }
        NodeOutcome::Verified {
            attempts,
            head_commit,
            gate_digest,
        } => {
            push_len_prefixed(preimage, &[STATUS_VERIFIED]);
            push_len_prefixed(preimage, &attempts.to_be_bytes());
            push_len_prefixed(preimage, head_commit.as_str().as_bytes());
            push_len_prefixed(preimage, gate_digest.as_bytes());
        }
        NodeOutcome::Escalated {
            attempts_used,
            reason,
        } => {
            push_len_prefixed(preimage, &[STATUS_ESCALATED]);
            push_len_prefixed(preimage, &attempts_used.to_be_bytes());
            push_len_prefixed(preimage, reason.as_bytes());
        }
    }
}

/// Digest of a plan's rollup: the plan, then every node's outcome.
pub fn compute_rollup_digest(plan_id: &str, outcomes: &BTreeMap<String, NodeOutcome>) -> Sha256 {
    let mut bytes = Vec::with_capacity(64 + plan_id.len() + outcomes.len() * 96);
    push_len_prefixed(&mut bytes, ROLLUP_DOMAIN);
    push_len_prefixed(&mut bytes, plan_id.as_bytes());
    for (node_id, outcome) in outcomes {
        push_len_prefixed(&mut bytes, node_id.as_bytes());
        push_outcome(&mut bytes, outcome);
    }
    Sha256::of(&bytes)
}

fn push_opt_str(preimage: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => push_len_prefixed(preimage, &[0]),
        Some(text) => {
            push_len_prefixed(preimage, &[1]);
            push_len_prefixed(preimage, text.as_bytes());
        }
    }
}

fn push_gate_evidence(preimage: &mut Vec<u8>, gate: &GateEvidence) {
    match gate {
        GateEvidence::FmtClippyTest {
            clippy_warnings,
            tests_passed,
            tests_failed,
            diagnostic_digest,
            reason,
        } => {
            push_len_prefixed(preimage, &[GATE_FMT_CLIPPY_TEST]);
            push_len_prefixed(preimage, &clippy_warnings.to_be_bytes());
            push_len_prefixed(preimage, &tests_passed.to_be_bytes());
            push_len_prefixed(preimage, &tests_failed.to_be_bytes());
            push_len_prefixed(preimage, diagnostic_digest.as_bytes());
            push_opt_str(preimage, reason.as_deref());
        }
        GateEvidence::BoundaryGuard {
            violations,
            diagnostic_digest,
            reason,
        } => {
            push_len_prefixed(preimage, &[GATE_BOUNDARY_GUARD]);
            push_len_prefixed(preimage, &violations.to_be_bytes());
            push_len_prefixed(preimage, diagnostic_digest.as_bytes());
            push_opt_str(preimage, reason.as_deref());
        }
        GateEvidence::BlindVectorSuite {
            passed,
            total,
            diagnostic_digest,
            reason,
        } => {
            push_len_prefixed(preimage, &[GATE_BLIND_VECTOR_SUITE]);
            push_len_prefixed(preimage, &passed.to_be_bytes());
            push_len_prefixed(preimage, &total.to_be_bytes());
            push_len_prefixed(preimage, diagnostic_digest.as_bytes());
            push_opt_str(preimage, reason.as_deref());
        }
    }
}

fn push_event_kind(preimage: &mut Vec<u8>, kind: &DagEventKind) {
    match kind {
        DagEventKind::StartNode { node_id, worker } => {
            push_len_prefixed(preimage, &[EVENT_START_NODE]);
            push_len_prefixed(preimage, node_id.as_bytes());
            push_len_prefixed(preimage, worker.as_bytes());
        }
        DagEventKind::RecordGate {
            node_id,
            worker,
            head_commit,
            touched_paths,
            gate,
        } => {
            push_len_prefixed(preimage, &[EVENT_RECORD_GATE]);
            push_len_prefixed(preimage, node_id.as_bytes());
            push_len_prefixed(preimage, worker.as_bytes());
            push_len_prefixed(preimage, head_commit.as_str().as_bytes());
            push_len_prefixed(preimage, &len_bytes(touched_paths.len()));
            for path in touched_paths {
                push_len_prefixed(preimage, path.as_bytes());
            }
            push_gate_evidence(preimage, gate);
        }
        DagEventKind::EscalateNode { node_id, reason } => {
            push_len_prefixed(preimage, &[EVENT_ESCALATE_NODE]);
            push_len_prefixed(preimage, node_id.as_bytes());
            push_len_prefixed(preimage, reason.as_bytes());
        }
        DagEventKind::VerifyWave { wave, node_ids } => {
            push_len_prefixed(preimage, &[EVENT_VERIFY_WAVE]);
            push_len_prefixed(preimage, &wave.to_be_bytes());
            push_len_prefixed(preimage, &len_bytes(node_ids.len()));
            for id in node_ids {
                push_len_prefixed(preimage, id.as_bytes());
            }
        }
        DagEventKind::FinalizeRollup {
            expected_verified_count,
        } => {
            push_len_prefixed(preimage, &[EVENT_FINALIZE_ROLLUP]);
            push_len_prefixed(preimage, &expected_verified_count.to_be_bytes());
        }
    }
}

/// Canonical digest of one DAG event envelope: `seq`, `prev_digest`, and `kind`.
pub fn compute_event_digest(seq: u64, prev_digest: Option<&Sha256>, kind: &DagEventKind) -> Sha256 {
    let mut bytes = Vec::new();
    push_len_prefixed(&mut bytes, EVENT_DOMAIN);
    push_len_prefixed(&mut bytes, &seq.to_be_bytes());
    match prev_digest {
        None => push_len_prefixed(&mut bytes, &[0]),
        Some(digest) => {
            push_len_prefixed(&mut bytes, &[1]);
            push_len_prefixed(&mut bytes, digest.as_bytes());
        }
    }
    push_event_kind(&mut bytes, kind);
    Sha256::of(&bytes)
}
