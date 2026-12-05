//! Large-scale stress and determinism of a coordination DAG.
//!
//! Two plans, 64 nodes (`1 -> 4 -> 16 -> 43`) and 33 nodes (`1 -> 4 -> 12 -> 16`),
//! each with an exclusive non-overlapping file lease. Topology, wave packing and
//! the critical path must agree, and a complete causal fold must close the same
//! rollup whether the plan lists its nodes forward or reversed.

use std::collections::BTreeMap;

use crate::coord::dag::*;
use crate::coord::{LeaseMode, Sha256};
use crate::id::CommitId;

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WORKER: &str = "stress-worker";

/// Layer widths of the 64-node plan: one root, then 4, 16 and 43.
const WIDE_WIDTHS: [usize; 4] = [1, 4, 16, 43];

/// Layer widths of the 33-node plan: one root, then 4, 12 and 16.
const NARROW_WIDTHS: [usize; 4] = [1, 4, 12, 16];

/// Caps both stress plans declare. Depth 4 covers layers 0 through 3.
fn stress_budget(max_nodes: usize) -> DagBudget {
    DagBudget {
        max_depth: 4,
        max_fanout: 16,
        max_nodes,
        max_rework: 2,
    }
}

fn commit(raw: &str) -> CommitId {
    CommitId::new(raw).expect("commit")
}

/// `index` as a decimal, without a `usize` to `u32` cast.
fn decimal(index: usize) -> String {
    u32::try_from(index)
        .expect("node index fits u32")
        .to_string()
}

/// A passing boundary gate whose digest names `node_id`.
fn passed_gate(node_id: &str) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations: 0,
        diagnostic_digest: Sha256::of(node_id.as_bytes()),
        reason: None,
    }
}

/// One node: layer `layer`, hung from `parent`, holding `crates/mod_{index}.rs`.
fn stress_node(index: usize, parent: Option<&str>, layer: u32) -> NodeSpec {
    let id = format!("n{}", decimal(index));
    let kind = if parent.is_none() {
        NodeKind::ContractRoot
    } else if layer == 1 {
        NodeKind::DomainCore
    } else if layer == 3 {
        NodeKind::GateCheck
    } else {
        NodeKind::LeafUnit
    };
    NodeSpec {
        id,
        parent: parent.map(str::to_owned),
        layer,
        kind,
        depends_on: Vec::new(),
        leases: vec![DagLeaseSpec {
            path: format!("crates/mod_{}.rs", decimal(index)),
            kind: DagLeaseKind::File,
            mode: LeaseMode::Exclusive,
        }],
        base_commit: commit(BASE),
    }
}

/// Nodes of `widths`, each child hung from one parent of the layer above.
///
/// Children of one parent stay inside `max_fanout`. Node ids follow layer order,
/// so the first node of a layer is `n{offset}`.
fn layered_nodes(widths: &[usize]) -> Vec<NodeSpec> {
    let mut nodes = Vec::new();
    let mut offset = 0usize;
    for (layer, width) in widths.iter().copied().enumerate() {
        let layer_no = u32::try_from(layer).expect("layer fits u32");
        let parent_offset = offset.saturating_sub(widths[layer.saturating_sub(1)]);
        let parent_width = if layer == 0 { 1 } else { widths[layer - 1] };
        for slot in 0..width {
            let parent = (layer > 0).then(|| {
                let parent_slot = slot % parent_width;
                format!("n{}", decimal(parent_offset + parent_slot))
            });
            nodes.push(stress_node(offset + slot, parent.as_deref(), layer_no));
        }
        offset += width;
    }
    nodes
}

fn stress_plan(plan_id: &str, widths: &[usize]) -> DagPlan {
    let nodes = layered_nodes(widths);
    DagPlan {
        schema_version: DAG_SCHEMA_VERSION.to_owned(),
        plan_id: plan_id.to_owned(),
        root_base: commit(BASE),
        budget: stress_budget(nodes.len()),
        nodes,
    }
}

/// One envelope. `seq` counts from 1 and `prev` names the envelope before it.
fn envelope(seq: u64, prev: Option<Sha256>, kind: DagEventKind) -> DagEventEnvelope {
    DagEventEnvelope {
        seq,
        prev_digest: prev,
        event_digest: Sha256::of(seq.to_string().as_bytes()),
        kind,
    }
}

/// `kinds` chained into one causal log, positions counting from 1.
fn chain(kinds: Vec<DagEventKind>) -> Vec<DagEventEnvelope> {
    let mut events = Vec::new();
    for (index, kind) in kinds.into_iter().enumerate() {
        let seq = u64::try_from(index).expect("event index fits u64") + 1;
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
        worker: WORKER.to_owned(),
    }
}

/// A passing gate for `node_id`, touching only that node's leased file.
fn record(node_id: &str) -> DagEventKind {
    let index = node_id
        .strip_prefix('n')
        .expect("stress node ids start with n");
    DagEventKind::RecordGate {
        node_id: node_id.to_owned(),
        worker: WORKER.to_owned(),
        head_commit: commit(&format!("head-{node_id}")),
        touched_paths: vec![format!("crates/mod_{index}.rs")],
        gate: passed_gate(node_id),
    }
}

/// Start and verify every node of each wave, then verify the wave itself.
fn wave_events(waves: &[PlannedWave]) -> Vec<DagEventKind> {
    let mut kinds = Vec::new();
    for wave in waves {
        for node_id in &wave.nodes {
            kinds.push(start(node_id));
            kinds.push(record(node_id));
        }
        kinds.push(DagEventKind::VerifyWave {
            wave: wave.wave,
            node_ids: wave.nodes.clone(),
        });
    }
    kinds
}

/// The complete causal log: every node started and gated, every wave verified,
/// then the rollup closed on `expected`.
fn complete_log(waves: &[PlannedWave], expected: u32) -> Vec<DagEventEnvelope> {
    let mut kinds = wave_events(waves);
    kinds.push(DagEventKind::FinalizeRollup {
        expected_verified_count: expected,
    });
    chain(kinds)
}

/// How many nodes each wave holds, in wave order.
fn wave_widths(schedule: &WaveSchedule) -> Vec<usize> {
    schedule.waves.iter().map(|wave| wave.nodes.len()).collect()
}

/// Node ids grouped by declared layer, each group in ascending id order.
fn nodes_by_layer(plan: &DagPlan) -> BTreeMap<u32, Vec<String>> {
    let mut by_layer: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for node in &plan.nodes {
        by_layer
            .entry(node.layer)
            .or_default()
            .push(node.id.clone());
    }
    for ids in by_layer.values_mut() {
        ids.sort();
    }
    by_layer
}

/// The schedule packs one wave per layer, nodes of that layer in id order.
fn assert_layer_waves(plan: &DagPlan, schedule: &WaveSchedule) {
    let by_layer = nodes_by_layer(plan);
    assert_eq!(schedule.wave_count, by_layer.len());
    for (index, wave) in schedule.waves.iter().enumerate() {
        let layer = u32::try_from(index).expect("wave index fits u32");
        assert_eq!(wave.wave, layer);
        let expected = match by_layer.get(&layer) {
            Some(ids) => ids.as_slice(),
            None => &[],
        };
        assert_eq!(wave.nodes, expected);
    }
}

/// Topology, waves and the critical path of one stress plan agree.
fn assert_schedule(plan: &DagPlan, widths: &[usize]) {
    let order = validate_plan_topology(plan).expect("topology");
    assert_eq!(order.len(), plan.nodes.len());
    let schedule = plan_waves(plan).expect("waves");
    assert_eq!(schedule.node_count, plan.nodes.len());
    assert_eq!(schedule.wave_count, widths.len());
    assert_eq!(schedule.critical_path_len, widths.len());
    assert_eq!(wave_widths(&schedule), widths);
    let widest = widths.iter().copied().max().unwrap_or(0);
    assert_eq!(schedule.max_wave_width, widest);
    assert_layer_waves(plan, &schedule);
    let report = analyze_critical_path(plan).expect("critical path");
    assert_eq!(report.critical_path_len, widths.len());
    let deepest = u32::try_from(widths.len() - 1).expect("depth fits u32");
    assert_eq!(report.max_layer, deepest);
    assert_eq!(report.bottleneck_path.len(), widths.len());
    for (layer, width) in widths.iter().copied().enumerate() {
        let layer_no = u32::try_from(layer).expect("layer fits u32");
        assert_eq!(report.layer_widths.get(&layer_no).copied(), Some(width));
    }
}

/// A complete fold verifies every node, and the reversed plan closes the same
/// rollup and the same waves.
fn assert_deterministic_fold(plan: &DagPlan, expected: u32) {
    let schedule = plan_waves(plan).expect("waves");
    let events = complete_log(&schedule.waves, expected);
    let summary = fold_dag_events(plan.clone(), &events).expect("fold");
    let node_count = plan.nodes.len();
    // Two events per node, one verify per wave, and the closing rollup.
    let expected_events = node_count * 2 + schedule.wave_count + 1;
    assert_eq!(summary.processed_events, expected_events);
    assert_eq!(summary.ledger.verified_count(), node_count);
    let attestation = verify_dag_rollup(&summary.ledger, expected).expect("rollup");
    assert_eq!(attestation.verified_nodes, node_count);
    assert_eq!(attestation.rollup_digest, summary.rollup_digest);

    let mut reversed = plan.clone();
    reversed.nodes.reverse();
    let reversed_schedule = plan_waves(&reversed).expect("reversed waves");
    assert_eq!(reversed_schedule.waves, schedule.waves);
    let reversed_events = complete_log(&reversed_schedule.waves, expected);
    let reversed_summary = fold_dag_events(reversed, &reversed_events).expect("reversed fold");
    assert_eq!(reversed_summary.rollup_digest, summary.rollup_digest);
    assert_eq!(reversed_summary.ledger.verified_count(), node_count);
}

#[test]
fn a_64_node_plan_packs_four_waves_and_folds_deterministically() {
    let plan = stress_plan("stress-64", &WIDE_WIDTHS);
    assert_eq!(plan.nodes.len(), 64);
    assert_schedule(&plan, &WIDE_WIDTHS);
    assert_deterministic_fold(&plan, 64);
}

#[test]
fn a_33_node_plan_packs_four_waves_and_folds_deterministically() {
    let plan = stress_plan("stress-33", &NARROW_WIDTHS);
    assert_eq!(plan.nodes.len(), 33);
    assert_schedule(&plan, &NARROW_WIDTHS);
    assert_deterministic_fold(&plan, 33);
}
