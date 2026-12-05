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

#[cfg(test)]
mod tests {
    use super::super::super::digest::Sha256;
    use super::super::super::lease::LeaseMode;
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagError, DagLeaseKind, DagLeaseSpec, DagPlan, GateEvidence,
        NodeKind, NodeOutcome, NodeSpec,
    };
    use super::DagLedger;
    use crate::id::CommitId;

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

    fn node(id: &str, parent: Option<&str>, deps: &[&str], leases: Vec<DagLeaseSpec>) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            layer: if parent.is_none() { 1 } else { 2 },
            kind: NodeKind::LeafUnit,
            depends_on: deps.iter().map(|dep| (*dep).to_owned()).collect(),
            leases,
            base_commit: commit("base"),
        }
    }

    fn plan(nodes: Vec<NodeSpec>, max_rework: u32) -> DagPlan {
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan".to_owned(),
            root_base: commit("base"),
            budget: DagBudget {
                max_depth: 3,
                max_fanout: 4,
                max_nodes: 8,
                max_rework,
            },
            nodes,
        }
    }

    fn passed(bytes: &[u8]) -> GateEvidence {
        GateEvidence::BoundaryGuard {
            violations: 0,
            diagnostic_digest: digest(bytes),
            reason: None,
        }
    }

    fn failed(bytes: &[u8], reason: Option<&str>) -> GateEvidence {
        GateEvidence::BoundaryGuard {
            violations: 1,
            diagnostic_digest: digest(bytes),
            reason: reason.map(str::to_owned),
        }
    }

    fn ledger() -> DagLedger {
        DagLedger::new(plan(
            vec![
                node(
                    "root",
                    None,
                    &[],
                    vec![lease("crates/root", LeaseMode::Exclusive)],
                ),
                node(
                    "leaf",
                    Some("root"),
                    &["root"],
                    vec![
                        lease("crates/leaf", LeaseMode::Exclusive),
                        lease("crates/shared", LeaseMode::Shared),
                    ],
                ),
            ],
            2,
        ))
    }

    fn touch(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    fn verify_root(ledger: &mut DagLedger) {
        ledger.start_node("root", "w").expect("start root");
        ledger
            .record_gate(
                "root",
                "w",
                &commit("root-1"),
                &touch(&["crates/root/a.rs"]),
                &passed(b"root"),
            )
            .expect("verify root");
    }

    #[test]
    fn new_ledger_starts_every_node_pending() {
        let ledger = ledger();
        assert_eq!(ledger.verified_count(), 0);
        assert_eq!(ledger.outcomes().len(), 2);
        assert!(matches!(
            ledger.outcome("leaf"),
            Some(NodeOutcome::Pending {})
        ));
        assert_eq!(ledger.plan().plan_id, "plan");
        assert!(ledger.outcome("missing").is_none());
    }

    #[test]
    fn start_waits_for_parent_and_dependency() {
        let mut ledger = ledger();
        let blocked = ledger.start_node("leaf", "w").expect_err("unmet");
        assert!(matches!(
            blocked,
            DagError::DependencyUnmet { ref dep_id, .. } if dep_id == "root"
        ));
        verify_root(&mut ledger);
        ledger.start_node("leaf", "w").expect("deps verified");
        assert!(matches!(
            ledger.outcome("leaf"),
            Some(NodeOutcome::Running { attempt: 1, .. })
        ));
    }

    #[test]
    fn start_is_idempotent_for_the_same_worker_only() {
        let mut ledger = ledger();
        ledger.start_node("root", "w").expect("start");
        ledger.start_node("root", "w").expect("same worker");
        assert!(matches!(
            ledger.start_node("root", "other"),
            Err(DagError::InvalidTransition { .. })
        ));
        assert!(matches!(
            ledger.start_node("missing", "w"),
            Err(DagError::UnknownNode { .. })
        ));
        assert!(matches!(
            ledger.start_node("root", " bad"),
            Err(DagError::InvalidInput { .. })
        ));
    }

    #[test]
    fn passing_gate_verifies_and_repeats_exactly() {
        let mut ledger = ledger();
        ledger.start_node("root", "w").expect("start");
        let head = commit("root-1");
        let gate = passed(b"root");
        ledger
            .record_gate("root", "w", &head, &touch(&["crates/root/a.rs"]), &gate)
            .expect("verify");
        ledger
            .record_gate("root", "w", &head, &touch(&["crates/root/a.rs"]), &gate)
            .expect("same pass");
        assert_eq!(ledger.verified_count(), 1);
        assert!(matches!(
            ledger.record_gate(
                "root",
                "w",
                &commit("other"),
                &touch(&["crates/root/a.rs"]),
                &gate
            ),
            Err(DagError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn record_refuses_the_wrong_worker_phase_and_lease() {
        let mut ledger = ledger();
        let gate = passed(b"root");
        let head = commit("root-1");
        assert!(matches!(
            ledger.record_gate("root", "w", &head, &[], &gate),
            Err(DagError::InvalidTransition { .. })
        ));
        ledger.start_node("root", "w").expect("start");
        assert!(matches!(
            ledger.record_gate("root", "other", &head, &[], &gate),
            Err(DagError::WorkerMismatch { .. })
        ));
        assert!(matches!(
            ledger.record_gate("root", "w", &head, &touch(&["crates/leaf/a.rs"]), &gate),
            Err(DagError::LeaseViolation { .. })
        ));
        assert!(matches!(
            ledger.record_gate("root", "w", &head, &touch(&["../x"]), &gate),
            Err(DagError::InvalidInput { .. })
        ));
    }

    #[test]
    fn rejection_rework_and_escalation() {
        let mut ledger = ledger();
        ledger.start_node("root", "w").expect("start");
        ledger
            .record_gate(
                "root",
                "w",
                &commit("root-1"),
                &touch(&["crates/root/a.rs"]),
                &failed(b"no", Some("  import  ")),
            )
            .expect("reject");
        assert!(matches!(
            ledger.outcome("root"),
            Some(NodeOutcome::GateRejected { reason, .. }) if reason == "import"
        ));
        ledger.start_node("root", "w2").expect("rework");
        assert!(matches!(
            ledger.outcome("root"),
            Some(NodeOutcome::Running { attempt: 2, .. })
        ));
        ledger
            .record_gate(
                "root",
                "w2",
                &commit("root-2"),
                &[],
                &failed(b"still", None),
            )
            .expect("reject again");
        assert!(matches!(
            ledger.start_node("root", "w3"),
            Err(DagError::ReworkBudgetExhausted { max_rework: 2, .. })
        ));
        ledger
            .escalate_node("root", "needs a person")
            .expect("escalate");
        ledger
            .escalate_node("root", "needs a person")
            .expect("same reason");
        assert!(matches!(
            ledger.escalate_node("root", "different"),
            Err(DagError::InvalidTransition { .. })
        ));
        assert!(matches!(
            ledger.outcome("root"),
            Some(NodeOutcome::Escalated {
                attempts_used: 2,
                ..
            })
        ));
    }

    #[test]
    fn shared_lease_does_not_cover_a_touched_path() {
        let mut ledger = ledger();
        verify_root(&mut ledger);
        ledger.start_node("leaf", "w").expect("start leaf");
        assert!(matches!(
            ledger.record_gate(
                "leaf",
                "w",
                &commit("leaf-1"),
                &touch(&["crates/shared/a.rs"]),
                &passed(b"leaf"),
            ),
            Err(DagError::LeaseViolation { .. })
        ));
        ledger
            .record_gate("leaf", "w", &commit("leaf-1"), &[], &passed(b"leaf"))
            .expect("no paths touched");
        assert!(matches!(
            ledger.escalate_node("leaf", "too late"),
            Err(DagError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn concurrent_running_nodes_with_conflicting_leases_are_refused() {
        let conflicting_plan = DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-conflict".to_owned(),
            root_base: commit("base"),
            budget: DagBudget {
                max_depth: 7,
                max_fanout: 64,
                max_nodes: 256,
                max_rework: 2,
            },
            nodes: vec![
                NodeSpec {
                    id: "left".to_owned(),
                    parent: None,
                    layer: 0,
                    kind: NodeKind::ContractRoot,
                    depends_on: Vec::new(),
                    leases: vec![lease(
                        "crates/shared",
                        DagLeaseKind::Dir,
                        LeaseMode::Exclusive,
                    )],
                    base_commit: commit("base"),
                },
                NodeSpec {
                    id: "right".to_owned(),
                    parent: None,
                    layer: 0,
                    kind: NodeKind::ContractRoot,
                    depends_on: Vec::new(),
                    leases: vec![lease(
                        "crates/shared/a.rs",
                        DagLeaseKind::File,
                        LeaseMode::Shared,
                    )],
                    base_commit: commit("base"),
                },
            ],
        };
        let mut ledger = DagLedger::new(conflicting_plan);
        ledger.start_node("left", "w1").expect("left starts");
        let conflict = ledger
            .start_node("right", "w2")
            .expect_err("conflicting concurrent running node refused");
        assert!(matches!(
            conflict,
            DagError::LeaseConflict { ref left, ref right } if left == "right" && right == "left"
        ));
        ledger
            .record_gate("left", "w1", &commit("left-1"), &[], &passed(b"ok"))
            .expect("verify left");
        ledger
            .start_node("right", "w2")
            .expect("right may start once left is verified");
    }
}
