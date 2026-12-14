//! Pure digests of a coordination DAG: causal events and plan rollups.
//!
//! Each digest is SHA-256 of a length-prefixed preimage that starts with a
//! domain tag, so an event and a rollup can never collide, and neither
//! can two values that differ in a single field. Nothing here reads a file,
//! a clock, an environment variable or another spawn crate: callers hand in
//! the strings and digests they already hold.

use std::collections::BTreeMap;

use super::super::digest::Sha256;
use super::types::{DagEventKind, GateEvidence, NodeOutcome};
use crate::id::CommitId;

/// Domain tag of a rollup digest.
const ROLLUP_DOMAIN: &[u8] = b"spawn-dag-rollup-v1";
/// Domain tag of a causal event envelope digest.
const EVENT_DOMAIN: &[u8] = b"spawn-dag-event-v1";

/// Tag byte of [`DagEventKind::StartNode`].
const EVENT_START_NODE: u8 = 0;
/// Tag byte of [`DagEventKind::RecordGate`].
const EVENT_RECORD_GATE: u8 = 1;
/// Tag byte of [`DagEventKind::EscalateNode`].
const EVENT_ESCALATE_NODE: u8 = 2;
/// Tag byte of [`DagEventKind::VerifyWave`].
const EVENT_VERIFY_WAVE: u8 = 3;
/// Tag byte of [`DagEventKind::FinalizeRollup`].
const EVENT_FINALIZE_ROLLUP: u8 = 4;

/// Tag byte of [`GateEvidence::FmtClippyTest`].
const GATE_FMT_CLIPPY_TEST: u8 = 0;
/// Tag byte of [`GateEvidence::BoundaryGuard`].
const GATE_BOUNDARY_GUARD: u8 = 1;
/// Tag byte of [`GateEvidence::BlindVectorSuite`].
const GATE_BLIND_VECTOR_SUITE: u8 = 2;

/// Status byte of [`NodeOutcome::Pending`].
const STATUS_PENDING: u8 = 0;
/// Status byte of [`NodeOutcome::Running`].
const STATUS_RUNNING: u8 = 1;
/// Status byte of [`NodeOutcome::GateRejected`].
const STATUS_GATE_REJECTED: u8 = 2;
/// Status byte of [`NodeOutcome::Verified`].
const STATUS_VERIFIED: u8 = 3;
/// Status byte of [`NodeOutcome::Escalated`].
const STATUS_ESCALATED: u8 = 4;

/// Byte length of one field, or `u64::MAX` when the length does not fit.
///
/// A `usize` length is not a `u64` on every target, and truncating it would
/// let two different lengths share a prefix. Saturating keeps the encoding
/// total: such a value cannot be built, and it still cannot collide with one
/// that can.
fn len_bytes(bytes: usize) -> [u8; 8] {
    u64::try_from(bytes).unwrap_or(u64::MAX).to_be_bytes()
}

/// Append `field` behind its own 8-byte big-endian length.
fn push_len_prefixed(preimage: &mut Vec<u8>, field: &[u8]) {
    preimage.extend_from_slice(&len_bytes(field.len()));
    preimage.extend_from_slice(field);
}

/// Append `tag` and then each of `fields`, every one behind its own length.
fn preimage(tag: &[u8], fields: &[&[u8]]) -> Vec<u8> {
    let mut bytes = Vec::new();
    push_len_prefixed(&mut bytes, tag);
    for field in fields {
        push_len_prefixed(&mut bytes, field);
    }
    bytes
}

/// Append the fields only [`NodeOutcome::Running`] carries.
fn push_running(fields: &mut Vec<Vec<u8>>, attempt: u32, worker: &str) {
    fields.push(attempt.to_be_bytes().to_vec());
    fields.push(worker.as_bytes().to_vec());
}

/// Append the fields only [`NodeOutcome::GateRejected`] carries.
fn push_gate_rejected(
    fields: &mut Vec<Vec<u8>>,
    attempts_used: u32,
    diagnostic_digest: &Sha256,
    reason: &str,
) {
    fields.push(attempts_used.to_be_bytes().to_vec());
    fields.push(diagnostic_digest.as_bytes().to_vec());
    fields.push(reason.as_bytes().to_vec());
}

/// Append the fields only [`NodeOutcome::Verified`] carries.
fn push_verified(fields: &mut Vec<Vec<u8>>, attempts: u32, head_commit: &CommitId, gate: &Sha256) {
    fields.push(attempts.to_be_bytes().to_vec());
    fields.push(head_commit.as_str().as_bytes().to_vec());
    fields.push(gate.as_bytes().to_vec());
}

/// Append the fields only [`NodeOutcome::Escalated`] carries.
fn push_escalated(fields: &mut Vec<Vec<u8>>, attempts_used: u32, reason: &str) {
    fields.push(attempts_used.to_be_bytes().to_vec());
    fields.push(reason.as_bytes().to_vec());
}

/// The bytes of one outcome: its status byte, then only the fields that
/// status carries. Every [`NodeOutcome`] variant has its own arm.
fn outcome_fields(outcome: &NodeOutcome) -> Vec<Vec<u8>> {
    let (status, mut fields) = match outcome {
        NodeOutcome::Pending {} => (STATUS_PENDING, Vec::new()),
        NodeOutcome::Running { attempt, worker } => {
            let mut fields = Vec::new();
            push_running(&mut fields, *attempt, worker);
            (STATUS_RUNNING, fields)
        }
        NodeOutcome::GateRejected {
            attempts_used,
            diagnostic_digest,
            reason,
        } => {
            let mut fields = Vec::new();
            push_gate_rejected(&mut fields, *attempts_used, diagnostic_digest, reason);
            (STATUS_GATE_REJECTED, fields)
        }
        NodeOutcome::Verified {
            attempts,
            head_commit,
            gate_digest,
        } => {
            let mut fields = Vec::new();
            push_verified(&mut fields, *attempts, head_commit, gate_digest);
            (STATUS_VERIFIED, fields)
        }
        NodeOutcome::Escalated {
            attempts_used,
            reason,
        } => {
            let mut fields = Vec::new();
            push_escalated(&mut fields, *attempts_used, reason);
            (STATUS_ESCALATED, fields)
        }
    };
    fields.insert(0, vec![status]);
    fields
}

/// Digest of a plan's rollup: the plan, then every node's outcome.
///
/// The preimage is the domain tag `spawn-dag-rollup-v1`, then `plan_id`, then
/// one `(node_id, outcome)` pair per entry of `outcomes`. A [`BTreeMap`]
/// yields those pairs in key order. An outcome contributes its status byte
/// and only the fields that status carries.
pub fn compute_rollup_digest(plan_id: &str, outcomes: &BTreeMap<String, NodeOutcome>) -> Sha256 {
    let owned: Vec<(Vec<u8>, Vec<Vec<u8>>)> = outcomes
        .iter()
        .map(|(node_id, outcome)| (node_id.as_bytes().to_vec(), outcome_fields(outcome)))
        .collect();
    let mut fields: Vec<&[u8]> = Vec::new();
    fields.push(plan_id.as_bytes());
    for (node_id, outcome) in &owned {
        fields.push(node_id);
        for field in outcome {
            fields.push(field);
        }
    }
    Sha256::of(&preimage(ROLLUP_DOMAIN, &fields))
}

/// Append an optional UTF-8 string behind an unambiguous presence byte (`0`
/// for `None`, `1` followed by its bytes for `Some`), so `None` and `Some("")`
/// never collide.
fn push_opt_str(preimage: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => push_len_prefixed(preimage, &[0]),
        Some(text) => {
            push_len_prefixed(preimage, &[1]);
            push_len_prefixed(preimage, text.as_bytes());
        }
    }
}

/// Append every variant field of `gate`, each behind its 8-byte length.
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

/// Append every variant field of `kind`, each behind its 8-byte length.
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
///
/// The preimage starts with domain tag `spawn-dag-event-v1`, then `seq` as
/// 8 big-endian bytes, then `prev_digest` with an explicit presence byte (`0`
/// vs `1`), then the tag byte and every field of `kind`, each behind an
/// 8-byte big-endian length. Every `DagEventEnvelope` in a causal chain is
/// verified against this digest in `validate_event_chain`.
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
