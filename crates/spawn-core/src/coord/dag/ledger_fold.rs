//! Fold a causal event chain onto one plan's in-memory ledger.
//!
//! A chain is a sequence of [`DagEventEnvelope`]s whose positions count from 1
//! and whose digests name the envelope before them. Folding replays that
//! sequence onto a [`DagLedger`]: each event is applied in order, and the first
//! refusal stops the fold. Nothing here reads a file, a clock, an environment
//! variable or another spawn crate.

use std::collections::BTreeSet;

use super::super::digest::Sha256;
use super::lease_matrix::find_wave_lease_conflict;
use super::lifecycle::DagLedger;
use super::proof::{compute_event_digest, compute_rollup_digest};
use super::topology::validate_plan_topology;
use super::types::{DagError, DagEventEnvelope, DagEventKind, DagPlan, NodeOutcome, NodeSpec};

/// Why `seq` does not follow the chain: it must count from 1, one at a time.
fn seq_gap(seq: u64) -> DagError {
    DagError::BrokenChain {
        reason: format!("sequence {seq} does not follow the chain"),
    }
}

/// Why the digest at `seq` does not name the envelope before it.
fn digest_break(seq: u64) -> DagError {
    DagError::BrokenChain {
        reason: format!("digest at sequence {seq} does not name the previous envelope"),
    }
}

/// An [`DagError::InvalidInput`] naming `what` and `reason`.
fn invalid(what: &'static str, reason: &str) -> DagError {
    DagError::InvalidInput {
        what,
        reason: reason.to_owned(),
    }
}

/// Whether `events` is one unbroken chain.
///
/// The first envelope is sequence 1 and carries no previous digest. Every
/// later envelope is one past the sequence before it, its `prev_digest`
/// matches the previous envelope's `event_digest`, and every envelope's own
/// `event_digest` equals [`compute_event_digest`] over `(seq, prev_digest, kind)`.
///
/// # Errors
///
/// [`DagError::InvalidInput`] when `events` is empty.
/// [`DagError::BrokenChain`] when a sequence skips or repeats, when the first
/// envelope names a previous digest, when a later digest does not name the
/// envelope before it, or when an envelope's `event_digest` does not match its payload.
pub fn validate_event_chain(events: &[DagEventEnvelope]) -> Result<(), DagError> {
    let Some(first) = events.first() else {
        return Err(invalid("events", "must not be empty"));
    };
    if first.seq != 1 {
        return Err(seq_gap(first.seq));
    }
    if first.prev_digest.is_some() {
        return Err(digest_break(first.seq));
    }
    check_event_digest(first)?;
    for pair in events.windows(2) {
        check_link(&pair[0], &pair[1])?;
    }
    Ok(())
}

/// [`DagError::BrokenChain`] unless `envelope.event_digest` commits to its payload.
fn check_event_digest(envelope: &DagEventEnvelope) -> Result<(), DagError> {
    let expected =
        compute_event_digest(envelope.seq, envelope.prev_digest.as_ref(), &envelope.kind);
    if envelope.event_digest != expected {
        return Err(DagError::BrokenChain {
            reason: format!(
                "event digest at sequence {} does not match envelope payload",
                envelope.seq
            ),
        });
    }
    Ok(())
}

/// [`DagError::BrokenChain`] unless `next` is one past `prev`, names it, and commits to itself.
fn check_link(prev: &DagEventEnvelope, next: &DagEventEnvelope) -> Result<(), DagError> {
    if next.seq != prev.seq + 1 {
        return Err(seq_gap(next.seq));
    }
    if next.prev_digest.as_ref() != Some(&prev.event_digest) {
        return Err(digest_break(next.seq));
    }
    check_event_digest(next)?;
    Ok(())
}

/// A chain folded onto its plan: the ledger, how far the fold got, the digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldSummary {
    /// The ledger after every event of the chain was applied.
    pub ledger: DagLedger,
    /// How many envelopes the fold applied.
    pub processed_events: usize,
    /// Digest of the plan and the outcomes the fold recorded.
    pub rollup_digest: Sha256,
}

/// Incremental wave verification state tracked across [`DagEventKind::VerifyWave`]
/// and checked in [`DagEventKind::FinalizeRollup`].
#[derive(Default)]
struct WaveReplayState {
    last_wave: Option<u32>,
    verified_nodes: BTreeSet<String>,
}

/// Replay `events` onto a fresh ledger of `plan`.
///
/// The chain is checked first, then the plan's topology. Each event is applied
/// in order and the first refusal stops the fold. Wave events must advance
/// strictly monotonically, verify each node at most once with non-conflicting
/// leases, and collectively verify all plan nodes before `FinalizeRollup`.
///
/// # Errors
///
/// [`DagError::BrokenChain`] when the chain skips, repeats or misnames a
/// digest. [`DagError::InvalidInput`] when the chain is empty, a wave names
/// no nodes or one node twice, wave numbers fail to increase strictly, or a
/// node repeats across waves. Whatever [`validate_plan_topology`] and the
/// ledger refuse, plus [`DagError::UnknownNode`], [`DagError::LeaseConflict`],
/// [`DagError::GateNotVerified`], [`DagError::IncompleteRollup`] and
/// [`DagError::RollupMismatch`] from the wave and rollup events.
pub fn fold_dag_events(
    plan: DagPlan,
    events: &[DagEventEnvelope],
) -> Result<FoldSummary, DagError> {
    validate_event_chain(events)?;
    validate_plan_topology(&plan)?;
    let mut ledger = DagLedger::new(plan);
    let mut waves = WaveReplayState::default();
    for envelope in events {
        apply_event(&mut ledger, &mut waves, &envelope.kind)?;
    }
    let rollup_digest = compute_rollup_digest(&ledger.plan().plan_id, ledger.outcomes());
    Ok(FoldSummary {
        ledger,
        processed_events: events.len(),
        rollup_digest,
    })
}

/// Apply one event, or the refusal it earns.
fn apply_event(
    ledger: &mut DagLedger,
    waves: &mut WaveReplayState,
    kind: &DagEventKind,
) -> Result<(), DagError> {
    match kind {
        DagEventKind::StartNode { node_id, worker } => ledger.start_node(node_id, worker),
        DagEventKind::RecordGate {
            node_id,
            worker,
            head_commit,
            touched_paths,
            gate,
        } => ledger.record_gate(node_id, worker, head_commit, touched_paths, gate),
        DagEventKind::EscalateNode { node_id, reason } => ledger.escalate_node(node_id, reason),
        DagEventKind::VerifyWave { wave, node_ids } => verify_wave(ledger, waves, *wave, node_ids),
        DagEventKind::FinalizeRollup {
            expected_verified_count,
        } => finalize_rollup(ledger, waves, *expected_verified_count),
    }
}

/// The plan's nodes named by `node_ids`, in that order.
///
/// Every id must name a node, and no id may repeat.
fn wave_specs<'a>(
    ledger: &'a DagLedger,
    node_ids: &[String],
) -> Result<Vec<&'a NodeSpec>, DagError> {
    if node_ids.is_empty() {
        return Err(invalid("node_ids", "a wave names no nodes"));
    }
    let mut seen = BTreeSet::new();
    let mut specs = Vec::new();
    for node_id in node_ids {
        if !seen.insert(node_id.as_str()) {
            return Err(invalid("node_ids", "a wave names one node twice"));
        }
        let spec = ledger
            .plan()
            .nodes
            .iter()
            .find(|node| node.id == *node_id)
            .ok_or_else(|| DagError::UnknownNode {
                node_id: node_id.clone(),
            })?;
        specs.push(spec);
    }
    Ok(specs)
}

/// Whether `wave` advances strictly monotonically, `node_ids` are disjoint from
/// earlier waves, all nodes are verified, and none of their leases collide.
fn verify_wave(
    ledger: &DagLedger,
    waves: &mut WaveReplayState,
    wave: u32,
    node_ids: &[String],
) -> Result<(), DagError> {
    if let Some(prev) = waves.last_wave
        && wave <= prev
    {
        return Err(invalid(
            "wave",
            &format!("wave {wave} must exceed previous wave {prev}"),
        ));
    }
    let specs = wave_specs(ledger, node_ids)?;
    for node_id in node_ids {
        if waves.verified_nodes.contains(node_id) {
            return Err(invalid(
                "node_ids",
                &format!("node {node_id} already verified in an earlier wave"),
            ));
        }
    }
    if let Some((left, right)) = find_wave_lease_conflict(&specs)? {
        return Err(DagError::LeaseConflict { left, right });
    }
    for node_id in node_ids {
        if !matches!(ledger.outcome(node_id), Some(NodeOutcome::Verified { .. })) {
            return Err(DagError::GateNotVerified {
                node_id: node_id.clone(),
            });
        }
    }
    waves.last_wave = Some(wave);
    waves.verified_nodes.extend(node_ids.iter().cloned());
    Ok(())
}

/// Close the rollup when every node verified and every node appeared in a `VerifyWave`.
fn finalize_rollup(
    ledger: &DagLedger,
    waves: &WaveReplayState,
    expected_verified_count: u32,
) -> Result<(), DagError> {
    let node_count = ledger.plan().nodes.len();
    let verified = ledger.verified_count();
    if verified != node_count {
        return Err(DagError::IncompleteRollup {
            verified,
            expected: node_count,
        });
    }
    if waves.verified_nodes.len() != node_count {
        return Err(DagError::IncompleteRollup {
            verified: waves.verified_nodes.len(),
            expected: node_count,
        });
    }
    let actual = u32::try_from(node_count).unwrap_or(u32::MAX);
    if actual != expected_verified_count {
        return Err(DagError::RollupMismatch {
            expected: expected_verified_count,
            actual,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::digest::Sha256;
    use super::super::super::lease::LeaseMode;
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagError, DagEventEnvelope, DagEventKind, DagLeaseKind,
        DagLeaseSpec, DagPlan, GateEvidence, NodeKind, NodeOutcome, NodeSpec,
    };
    use super::{fold_dag_events, validate_event_chain};
    use crate::id::CommitId;

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn commit(raw: &str) -> CommitId {
        CommitId::new(raw).expect("commit")
    }

    fn digest(bytes: &[u8]) -> Sha256 {
        Sha256::of(bytes)
    }

    fn lease(path: &str, mode: LeaseMode) -> DagLeaseSpec {
        DagLeaseSpec {
            path: path.to_owned(),
            kind: DagLeaseKind::Dir,
            mode,
        }
    }

    fn node(id: &str, parent: Option<&str>, layer: u32, leases: Vec<DagLeaseSpec>) -> NodeSpec {
        let kind = if parent.is_none() {
            NodeKind::ContractRoot
        } else {
            NodeKind::LeafUnit
        };
        NodeSpec {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            layer,
            kind,
            depends_on: Vec::new(),
            leases,
            base_commit: commit(BASE),
        }
    }

    fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: commit(BASE),
            budget: DagBudget {
                max_depth: 7,
                max_fanout: 64,
                max_nodes: 256,
                max_rework: 8,
            },
            nodes,
        }
    }

    fn two_node_plan() -> DagPlan {
        plan(vec![
            node("root", None, 0, vec![lease("root", LeaseMode::Exclusive)]),
            node(
                "leaf",
                Some("root"),
                1,
                vec![lease("leaf", LeaseMode::Exclusive)],
            ),
        ])
    }

    fn passed() -> GateEvidence {
        GateEvidence::BoundaryGuard {
            violations: 0,
            diagnostic_digest: digest(b"gate"),
            reason: None,
        }
    }

    fn envelope(seq: u64, prev: Option<Sha256>, kind: DagEventKind) -> DagEventEnvelope {
        DagEventEnvelope::sealed(seq, prev, kind)
    }

    fn chain(kinds: Vec<DagEventKind>) -> Vec<DagEventEnvelope> {
        let mut events = Vec::new();
        for (index, kind) in kinds.into_iter().enumerate() {
            let seq = u64::try_from(index).unwrap_or(u64::MAX) + 1;
            let prev = events
                .last()
                .map(|event: &DagEventEnvelope| event.event_digest);
            events.push(envelope(seq, prev, kind));
        }
        events
    }

    fn start(node_id: &str) -> DagEventKind {
        DagEventKind::StartNode {
            node_id: node_id.to_owned(),
            worker: "worker".to_owned(),
        }
    }

    fn record(node_id: &str, head: &str, path: &str) -> DagEventKind {
        DagEventKind::RecordGate {
            node_id: node_id.to_owned(),
            worker: "worker".to_owned(),
            head_commit: commit(head),
            touched_paths: vec![format!("{path}/a.rs")],
            gate: passed(),
        }
    }

    fn happy_chain() -> Vec<DagEventEnvelope> {
        chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            start("leaf"),
            record("leaf", "leaf-head", "leaf"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_owned(), "leaf".to_owned()],
            },
            DagEventKind::FinalizeRollup {
                expected_verified_count: 2,
            },
        ])
    }

    #[test]
    fn a_well_formed_chain_folds_to_a_verified_rollup() {
        let summary = fold_dag_events(two_node_plan(), &happy_chain()).expect("fold");
        assert_eq!(summary.processed_events, 6);
        assert_eq!(summary.ledger.verified_count(), 2);
        assert!(matches!(
            summary.ledger.outcome("leaf"),
            Some(NodeOutcome::Verified { .. })
        ));
        let again = fold_dag_events(two_node_plan(), &happy_chain()).expect("repeat");
        assert_eq!(summary.rollup_digest, again.rollup_digest);
    }

    #[test]
    fn a_sequence_gap_breaks_the_chain() {
        let mut events = happy_chain();
        events[2].seq = 4;
        let error = validate_event_chain(&events).expect_err("gap");
        assert!(matches!(error, DagError::BrokenChain { .. }));
        assert_eq!(error.wire_code(), "broken_chain");
    }

    #[test]
    fn a_tampered_prev_digest_breaks_the_chain() {
        let mut events = happy_chain();
        events[1].prev_digest = Some(digest(b"tampered"));
        let error = fold_dag_events(two_node_plan(), &events).expect_err("tamper");
        assert!(matches!(error, DagError::BrokenChain { .. }));
    }

    #[test]
    fn an_empty_chain_is_refused() {
        let error = validate_event_chain(&[]).expect_err("empty");
        assert!(matches!(
            error,
            DagError::InvalidInput { what, .. } if what == "events"
        ));
    }

    #[test]
    fn a_wave_of_colliding_leases_is_refused() {
        let shared = plan(vec![
            node("root", None, 0, vec![lease("shared", LeaseMode::Exclusive)]),
            node(
                "leaf",
                Some("root"),
                1,
                vec![lease("shared", LeaseMode::Exclusive)],
            ),
        ]);
        let events = chain(vec![
            start("root"),
            record("root", "root-head", "shared"),
            start("leaf"),
            record("leaf", "leaf-head", "shared"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_owned(), "leaf".to_owned()],
            },
        ]);
        let error = fold_dag_events(shared, &events).expect_err("conflict");
        assert!(matches!(error, DagError::LeaseConflict { .. }), "{error:?}");
    }

    #[test]
    fn a_wave_naming_an_unverified_node_is_refused() {
        let events = chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            DagEventKind::VerifyWave {
                wave: 0,
                node_ids: vec!["leaf".to_owned()],
            },
        ]);
        let error = fold_dag_events(two_node_plan(), &events).expect_err("unverified");
        assert!(matches!(
            error,
            DagError::GateNotVerified { ref node_id } if node_id == "leaf"
        ));
    }

    #[test]
    fn a_rollup_before_every_node_verified_is_incomplete() {
        let events = chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            DagEventKind::FinalizeRollup {
                expected_verified_count: 2,
            },
        ]);
        let error = fold_dag_events(two_node_plan(), &events).expect_err("incomplete");
        assert!(matches!(
            error,
            DagError::IncompleteRollup {
                verified: 1,
                expected: 2
            }
        ));
    }

    #[test]
    fn a_rollup_count_other_than_the_plan_is_a_mismatch() {
        let events = chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            start("leaf"),
            record("leaf", "leaf-head", "leaf"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_owned(), "leaf".to_owned()],
            },
            DagEventKind::FinalizeRollup {
                expected_verified_count: 9,
            },
        ]);
        let error = fold_dag_events(two_node_plan(), &events).expect_err("mismatch");
        assert!(matches!(
            error,
            DagError::RollupMismatch {
                expected: 9,
                actual: 2
            }
        ));
    }

    #[test]
    fn a_tampered_payload_without_recomputed_digest_breaks_the_chain() {
        let mut events = happy_chain();
        events[0].kind = start("leaf");
        let error = validate_event_chain(&events).expect_err("tampered payload");
        assert!(matches!(error, DagError::BrokenChain { .. }), "{error:?}");

        let mut mid = happy_chain();
        mid[2].event_digest = digest(b"forged-event-digest");
        mid[3].prev_digest = Some(mid[2].event_digest);
        let forged = fold_dag_events(two_node_plan(), &mid).expect_err("forged digest");
        assert!(matches!(forged, DagError::BrokenChain { .. }), "{forged:?}");
    }

    #[test]
    fn non_monotonic_wave_and_repeated_node_across_waves_are_refused() {
        let non_monotonic = chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            start("leaf"),
            record("leaf", "leaf-head", "leaf"),
            DagEventKind::VerifyWave {
                wave: 2,
                node_ids: vec!["root".to_owned()],
            },
            DagEventKind::VerifyWave {
                wave: 2,
                node_ids: vec!["leaf".to_owned()],
            },
        ]);
        let wave_err = fold_dag_events(two_node_plan(), &non_monotonic)
            .expect_err("equal wave number must be refused");
        assert!(
            matches!(wave_err, DagError::InvalidInput { what: "wave", .. }),
            "{wave_err:?}"
        );

        let decreasing = chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            start("leaf"),
            record("leaf", "leaf-head", "leaf"),
            DagEventKind::VerifyWave {
                wave: 2,
                node_ids: vec!["root".to_owned()],
            },
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["leaf".to_owned()],
            },
        ]);
        let dec_err = fold_dag_events(two_node_plan(), &decreasing)
            .expect_err("decreasing wave number must be refused");
        assert!(
            matches!(dec_err, DagError::InvalidInput { what: "wave", .. }),
            "{dec_err:?}"
        );

        let repeated_node = chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            start("leaf"),
            record("leaf", "leaf-head", "leaf"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_owned()],
            },
            DagEventKind::VerifyWave {
                wave: 2,
                node_ids: vec!["root".to_owned(), "leaf".to_owned()],
            },
        ]);
        let rep_err = fold_dag_events(two_node_plan(), &repeated_node)
            .expect_err("node appearing in two waves must be refused");
        assert!(
            matches!(
                rep_err,
                DagError::InvalidInput {
                    what: "node_ids",
                    ..
                }
            ),
            "{rep_err:?}"
        );
    }

    #[test]
    fn finalize_rollup_without_covering_every_node_in_waves_is_refused() {
        let missing_wave = chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            start("leaf"),
            record("leaf", "leaf-head", "leaf"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_owned()],
            },
            DagEventKind::FinalizeRollup {
                expected_verified_count: 2,
            },
        ]);
        let err = fold_dag_events(two_node_plan(), &missing_wave)
            .expect_err("rollup without 100% wave coverage must fail");
        assert!(
            matches!(
                err,
                DagError::IncompleteRollup {
                    verified: 1,
                    expected: 2
                }
            ),
            "{err:?}"
        );
    }
}
