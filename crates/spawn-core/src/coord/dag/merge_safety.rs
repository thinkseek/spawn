//! Pure check that one wave of a coordination DAG may merge.
//!
//! A wave merges only when every named node is in the plan, no two of their
//! leases collide, and every node already holds a verified gate. The
//! certificate records those nodes in digest order and the wave digest that
//! follows from them. Nothing here reads a file, a clock, an environment
//! variable or another spawn crate: the ledger already holds the facts.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::super::digest::Sha256;
use super::lease_matrix::find_wave_lease_conflict;
use super::lifecycle::DagLedger;
use super::proof::{compute_node_digest, compute_wave_digest};
use super::types::{DagError, NodeOutcome, NodeSpec};

/// Proof that one wave's nodes are verified and free of lease collisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaveMergeCertificate {
    /// Wave number the caller asked to merge.
    pub wave: u32,
    /// Node identifiers, in the order their digests were folded.
    pub ordered_nodes: Vec<String>,
    /// Digest of the plan, the wave, and every verified node.
    pub wave_digest: Sha256,
}

/// Whether `node_ids` may merge as wave `wave` of `ledger`.
///
/// Refuses an empty or repeated id list, an id the plan does not hold, a
/// lease collision inside the wave, and any node that is not
/// [`NodeOutcome::Verified`]. On success the certificate's `ordered_nodes`
/// are the ids sorted, which is the order [`compute_wave_digest`] folds.
pub fn verify_wave_merge_safe(
    ledger: &DagLedger,
    wave: u32,
    node_ids: &[String],
) -> Result<WaveMergeCertificate, DagError> {
    let specs = resolve_wave_nodes(ledger, node_ids)?;
    if let Some((left, right)) = find_wave_lease_conflict(&specs)? {
        return Err(DagError::LeaseConflict { left, right });
    }
    let digests = verified_node_digests(ledger, &specs)?;
    let ordered_nodes = digests.keys().cloned().collect();
    let wave_digest = compute_wave_digest(&ledger.plan().plan_id, wave, &digests);
    Ok(WaveMergeCertificate {
        wave,
        ordered_nodes,
        wave_digest,
    })
}

/// Plan nodes for `node_ids`, in the caller's order.
///
/// An empty list or a repeated id is [`DagError::InvalidInput`]. An id the
/// plan does not hold is [`DagError::UnknownNode`].
fn resolve_wave_nodes<'a>(
    ledger: &'a DagLedger,
    node_ids: &[String],
) -> Result<Vec<&'a NodeSpec>, DagError> {
    if node_ids.is_empty() {
        return Err(DagError::InvalidInput {
            what: "wave nodes",
            reason: "a wave names no nodes".to_owned(),
        });
    }
    let mut seen = BTreeSet::new();
    let mut specs = Vec::with_capacity(node_ids.len());
    for id in node_ids {
        if !seen.insert(id.as_str()) {
            return Err(DagError::InvalidInput {
                what: "wave nodes",
                reason: format!("node {id} is listed twice"),
            });
        }
        let spec = ledger
            .plan()
            .nodes
            .iter()
            .find(|node| node.id == *id)
            .ok_or_else(|| DagError::UnknownNode {
                node_id: id.clone(),
            })?;
        specs.push(spec);
    }
    Ok(specs)
}

/// One digest per verified node, keyed by id.
///
/// A node with no [`NodeOutcome::Verified`] record is
/// [`DagError::GateNotVerified`].
fn verified_node_digests(
    ledger: &DagLedger,
    specs: &[&NodeSpec],
) -> Result<BTreeMap<String, Sha256>, DagError> {
    let mut digests = BTreeMap::new();
    for node in specs {
        let NodeOutcome::Verified {
            head_commit,
            gate_digest,
            ..
        } = verified_outcome(ledger, &node.id)?
        else {
            return Err(DagError::GateNotVerified {
                node_id: node.id.clone(),
            });
        };
        let digest = compute_node_digest(&node.id, head_commit, gate_digest);
        digests.insert(node.id.clone(), digest);
    }
    Ok(digests)
}

/// The verified outcome of `node_id`, or [`DagError::GateNotVerified`].
fn verified_outcome<'a>(ledger: &'a DagLedger, node_id: &str) -> Result<&'a NodeOutcome, DagError> {
    match ledger.outcome(node_id) {
        Some(outcome @ NodeOutcome::Verified { .. }) => Ok(outcome),
        Some(_) | None => Err(DagError::GateNotVerified {
            node_id: node_id.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::digest::Sha256;
    use super::super::super::lease::LeaseMode;
    use super::super::lifecycle::DagLedger;
    use super::super::proof::{compute_node_digest, compute_wave_digest};
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagPlan, GateEvidence,
        NodeKind, NodeSpec,
    };
    use super::verify_wave_merge_safe;
    use crate::id::CommitId;

    fn commit(raw: &str) -> CommitId {
        CommitId::new(raw).expect("commit")
    }

    fn lease(path: &str, kind: DagLeaseKind, mode: LeaseMode) -> DagLeaseSpec {
        DagLeaseSpec {
            path: path.to_owned(),
            kind,
            mode,
        }
    }

    fn node_on(id: &str, path: &str) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            parent: None,
            layer: 1,
            kind: NodeKind::LeafUnit,
            depends_on: Vec::new(),
            leases: vec![lease(path, DagLeaseKind::File, LeaseMode::Exclusive)],
            base_commit: commit("base"),
        }
    }

    fn node(id: &str) -> NodeSpec {
        node_on(id, &format!("src/{id}.rs"))
    }

    fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan".to_owned(),
            root_base: commit("base"),
            budget: DagBudget {
                max_depth: 3,
                max_fanout: 4,
                max_nodes: 8,
                max_rework: 2,
            },
            nodes,
        }
    }

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn gate(node_id: &str) -> GateEvidence {
        GateEvidence::BoundaryGuard {
            violations: 0,
            diagnostic_digest: Sha256::of(node_id.as_bytes()),
            reason: None,
        }
    }

    fn expected_digests(names: &[&str]) -> std::collections::BTreeMap<String, Sha256> {
        names
            .iter()
            .map(|id| {
                let digest = compute_node_digest(
                    id,
                    &commit(&format!("head-{id}")),
                    &Sha256::of(id.as_bytes()),
                );
                ((*id).to_owned(), digest)
            })
            .collect()
    }

    fn verified(ledger: &mut DagLedger, node_id: &str, head: &str) {
        ledger.start_node(node_id, "worker").expect("start");
        let touched = ids(&[&format!("src/{node_id}.rs")]);
        ledger
            .record_gate(node_id, "worker", &commit(head), &touched, &gate(node_id))
            .expect("verify");
    }

    #[test]
    fn a_verified_wave_returns_its_certificate() {
        let mut ledger = DagLedger::new(plan(vec![node("b"), node("a")]));
        verified(&mut ledger, "b", "head-b");
        verified(&mut ledger, "a", "head-a");
        let certificate = verify_wave_merge_safe(&ledger, 2, &ids(&["b", "a"])).expect("merge");
        let digests = expected_digests(&["a", "b"]);
        assert_eq!(certificate.wave, 2);
        assert_eq!(certificate.ordered_nodes, ids(&["a", "b"]));
        assert_eq!(
            certificate.wave_digest,
            compute_wave_digest("plan", 2, &digests)
        );
    }

    #[test]
    fn an_empty_or_repeated_id_list_is_invalid() {
        let ledger = DagLedger::new(plan(vec![node("a")]));
        let empty = verify_wave_merge_safe(&ledger, 0, &[]);
        assert!(matches!(
            empty,
            Err(DagError::InvalidInput {
                what: "wave nodes",
                ..
            })
        ));
        let repeated = verify_wave_merge_safe(&ledger, 0, &ids(&["a", "a"]));
        assert!(matches!(
            repeated,
            Err(DagError::InvalidInput {
                what: "wave nodes",
                ..
            })
        ));
    }

    #[test]
    fn an_unknown_node_is_refused() {
        let ledger = DagLedger::new(plan(vec![node("a")]));
        let refused = verify_wave_merge_safe(&ledger, 0, &ids(&["missing"]));
        assert!(matches!(
            refused,
            Err(DagError::UnknownNode { node_id }) if node_id == "missing"
        ));
    }

    #[test]
    fn colliding_leases_refuse_the_wave() {
        let shared = lease("src", DagLeaseKind::Dir, LeaseMode::Exclusive);
        let mut left = node("left");
        let mut right = node("right");
        left.leases = vec![shared.clone()];
        right.leases = vec![shared];
        let mut ledger = DagLedger::new(plan(vec![left, right]));
        verified(&mut ledger, "left", "head-l");
        verified(&mut ledger, "right", "head-r");
        let refused = verify_wave_merge_safe(&ledger, 1, &ids(&["left", "right"]));
        assert!(matches!(
            refused,
            Err(DagError::LeaseConflict { left, right })
                if left == "left" && right == "right"
        ));
    }

    #[test]
    fn a_node_without_a_verified_gate_is_refused() {
        let mut ledger = DagLedger::new(plan(vec![node("ready"), node("open")]));
        verified(&mut ledger, "ready", "head");
        let refused = verify_wave_merge_safe(&ledger, 0, &ids(&["ready", "open"]));
        assert!(matches!(
            refused,
            Err(DagError::GateNotVerified { node_id }) if node_id == "open"
        ));
    }
}
