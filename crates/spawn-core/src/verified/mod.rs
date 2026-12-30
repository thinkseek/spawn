//! Cairn-verified zero-unsafe kernels embedded in `spawn-core`.

use crate::mission::TaskState;

/// Verbatim Cairn-generated zero-unsafe module covering all `spec/intent/*.ca` units.
#[allow(missing_docs, clippy::fn_params_excessive_bools)]
#[rustfmt::skip]
pub mod cairn_verified;
/// Re-exports for the verified A/B PR gate policy kernel (`unit spawn.gate_policy`).
pub mod gate_policy;
/// Cairn-generated zero-unsafe Mission #1 halt-strike fence and auto-resume bounds kernel
/// (`spec/cairn/mission_halt_fence.ca`, `spec/cairn/mission_halt_fence.proof.json`).
#[allow(missing_docs, clippy::manual_range_contains)]
#[rustfmt::skip]
pub mod mission_halt_fence;
/// Cairn-generated zero-unsafe node upgrade monotonicity kernel re-exports (`unit spawn.node_upgrade`).
pub mod node_upgrade;
/// Re-exports for the verified per-node local-quota routing kernel (`unit spawn.quota_routing`).
pub mod quota_routing;
/// Re-exports for the verified task lifecycle kernel (`unit spawn.task_lifecycle`).
pub mod task_lifecycle;

/// Verified gate suite selection returned by [`gate_suite_for`].
pub use gate_policy::SpawnGatePolicyGateSuite as GateSuite;
/// Verified A/B PR gate verdict returned by [`evaluate_gate_policy`].
pub use gate_policy::SpawnGatePolicyGateVerdict as GateVerdict;
/// Raw Cairn-lowered gate policy function for `unit spawn.gate_policy`.
pub use gate_policy::spawn_gate_policy_evaluate_gate_policy;
/// Raw Cairn-lowered gate suite selector for `unit spawn.gate_policy`.
pub use gate_policy::spawn_gate_policy_gate_suite_for;
/// Verified node upgrade decision for [`decide_upgrade`].
pub use node_upgrade::SpawnNodeUpgradeUpgradeDecision as UpgradeDecision;
/// Raw Cairn-lowered upgrade decision function for `unit spawn.node_upgrade`.
pub use node_upgrade::spawn_node_upgrade_decide_upgrade;
/// Verified quota admission verdict returned by [`admit_node_quota`].
pub use quota_routing::SpawnQuotaRoutingQuotaAdmitVerdict as QuotaAdmitVerdict;
/// Raw Cairn-lowered admission function for `unit spawn.quota_routing`.
pub use quota_routing::spawn_quota_routing_admit_node_quota;
/// Verified task lifecycle event input for [`step_task_lifecycle`].
pub use task_lifecycle::SpawnTaskLifecycleTaskEvent as TaskEvent;
/// Verified task lifecycle state for [`step_task_lifecycle`].
pub use task_lifecycle::SpawnTaskLifecycleTaskStep as TaskStep;
/// Raw Cairn-lowered transition function for `unit spawn.task_lifecycle`.
pub use task_lifecycle::spawn_task_lifecycle_step;

/// Evaluate per-node local-quota admission using the Cairn-verified kernel.
pub fn admit_node_quota(
    remaining_pct: i32,
    disabled: bool,
    reset_in_future: bool,
    has_free_slot: bool,
) -> QuotaAdmitVerdict {
    spawn_quota_routing_admit_node_quota(remaining_pct, disabled, reset_in_future, has_free_slot)
}

/// Evaluate the A/B PR gate policy through the Cairn-proven kernel
/// (`spec/intent/gate_policy.ca`): regressed always rejects; over-cap
/// paired LOC without improvement is low-ROI bloat; otherwise accept.
pub fn evaluate_gate_policy(
    paired_required: bool,
    prod_net_loc: i32,
    loc_cap: i32,
    improved: bool,
    regressed: bool,
) -> GateVerdict {
    spawn_gate_policy_evaluate_gate_policy(
        paired_required,
        prod_net_loc,
        loc_cap,
        improved,
        regressed,
    )
}

/// Select the gate suite through the Cairn-proven kernel
/// (`spec/intent/gate_policy.ca`): returns [`GateSuite::WebDocsFastPath`] only
/// for pure `web/` or `docs/` diffs; fails closed to [`GateSuite::Full`] on
/// any Rust, SQL, script, other/unknown, or empty change set.
#[allow(clippy::fn_params_excessive_bools)] // Mirrors the 6-bool Cairn kernel signature verbatim.
pub fn gate_suite_for(
    changed_rust: bool,
    changed_sql: bool,
    changed_script: bool,
    changed_other: bool,
    changed_web: bool,
    changed_docs: bool,
) -> GateSuite {
    spawn_gate_policy_gate_suite_for(
        changed_rust,
        changed_sql,
        changed_script,
        changed_other,
        changed_web,
        changed_docs,
    )
}

/// Map a domain [`TaskState`] to its verified [`TaskStep`].
pub const fn task_step_from_state(state: TaskState) -> TaskStep {
    match state {
        TaskState::Assigned | TaskState::Delivered => TaskStep::Assigned,
        TaskState::Reported => TaskStep::Reported,
        TaskState::Accepted => TaskStep::Gated,
        TaskState::Landing => TaskStep::Landing,
        TaskState::Landed => TaskStep::Landed,
        TaskState::Revise => TaskStep::Revise,
        TaskState::Cancelled => TaskStep::Cancelled,
    }
}

/// Map a verified [`TaskStep`] back to its domain [`TaskState`].
pub const fn task_state_from_step(step: TaskStep) -> TaskState {
    match step {
        TaskStep::Assigned => TaskState::Assigned,
        TaskStep::Reported => TaskState::Reported,
        TaskStep::Gated => TaskState::Accepted,
        TaskStep::Landing => TaskState::Landing,
        TaskStep::Landed => TaskState::Landed,
        TaskStep::Revise => TaskState::Revise,
        TaskStep::Cancelled => TaskState::Cancelled,
    }
}

/// Advance a verified [`TaskStep`] through the Cairn-proven transition kernel.
pub fn step_task_lifecycle(cur: TaskStep, ev: TaskEvent, gate_accepted: bool) -> TaskStep {
    spawn_task_lifecycle_step(cur, ev, gate_accepted)
}

/// Advance a domain [`TaskState`] using the Cairn-verified transition kernel,
/// preserving `cur` on no-op transitions (so [`TaskState::Delivered`] stays delivered).
pub fn transition_task_state(cur: TaskState, ev: TaskEvent, gate_accepted: bool) -> TaskState {
    let cur_step = task_step_from_state(cur);
    let next_step = step_task_lifecycle(cur_step, ev, gate_accepted);
    if next_step == cur_step {
        cur
    } else {
        task_state_from_step(next_step)
    }
}

/// Return `true` iff `cur` may transition into [`TaskState::Landing`] via [`TaskEvent::BeginLand`].
pub fn can_enter_landing(cur: TaskState, gate_accepted: bool) -> bool {
    transition_task_state(cur, TaskEvent::BeginLand, gate_accepted) == TaskState::Landing
}

/// Return `true` iff `cur` may commit into [`TaskState::Landed`] via [`TaskEvent::LandCommit`].
pub fn can_commit_landing(cur: TaskState, gate_accepted: bool) -> bool {
    transition_task_state(cur, TaskEvent::LandCommit, gate_accepted) == TaskState::Landed
}

/// Return `true` iff `state` is a terminal absorbing lifecycle state.
pub const fn is_terminal_task_state(state: TaskState) -> bool {
    matches!(
        task_step_from_state(state),
        TaskStep::Landed | TaskStep::Cancelled
    )
}

/// Evaluate a fleet node upgrade offer through the Cairn-proven monotonicity
/// kernel (`spec/intent/node_upgrade.ca`).
///
/// Precedence: an older offer is always [`UpgradeDecision::RejectRollback`]; an
/// equal sequence is [`UpgradeDecision::IgnoreAlreadyAtSeq`]; a newer offer whose
/// trial budget is exhausted is [`UpgradeDecision::RollbackTrialExceeded`]; a
/// failed hash never [`UpgradeDecision::ApplyOffer`]; otherwise the offer applies.
pub fn decide_upgrade(
    current_seq: i32,
    offered_seq: i32,
    trial_attempts: i32,
    max_attempts: i32,
    hash_ok: bool,
) -> UpgradeDecision {
    spawn_node_upgrade_decide_upgrade(
        current_seq,
        offered_seq,
        trial_attempts,
        max_attempts,
        hash_ok,
    )
}

#[cfg(test)]
mod tests;
