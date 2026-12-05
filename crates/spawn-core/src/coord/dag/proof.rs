//! Pure digests of a coordination DAG: one node, one wave, one rollup.
//!
//! Each digest is SHA-256 of a length-prefixed preimage that starts with a
//! domain tag, so a node, a wave and a rollup can never collide, and neither
//! can two values that differ in a single field. Nothing here reads a file,
//! a clock, an environment variable or another spawn crate: callers hand in
//! the strings and digests they already hold.

use std::collections::BTreeMap;

use super::super::digest::Sha256;
use super::types::{DagEventKind, GateEvidence, NodeOutcome};
use crate::id::CommitId;

/// Domain tag of a node digest.
const NODE_DOMAIN: &[u8] = b"spawn-dag-node-v1";
/// Domain tag of a wave digest.
const WAVE_DOMAIN: &[u8] = b"spawn-dag-wave-v1";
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

/// Digest of one node: its identifier, the commit it produced, and the digest
/// of the gate that judged it.
///
/// The preimage is the domain tag `spawn-dag-node-v1` followed by `node_id`,
/// `head_commit` and `gate_digest`, each behind an 8-byte big-endian length.
/// The same three values always hash to the same digest.
pub fn compute_node_digest(node_id: &str, head_commit: &CommitId, gate_digest: &Sha256) -> Sha256 {
    let commit = head_commit.as_str().as_bytes();
    Sha256::of(&preimage(
        NODE_DOMAIN,
        &[node_id.as_bytes(), commit, gate_digest.as_bytes()],
    ))
}

/// Digest of one wave: the plan, the wave number, and each node's digest.
///
/// The preimage is the domain tag `spawn-dag-wave-v1`, then `plan_id`, then
/// `wave` as 4 big-endian bytes, then one pair per entry of `node_digests`.
/// A [`BTreeMap`] yields those pairs in key order, so the order the caller
/// inserted them never changes the digest.
pub fn compute_wave_digest(
    plan_id: &str,
    wave: u32,
    node_digests: &BTreeMap<String, Sha256>,
) -> Sha256 {
    let wave_bytes = wave.to_be_bytes();
    let mut fields: Vec<&[u8]> = Vec::with_capacity(2 + node_digests.len().saturating_mul(2));
    fields.push(plan_id.as_bytes());
    fields.push(&wave_bytes);
    let pairs: Vec<(Vec<u8>, [u8; 32])> = node_digests
        .iter()
        .map(|(node_id, digest)| (node_id.as_bytes().to_vec(), *digest.as_bytes()))
        .collect();
    for (node_id, digest) in &pairs {
        fields.push(node_id);
        fields.push(digest);
    }
    Sha256::of(&preimage(WAVE_DOMAIN, &fields))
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::str::FromStr;

    use super::super::super::digest::Sha256;
    use super::super::types::{DagEventKind, GateEvidence, NodeOutcome};
    use super::{
        compute_event_digest, compute_node_digest, compute_rollup_digest, compute_wave_digest,
    };
    use crate::id::CommitId;

    fn commit(raw: &str) -> CommitId {
        CommitId::new(raw).expect("commit")
    }

    fn digest(raw: &[u8]) -> Sha256 {
        Sha256::of(raw)
    }

    fn node(id: &str, head: &str, gate: &[u8]) -> Sha256 {
        compute_node_digest(id, &commit(head), &digest(gate))
    }

    #[test]
    fn node_digest_is_stable_and_every_field_moves_it() {
        let first = node("leaf", "abc", b"gate");
        assert_eq!(first, node("leaf", "abc", b"gate"), "pure");
        assert_ne!(first, node("root", "abc", b"gate"), "node id");
        assert_ne!(first, node("leaf", "abd", b"gate"), "commit");
        assert_ne!(first, node("leaf", "abc", b"gait"), "gate");
        assert_ne!(first, node("lea", "fabc", b"gate"), "no concatenation");
    }

    fn wave_of(entries: &[(&str, &[u8])]) -> Sha256 {
        let digests = entries
            .iter()
            .map(|(id, gate)| ((*id).to_owned(), digest(gate)))
            .collect::<BTreeMap<_, _>>();
        compute_wave_digest("plan", 1, &digests)
    }

    #[test]
    fn wave_digest_ignores_insertion_order_and_sees_every_field() {
        let forward = [("b", &b"one"[..]), ("a", &b"two"[..])];
        let backward = [("a", &b"two"[..]), ("b", &b"one"[..])];
        assert_eq!(wave_of(&forward), wave_of(&backward), "key order");

        let base = wave_of(&forward);
        assert_ne!(base, wave_of(&[("b", b"one"), ("a", b"too")]), "digest");
        let digests = [("a", digest(b"two")), ("b", digest(b"one"))]
            .into_iter()
            .map(|(id, digest)| (id.to_owned(), digest))
            .collect::<BTreeMap<_, _>>();
        assert_ne!(base, compute_wave_digest("plans", 1, &digests), "plan");
        assert_ne!(base, compute_wave_digest("plan", 2, &digests), "wave");
        assert_ne!(
            base,
            compute_wave_digest("plan", 1, &BTreeMap::new()),
            "entries"
        );
    }

    fn rollup(entries: &[(&str, NodeOutcome)]) -> Sha256 {
        let outcomes = entries
            .iter()
            .map(|(id, outcome)| ((*id).to_owned(), outcome.clone()))
            .collect::<BTreeMap<_, _>>();
        compute_rollup_digest("plan", &outcomes)
    }

    fn verified(attempts: u32, head: &str, gate: &[u8]) -> NodeOutcome {
        NodeOutcome::Verified {
            attempts,
            head_commit: commit(head),
            gate_digest: digest(gate),
        }
    }

    #[test]
    fn rollup_digest_ignores_insertion_order() {
        let forward = [
            ("b", NodeOutcome::Pending {}),
            ("a", verified(1, "abc", b"g")),
        ];
        let backward = [
            ("a", verified(1, "abc", b"g")),
            ("b", NodeOutcome::Pending {}),
        ];
        assert_eq!(rollup(&forward), rollup(&backward));
        let outcomes = [("a", verified(1, "abc", b"g"))]
            .into_iter()
            .map(|(id, outcome)| (id.to_owned(), outcome))
            .collect::<BTreeMap<_, _>>();
        assert_ne!(
            compute_rollup_digest("plan", &outcomes),
            compute_rollup_digest("other", &outcomes),
            "plan id"
        );
    }

    fn rejected(attempts: u32, reason: &str) -> NodeOutcome {
        NodeOutcome::GateRejected {
            attempts_used: attempts,
            diagnostic_digest: digest(b"diag"),
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn every_outcome_field_moves_the_rollup() {
        let pending = rollup(&[("n", NodeOutcome::Pending {})]);
        let running = NodeOutcome::Running {
            attempt: 1,
            worker: "w".to_owned(),
        };
        assert_ne!(pending, rollup(&[("n", running.clone())]), "status");
        let other_worker = NodeOutcome::Running {
            attempt: 1,
            worker: "v".to_owned(),
        };
        assert_ne!(rollup(&[("n", running)]), rollup(&[("n", other_worker)]));
        assert_ne!(
            rollup(&[("n", rejected(1, "lint"))]),
            rollup(&[("n", rejected(2, "lint"))])
        );
        assert_ne!(
            rollup(&[("n", verified(1, "abc", b"g"))]),
            rollup(&[("n", verified(1, "abd", b"g"))]),
            "commit"
        );
        let escalated = NodeOutcome::Escalated {
            attempts_used: 1,
            reason: "stuck".to_owned(),
        };
        let other = NodeOutcome::Escalated {
            attempts_used: 1,
            reason: "lost".to_owned(),
        };
        assert_ne!(rollup(&[("n", escalated)]), rollup(&[("n", other)]));
    }

    #[test]
    fn domain_tags_keep_the_three_digests_apart() {
        let node = node("plan", "abc", b"");
        let wave = compute_wave_digest("plan", 0, &BTreeMap::new());
        let rollup = compute_rollup_digest("plan", &BTreeMap::new());
        assert_ne!(node, wave);
        assert_ne!(wave, rollup);
        assert_ne!(rollup, node);

        let parsed = Sha256::from_str(&node.to_string()).expect("wire");
        assert_eq!(parsed, node, "a digest round-trips through its wire text");

        let event = compute_event_digest(
            1,
            None,
            &DagEventKind::StartNode {
                node_id: "plan".to_owned(),
                worker: "w".to_owned(),
            },
        );
        assert_ne!(event, node);
        assert_ne!(event, wave);
        assert_ne!(event, rollup);
    }

    #[test]
    fn every_event_field_moves_the_event_digest() {
        let base_kind = DagEventKind::RecordGate {
            node_id: "leaf".to_owned(),
            worker: "worker-1".to_owned(),
            head_commit: commit("abc"),
            touched_paths: vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
            gate: GateEvidence::FmtClippyTest {
                clippy_warnings: 0,
                tests_passed: 3,
                tests_failed: 0,
                diagnostic_digest: digest(b"diag"),
                reason: None,
            },
        };
        let base = compute_event_digest(2, Some(&digest(b"prev")), &base_kind);
        assert_eq!(
            base,
            compute_event_digest(2, Some(&digest(b"prev")), &base_kind),
            "deterministic"
        );
        assert_ne!(
            base,
            compute_event_digest(3, Some(&digest(b"prev")), &base_kind),
            "seq"
        );
        assert_ne!(base, compute_event_digest(2, None, &base_kind), "prev none");
        assert_ne!(
            base,
            compute_event_digest(2, Some(&digest(b"other")), &base_kind),
            "prev value"
        );

        let mut swapped_paths = base_kind.clone();
        if let DagEventKind::RecordGate { touched_paths, .. } = &mut swapped_paths {
            *touched_paths = vec!["src/a.rssrc/b.rs".to_owned()];
        }
        assert_ne!(
            base,
            compute_event_digest(2, Some(&digest(b"prev")), &swapped_paths),
            "no vector concatenation"
        );

        let mut empty_reason = base_kind.clone();
        if let DagEventKind::RecordGate {
            gate: GateEvidence::FmtClippyTest { reason, .. },
            ..
        } = &mut empty_reason
        {
            *reason = Some(String::new());
        }
        assert_ne!(
            base,
            compute_event_digest(2, Some(&digest(b"prev")), &empty_reason),
            "None vs Some(empty) reason"
        );

        assert_ne!(
            compute_event_digest(
                1,
                None,
                &DagEventKind::EscalateNode {
                    node_id: "n".to_owned(),
                    reason: "r".to_owned(),
                },
            ),
            compute_event_digest(
                1,
                None,
                &DagEventKind::StartNode {
                    node_id: "n".to_owned(),
                    worker: "r".to_owned(),
                },
            ),
            "variant tag separation"
        );
        assert_ne!(
            compute_event_digest(
                1,
                None,
                &DagEventKind::VerifyWave {
                    wave: 1,
                    node_ids: vec!["a".to_owned()],
                },
            ),
            compute_event_digest(
                1,
                None,
                &DagEventKind::FinalizeRollup {
                    expected_verified_count: 1,
                },
            ),
            "wave vs rollup tag separation"
        );
    }
}
