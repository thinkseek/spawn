//! Lease coverage of one DAG plan.

use serde::{Deserialize, Serialize};

use super::lease_matrix::{compile_node_leases, pair_conflicts};
use super::types::{DagError, DagPlan};

/// Which nodes of a plan collide over their declared leases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseAuditReport {
    /// Node pairs whose leases collide, `(left, right)` with `left <= right`.
    pub conflicting_pairs: Vec<(String, String)>,
}

/// List every pair of nodes in `plan` whose leases collide.
pub fn audit_leases(plan: &DagPlan) -> Result<LeaseAuditReport, DagError> {
    let compiled = plan
        .nodes
        .iter()
        .map(|node| Ok((node.id.as_str(), compile_node_leases(node)?)))
        .collect::<Result<Vec<_>, DagError>>()?;
    let mut pairs = Vec::new();
    for (index, (left_id, left)) in compiled.iter().enumerate() {
        for (right_id, right) in &compiled[index + 1..] {
            if pair_conflicts(left, right) {
                pairs.push(if left_id <= right_id {
                    ((*left_id).to_owned(), (*right_id).to_owned())
                } else {
                    ((*right_id).to_owned(), (*left_id).to_owned())
                });
            }
        }
    }
    pairs.sort();
    pairs.dedup();
    Ok(LeaseAuditReport {
        conflicting_pairs: pairs,
    })
}
