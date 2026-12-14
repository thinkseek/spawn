//! Fold a causal event chain onto one plan's in-memory ledger.

use std::collections::BTreeSet;

use super::super::digest::Sha256;
use super::lease_matrix::find_wave_lease_conflict;
use super::lifecycle::DagLedger;
use super::proof::{compute_event_digest, compute_rollup_digest};
use super::topology::validate_plan_topology;
use super::types::{DagError, DagEventEnvelope, DagEventKind, DagPlan, NodeOutcome, NodeSpec};

fn seq_gap(seq: u64) -> DagError {
    DagError::BrokenChain {
        reason: format!("sequence {seq} does not follow the chain"),
    }
}

fn digest_break(seq: u64) -> DagError {
    DagError::BrokenChain {
        reason: format!("digest at sequence {seq} does not name the previous envelope"),
    }
}

fn invalid(what: &'static str, reason: &str) -> DagError {
    DagError::InvalidInput {
        what,
        reason: reason.to_owned(),
    }
}

/// Whether `events` is one unbroken chain.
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

#[derive(Default)]
struct WaveReplayState {
    last_wave: Option<u32>,
    verified_nodes: BTreeSet<String>,
}

/// Replay `events` onto a fresh ledger of `plan`.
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
