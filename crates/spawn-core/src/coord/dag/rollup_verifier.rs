//! Hierarchical rollup of one coordination DAG.
//!
//! A rollup closes only when every node of the plan is verified and the caller
//! already counted that same total. The digest is the plan's own rollup digest,
//! so two ledgers with the same plan and outcomes attest the same bytes. This
//! module reads the ledger it is handed and writes nothing: no file, no clock,
//! no environment.

use super::lifecycle::DagLedger;
use super::proof::compute_rollup_digest;
use super::types::{DagError, RollupAttestation};

/// Attest `ledger` when every node is verified and the caller counted them.
///
/// `expected_verified_count` is the count a rollup event recorded. It must be
/// the plan's node count, and that count must already be verified.
///
/// # Errors
///
/// [`DagError::IncompleteRollup`] when any node is still short of verified.
/// [`DagError::RollupMismatch`] when the caller's count is not the plan's node
/// count. A plan larger than `u32` compares as [`u32::MAX`].
pub fn verify_dag_rollup(
    ledger: &DagLedger,
    expected_verified_count: u32,
) -> Result<RollupAttestation, DagError> {
    let total = ledger.plan().nodes.len();
    let verified = ledger.verified_count();
    if verified != total {
        return Err(DagError::IncompleteRollup {
            verified,
            expected: total,
        });
    }
    let actual = u32::try_from(total).unwrap_or(u32::MAX);
    if actual != expected_verified_count {
        return Err(DagError::RollupMismatch {
            expected: expected_verified_count,
            actual,
        });
    }
    let rollup_digest = compute_rollup_digest(&ledger.plan().plan_id, ledger.outcomes());
    Ok(RollupAttestation {
        plan_id: ledger.plan().plan_id.clone(),
        verified_nodes: total,
        rollup_digest,
    })
}

#[cfg(test)]
mod tests {
    use super::super::super::super::digest::Sha256;
    use super::super::super::super::lease::LeaseMode;
    use super::super::lifecycle::DagLedger;
    use super::super::proof::compute_rollup_digest;
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagPlan, GateEvidence,
        NodeKind, NodeSpec,
    };
    use super::verify_dag_rollup;
    use crate::id::CommitId;

    fn commit(raw: &str) -> CommitId {
        CommitId::new(raw).expect("commit")
    }

    fn node(id: &str, parent: Option<&str>) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            layer: if parent.is_none() { 1 } else { 2 },
            kind: NodeKind::LeafUnit,
            depends_on: parent.map(|dep| vec![dep.to_owned()]).unwrap_or_default(),
            leases: vec![DagLeaseSpec {
                path: format!("crates/{id}"),
                kind: DagLeaseKind::Dir,
                mode: LeaseMode::Exclusive,
            }],
            base_commit: commit("base"),
        }
    }

    fn ledger(ids: &[&str]) -> DagLedger {
        let nodes = ids
            .iter()
            .enumerate()
            .map(|(index, id)| node(id, ids[..index].last().copied()))
            .collect();
        DagLedger::new(DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan".to_owned(),
            root_base: commit("base"),
            budget: DagBudget {
                max_depth: 3,
                max_fanout: 4,
                max_nodes: 8,
                max_rework: 1,
            },
            nodes,
        })
    }

    fn verify(ledger: &mut DagLedger, id: &str) {
        ledger.start_node(id, "w").expect("start");
        ledger
            .record_gate(
                id,
                "w",
                &commit(id),
                &[format!("crates/{id}/a.rs")],
                &GateEvidence::BoundaryGuard {
                    violations: 0,
                    diagnostic_digest: Sha256::of(id.as_bytes()),
                    reason: None,
                },
            )
            .expect("verify");
    }

    #[test]
    fn complete_plan_attests_every_verified_node() {
        let mut ledger = ledger(&["root", "leaf"]);
        verify(&mut ledger, "root");
        verify(&mut ledger, "leaf");
        let attestation = verify_dag_rollup(&ledger, 2).expect("rollup");
        assert_eq!(attestation.plan_id, "plan");
        assert_eq!(attestation.verified_nodes, 2);
        assert_eq!(
            attestation.rollup_digest,
            compute_rollup_digest("plan", ledger.outcomes())
        );
    }

    #[test]
    fn incomplete_plan_names_the_short_count() {
        let mut ledger = ledger(&["root", "leaf"]);
        verify(&mut ledger, "root");
        let error = verify_dag_rollup(&ledger, 2).expect_err("open");
        assert_eq!(
            error,
            DagError::IncompleteRollup {
                verified: 1,
                expected: 2,
            }
        );
    }

    #[test]
    fn wrong_expected_count_is_a_mismatch() {
        let mut ledger = ledger(&["root"]);
        verify(&mut ledger, "root");
        let error = verify_dag_rollup(&ledger, 2).expect_err("count");
        assert_eq!(
            error,
            DagError::RollupMismatch {
                expected: 2,
                actual: 1,
            }
        );
    }

    #[test]
    fn rollup_digest_follows_plan_and_outcomes() {
        let mut first = ledger(&["root"]);
        verify(&mut first, "root");
        let mut second = ledger(&["root"]);
        verify(&mut second, "root");
        let left = verify_dag_rollup(&first, 1).expect("left");
        let right = verify_dag_rollup(&second, 1).expect("right");
        assert_eq!(left.rollup_digest, right.rollup_digest);
        let mut other = ledger(&["other"]);
        verify(&mut other, "other");
        let moved = verify_dag_rollup(&other, 1).expect("other");
        assert_ne!(left.rollup_digest, moved.rollup_digest);
    }
}
