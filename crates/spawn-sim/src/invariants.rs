//! Explicit checkers for all 5 cross-loop causal invariants (`docs/design.md` §14).

use serde::{Deserialize, Serialize};

use crate::world::{CommandKind, CommandStatus, StopLifecycle, WorldState};

/// The five causal-invariant categories in `docs/design.md` §14.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvariantId {
    /// 1. Intent is not outcome: a failed/uncompleted command is never counted as done.
    IntentIsNotOutcome,
    /// 2. Latest state is not evidence: a gate verdict must cite the exact checkpoint & report revision.
    LatestStateIsNotEvidence,
    /// 3. Absence is not state: missing observations never justify assuming idle/done.
    AbsenceIsNotState,
    /// 4. No cross-loop ordering assumption: never overwrite moved `main` or drop a committed CAS push.
    NoCrossLoopOrderingAssumption,
    /// 5. No waiting on retired/dead producers (e.g., removed idle auto-merge).
    NoDeadProducerWait,
}

/// First causal invariant failure detected during a simulation step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantViolation {
    /// Violated §14 invariant.
    pub invariant: InvariantId,
    /// Simulation step index where violation was observed.
    pub step: usize,
    /// Detailed explanation.
    pub detail: String,
}

/// Check all five §14 invariants against `world`.
pub fn check_all_invariants(step: usize, world: &WorldState) -> Option<InvariantViolation> {
    if let Some(detail) = check_intent_is_not_outcome(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::IntentIsNotOutcome,
            step,
            detail,
        });
    }
    if let Some(detail) = check_latest_state_is_not_evidence(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::LatestStateIsNotEvidence,
            step,
            detail,
        });
    }
    if let Some(detail) = check_absence_is_not_state(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::AbsenceIsNotState,
            step,
            detail,
        });
    }
    if let Some(detail) = check_cross_loop_ordering(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::NoCrossLoopOrderingAssumption,
            step,
            detail,
        });
    }
    if let Some(detail) = check_dead_producer_wait(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::NoDeadProducerWait,
            step,
            detail,
        });
    }
    None
}

fn check_intent_is_not_outcome(world: &WorldState) -> Option<String> {
    if world.task.stop_status == StopLifecycle::Confirmed {
        let Some(cmd_id) = world.task.last_stop_cmd_id else {
            return Some("stop_status=Confirmed with no recorded Stop command".to_string());
        };
        let cmd = world.commands.iter().find(|c| c.id == cmd_id);
        match cmd {
            Some(c) if c.kind == CommandKind::Stop && c.status == CommandStatus::Succeeded => {}
            Some(c) => {
                return Some(format!(
                    "stop_status=Confirmed while Stop command #{} has status {:?}",
                    c.id, c.status
                ));
            }
            None => {
                return Some(format!(
                    "stop_status=Confirmed referencing missing command #{cmd_id}"
                ));
            }
        }
    }
    None
}

fn check_latest_state_is_not_evidence(world: &WorldState) -> Option<String> {
    if let Some((gated_rev, gated_ckpt_seq, ref gated_commit, true)) = world.task.gated {
        // Gate verdict cannot validate a pre-checkpoint report (`gated_ckpt_seq == 0` while a
        // real checkpoint is missing, or commit disagrees with the turn checkpoint).
        if gated_ckpt_seq == 0
            || gated_commit != world.task.latest_checkpoint_commit.as_deref().unwrap_or("")
        {
            return Some(format!(
                "task gated on commit `{gated_commit}` (ckpt seq {gated_ckpt_seq}) without matching checkpoint"
            ));
        }
        // If report moved ahead (`report_revision > gated_rev`), task must not land on old verdict.
        if world.task.landed && world.task.report_revision != gated_rev {
            return Some(format!(
                "landed revision {} using verdict for stale revision {gated_rev}",
                world.task.report_revision
            ));
        }
    }
    None
}

fn check_absence_is_not_state(world: &WorldState) -> Option<String> {
    if world.task.inferred_idle_without_obs {
        return Some(format!(
            "Dispatcher inferred idle state for task {} with latest_observed_seq={:?} vs latest_fact_seq={}",
            world.task.task_id, world.task.latest_observed_seq, world.task.latest_fact_seq
        ));
    }
    None
}

fn check_cross_loop_ordering(world: &WorldState) -> Option<String> {
    if world.main_overwritten_stale {
        return Some(
            "Integrator overwrote moved `main` without compare-and-swap check".to_string(),
        );
    }
    if world.dropped_unlogged_cas {
        return Some(
            "Integrator dropped an already-pushed CAS landing instead of reconciling from `main` history"
                .to_string(),
        );
    }
    None
}

fn check_dead_producer_wait(world: &WorldState) -> Option<String> {
    if world.task.waiting_on_retired_producer {
        return Some("Task stalled waiting on retired `auto_merge` producer".to_string());
    }
    None
}
