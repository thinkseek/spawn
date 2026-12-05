//! Rework and escalation policy for one coordination-DAG node.
//!
//! [`decide_rework`] reads a node's outcome against the plan's rework budget and
//! returns the only move that outcome allows: do nothing, retry the same base,
//! hand the node to the planner, or halt the wave. It holds no clock,
//! filesystem or log; callers supply the outcome and the budget.

use serde::{Deserialize, Serialize};

use super::types::{DagBudget, NodeOutcome};

/// The one move a node's outcome allows under its plan's rework budget.
///
/// Closed: a node is left alone, retried on the same base, handed to the
/// planner, or it halts its wave. Each move carries only its own facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReworkDecision {
    /// The outcome needs no rework: it is pending, running or already verified.
    NoAction {},
    /// The gate refused the node, and the budget still holds an attempt.
    RetrySameBase {
        /// The attempt the retry spends, one past the attempts already used.
        next_attempt: u32,
    },
    /// The gate refused the node, and the rework budget is spent.
    EscalateToPlanner {
        /// Attempts spent, including the rejected one.
        attempts_used: u32,
        /// Why the gate refused the last attempt.
        reason: String,
    },
    /// The node was already given up, so its wave stops.
    HaltWave {
        /// Why the node was given up.
        reason: String,
    },
}

/// The move `outcome` allows under `budget`.
///
/// A pending, running or verified node is left alone. A gate rejection retries
/// the same base while `attempts_used` is still under `budget.max_rework`, and
/// goes to the planner once it reaches the cap. An already escalated node
/// halts its wave.
pub fn decide_rework(outcome: &NodeOutcome, budget: &DagBudget) -> ReworkDecision {
    match outcome {
        NodeOutcome::Pending {} | NodeOutcome::Running { .. } | NodeOutcome::Verified { .. } => {
            ReworkDecision::NoAction {}
        }
        NodeOutcome::GateRejected {
            attempts_used,
            reason,
            ..
        } => {
            if *attempts_used < budget.max_rework {
                ReworkDecision::RetrySameBase {
                    next_attempt: attempts_used + 1,
                }
            } else {
                ReworkDecision::EscalateToPlanner {
                    attempts_used: *attempts_used,
                    reason: reason.clone(),
                }
            }
        }
        NodeOutcome::Escalated { reason, .. } => ReworkDecision::HaltWave {
            reason: reason.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::digest::Sha256;
    use super::super::types::{DagBudget, NodeOutcome};
    use super::{ReworkDecision, decide_rework};
    use crate::id::CommitId;

    fn budget(max_rework: u32) -> DagBudget {
        DagBudget {
            max_depth: 1,
            max_fanout: 1,
            max_nodes: 1,
            max_rework,
        }
    }

    fn digest() -> Sha256 {
        Sha256::of(b"gate")
    }

    fn rejected(attempts_used: u32, reason: &str) -> NodeOutcome {
        NodeOutcome::GateRejected {
            attempts_used,
            diagnostic_digest: digest(),
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn pending_running_and_verified_need_no_action() {
        let budget = budget(2);
        let pending = NodeOutcome::Pending {};
        let running = NodeOutcome::Running {
            attempt: 1,
            worker: "w".to_owned(),
        };
        let verified = NodeOutcome::Verified {
            attempts: 1,
            head_commit: CommitId::new("abc123").expect("commit"),
            gate_digest: digest(),
        };

        assert_eq!(
            decide_rework(&pending, &budget),
            ReworkDecision::NoAction {}
        );
        assert_eq!(
            decide_rework(&running, &budget),
            ReworkDecision::NoAction {}
        );
        assert_eq!(
            decide_rework(&verified, &budget),
            ReworkDecision::NoAction {}
        );
    }

    #[test]
    fn gate_rejection_retries_while_attempts_stay_under_the_budget() {
        let decision = decide_rework(&rejected(1, "fmt"), &budget(2));

        assert_eq!(decision, ReworkDecision::RetrySameBase { next_attempt: 2 });
    }

    #[test]
    fn gate_rejection_escalates_once_attempts_reach_the_budget() {
        let decision = decide_rework(&rejected(2, "tests red"), &budget(2));

        assert_eq!(
            decision,
            ReworkDecision::EscalateToPlanner {
                attempts_used: 2,
                reason: "tests red".to_owned(),
            }
        );
    }

    #[test]
    fn gate_rejection_escalates_once_attempts_pass_the_budget() {
        let decision = decide_rework(&rejected(3, "still red"), &budget(2));

        assert_eq!(
            decision,
            ReworkDecision::EscalateToPlanner {
                attempts_used: 3,
                reason: "still red".to_owned(),
            }
        );
    }

    #[test]
    fn an_escalated_node_halts_its_wave() {
        let outcome = NodeOutcome::Escalated {
            attempts_used: 2,
            reason: "needs a person".to_owned(),
        };

        assert_eq!(
            decide_rework(&outcome, &budget(2)),
            ReworkDecision::HaltWave {
                reason: "needs a person".to_owned(),
            }
        );
    }

    #[test]
    fn no_action_refuses_a_stray_field() {
        let parsed = serde_json::from_str::<ReworkDecision>(r#"{"action":"no_action","extra":1}"#);

        assert!(parsed.is_err());
    }
}
