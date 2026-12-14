//! In-memory ledger of one coordination DAG's node outcomes.
//!
//! A [`DagLedger`] starts every node of a [`DagPlan`] at
//! [`NodeOutcome::Pending`] and moves it through running, rejected, verified
//! and escalated. It holds no clock, filesystem or log: callers hand it the
//! strings and evidence, and it only refuses a move that the current outcome
//! cannot take.

use std::collections::BTreeMap;

use super::super::lease::LeaseMode;
use super::super::path::RepoPath;
use super::types::{
    DAG_REASON_CAP, DAG_WORKER_CAP, DagError, DagPlan, GateEvidence, NodeOutcome, NodeSpec,
    check_ascii_token, validate_commit_id,
};
use crate::id::CommitId;

/// Outcomes of every node in one plan, keyed by node id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DagLedger {
    plan: DagPlan,
    outcomes: BTreeMap<String, NodeOutcome>,
}

impl DagLedger {
    /// A ledger whose every node starts [`NodeOutcome::Pending`].
    pub fn new(plan: DagPlan) -> Self {
        let outcomes = plan
            .nodes
            .iter()
            .map(|node| (node.id.clone(), NodeOutcome::Pending {}))
            .collect();
        Self { plan, outcomes }
    }

    /// The plan this ledger follows.
    pub fn plan(&self) -> &DagPlan {
        &self.plan
    }

    /// The outcome recorded for `node_id`, if the plan holds that node.
    pub fn outcome(&self, node_id: &str) -> Option<&NodeOutcome> {
        self.outcomes.get(node_id)
    }

    /// Every recorded outcome, in node-id order.
    pub fn outcomes(&self) -> &BTreeMap<String, NodeOutcome> {
        &self.outcomes
    }

    /// How many nodes are [`NodeOutcome::Verified`].
    pub fn verified_count(&self) -> usize {
        self.outcomes
            .values()
            .filter(|outcome| matches!(outcome, NodeOutcome::Verified { .. }))
            .count()
    }

    /// Move `node_id` to [`NodeOutcome::Running`] under `worker`.
    ///
    /// A pending node starts at attempt 1. A rejected node starts one attempt
    /// past the ones it already spent, unless that would pass the plan's
    /// rework budget. Starting again with the same worker is a no-op.
    ///
    /// # Errors
    ///
    /// [`DagError::InvalidInput`] when `worker` is not a worker token.
    /// [`DagError::UnknownNode`] when the plan has no such node.
    /// [`DagError::DependencyUnmet`] when a parent or dependency is not
    /// verified. [`DagError::ReworkBudgetExhausted`] when the node has spent
    /// its rework budget. [`DagError::InvalidTransition`] from any other phase,
    /// or from a run held by a different worker.
    pub fn start_node(&mut self, node_id: &str, worker: &str) -> Result<(), DagError> {
        let worker = check_ascii_token("worker", worker, DAG_WORKER_CAP)?;
        let node = self.node_spec(node_id)?;
        self.require_verified(node_id, node.parent.as_deref())?;
        for dep_id in &node.depends_on {
            self.require_verified(node_id, Some(dep_id))?;
        }
        let next = match self.outcomes.get(node_id) {
            Some(NodeOutcome::Pending {}) => NodeOutcome::Running { attempt: 1, worker },
            Some(NodeOutcome::GateRejected { attempts_used, .. }) => {
                self.rework_run(node_id, *attempts_used, worker)?
            }
            Some(NodeOutcome::Running {
                worker: current, ..
            }) if current == &worker => return Ok(()),
            Some(
                NodeOutcome::Running { .. }
                | NodeOutcome::Verified { .. }
                | NodeOutcome::Escalated { .. },
            ) => return Err(refused(node_id)),
            None => return Err(unknown(node_id)),
        };
        for (active_id, outcome) in &self.outcomes {
            if active_id != node_id && matches!(outcome, NodeOutcome::Running { .. }) {
                let active_spec = self.node_spec(active_id)?;
                if super::lease_matrix::nodes_leases_conflict(node, active_spec)? {
                    return Err(DagError::LeaseConflict {
                        left: node_id.to_owned(),
                        right: active_id.clone(),
                    });
                }
            }
        }
        self.outcomes.insert(node_id.to_owned(), next);
        Ok(())
    }

    /// Record `gate` for the attempt `worker` is running.
    ///
    /// A passing gate verifies the node at `head_commit`. A failing gate
    /// rejects it, keeping the attempt count so a later start can rework it.
    /// Recording the same passing gate at the same commit again is a no-op.
    ///
    /// # Errors
    ///
    /// [`DagError::InvalidInput`] when `worker`, `head_commit` or a touched
    /// path is refused. [`DagError::UnknownNode`] when the plan has no such
    /// node. [`DagError::InvalidTransition`] unless the node is running, or the
    /// recorded pass is exactly this one. [`DagError::WorkerMismatch`] when
    /// another worker holds the run. [`DagError::LeaseViolation`] when a
    /// touched path sits under no exclusive lease of the node.
    pub fn record_gate(
        &mut self,
        node_id: &str,
        worker: &str,
        head_commit: &CommitId,
        touched_paths: &[String],
        gate: &GateEvidence,
    ) -> Result<(), DagError> {
        let worker = check_ascii_token("worker", worker, DAG_WORKER_CAP)?;
        validate_commit_id("head_commit", head_commit)?;
        let touched = parse_touched(touched_paths)?;
        let node = self.node_spec(node_id)?;
        let (attempt, current) = match self.outcomes.get(node_id) {
            Some(NodeOutcome::Verified {
                head_commit: recorded,
                gate_digest,
                ..
            }) if gate.passed()
                && recorded == head_commit
                && gate_digest == gate.diagnostic_digest() =>
            {
                return Ok(());
            }
            Some(NodeOutcome::Running {
                attempt,
                worker: current,
            }) => (*attempt, current.clone()),
            Some(
                NodeOutcome::Pending {}
                | NodeOutcome::Verified { .. }
                | NodeOutcome::GateRejected { .. }
                | NodeOutcome::Escalated { .. },
            ) => return Err(refused(node_id)),
            None => return Err(unknown(node_id)),
        };
        if current != worker {
            return Err(DagError::WorkerMismatch {
                node_id: node_id.to_owned(),
                expected: current,
                actual: worker,
            });
        }
        Self::require_exclusive(node_id, node, &touched)?;
        let next = if gate.passed() {
            NodeOutcome::Verified {
                attempts: attempt,
                head_commit: head_commit.clone(),
                gate_digest: *gate.diagnostic_digest(),
            }
        } else {
            NodeOutcome::GateRejected {
                attempts_used: attempt,
                diagnostic_digest: *gate.diagnostic_digest(),
                reason: rejection_reason(gate),
            }
        };
        self.outcomes.insert(node_id.to_owned(), next);
        Ok(())
    }

    /// Give up on a rejected `node_id`, recording `reason`.
    ///
    /// Escalating again with the same reason is a no-op.
    ///
    /// # Errors
    ///
    /// [`DagError::InvalidInput`] when `reason` is not a reason token.
    /// [`DagError::UnknownNode`] when the plan has no such node.
    /// [`DagError::InvalidTransition`] unless the node is rejected, or it is
    /// already escalated for a different reason.
    pub fn escalate_node(&mut self, node_id: &str, reason: &str) -> Result<(), DagError> {
        let reason = check_ascii_token("reason", reason, DAG_REASON_CAP)?;
        let attempts_used = match self.outcomes.get(node_id) {
            Some(NodeOutcome::GateRejected { attempts_used, .. }) => *attempts_used,
            Some(NodeOutcome::Escalated {
                reason: current, ..
            }) if current == &reason => return Ok(()),
            Some(_) => return Err(refused(node_id)),
            None => return Err(unknown(node_id)),
        };
        self.outcomes.insert(
            node_id.to_owned(),
            NodeOutcome::Escalated {
                attempts_used,
                reason,
            },
        );
        Ok(())
    }

    /// The node's spec, or [`DagError::UnknownNode`].
    fn node_spec(&self, node_id: &str) -> Result<&NodeSpec, DagError> {
        self.plan
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .ok_or_else(|| unknown(node_id))
    }

    /// [`DagError::DependencyUnmet`] unless `dep_id` is absent or verified.
    fn require_verified(&self, node_id: &str, dep_id: Option<&str>) -> Result<(), DagError> {
        let Some(dep_id) = dep_id else {
            return Ok(());
        };
        match self.outcomes.get(dep_id) {
            Some(NodeOutcome::Verified { .. }) => Ok(()),
            Some(_) | None => Err(DagError::DependencyUnmet {
                node_id: node_id.to_owned(),
                dep_id: dep_id.to_owned(),
            }),
        }
    }

    /// The next run after `attempts_used`, or [`DagError::ReworkBudgetExhausted`].
    fn rework_run(
        &self,
        node_id: &str,
        attempts_used: u32,
        worker: String,
    ) -> Result<NodeOutcome, DagError> {
        let max_rework = self.plan.budget.max_rework;
        if attempts_used >= max_rework {
            Err(DagError::ReworkBudgetExhausted {
                node_id: node_id.to_owned(),
                max_rework,
            })
        } else {
            Ok(NodeOutcome::Running {
                attempt: attempts_used + 1,
                worker,
            })
        }
    }

    /// [`DagError::LeaseViolation`] unless every path has an exclusive cover.
    fn require_exclusive(
        node_id: &str,
        node: &NodeSpec,
        touched: &[RepoPath],
    ) -> Result<(), DagError> {
        let leases = node
            .leases
            .iter()
            .map(super::types::DagLeaseSpec::to_file_lock_lease)
            .collect::<Result<Vec<_>, _>>()?;
        for path in touched {
            let covered = leases
                .iter()
                .any(|lease| lease.mode == LeaseMode::Exclusive && lease.path.covers(path));
            if !covered {
                return Err(DagError::LeaseViolation {
                    node_id: node_id.to_owned(),
                    path: path.as_str().to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// [`DagError::UnknownNode`] for `node_id`.
fn unknown(node_id: &str) -> DagError {
    DagError::UnknownNode {
        node_id: node_id.to_owned(),
    }
}

/// [`DagError::InvalidTransition`] for `node_id`.
fn refused(node_id: &str) -> DagError {
    DagError::InvalidTransition {
        node_id: node_id.to_owned(),
        reason: "outcome refuses this event",
    }
}

/// Touched paths as [`RepoPath`] values, in order.
fn parse_touched(paths: &[String]) -> Result<Vec<RepoPath>, DagError> {
    paths
        .iter()
        .map(|path| {
            RepoPath::new(path).map_err(|error| DagError::InvalidInput {
                what: "touched path",
                reason: error.to_string(),
            })
        })
        .collect()
}

/// The gate's own reason, trimmed, or a fixed stand-in when it gave none.
fn rejection_reason(gate: &GateEvidence) -> String {
    gate.reason()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("gate rejected")
        .to_owned()
}
