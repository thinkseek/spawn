//! Production adapter wiring the Cairn-verified `spawn.ops_triage` kernel
//! into `spawn ops patrol`.

use serde_json::{Map, Value, json};

use super::ops_triage_verified::{
    SpawnOpsTriageOpsAlertKind as AlertKind, SpawnOpsTriageOpsTriageAction as TriageAction,
    SpawnOpsTriageTriagePhase as TriagePhase, SpawnOpsTriageTriageState as TriageState,
    spawn_ops_triage_apply_alert, spawn_ops_triage_decide_action, spawn_ops_triage_init_state,
    spawn_ops_triage_record_recovery,
};

const STATE_KEY: &str = "ops_triage";

/// Deterministic triage decision produced for one `spawn ops patrol` tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TriageOutcome {
    pub(super) action: TriageAction,
    pub(super) state: TriageState,
    pub(super) summary: String,
    pub(super) suppress_ops_wake: bool,
}

const fn phase_str(phase: TriagePhase) -> &'static str {
    match phase {
        TriagePhase::Healthy => "healthy",
        TriagePhase::WaitingRecovery => "waiting_recovery",
        TriagePhase::Repairing => "repairing",
        TriagePhase::Quarantined => "quarantined",
        TriagePhase::Escalated => "escalated",
    }
}

const fn action_str(action: TriageAction) -> &'static str {
    match action {
        TriageAction::NoOp => "no_op",
        TriageAction::WaitRecovery => "wait_recovery",
        TriageAction::QuarantineNode => "quarantine_node",
        TriageAction::DispatchRepair => "dispatch_repair",
        TriageAction::EscalateOwner => "escalate_owner",
    }
}

fn load_state(state: &Map<String, Value>) -> TriageState {
    let Some(obj) = state.get(STATE_KEY).and_then(Value::as_object) else {
        return spawn_ops_triage_init_state();
    };
    let phase = obj
        .get("phase_id")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .and_then(TriagePhase::from_i32)
        .unwrap_or(TriagePhase::Healthy);
    let repair_cycles = obj
        .get("repair_cycles")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0);
    let _ = (
        obj.get("last_kind_id")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .and_then(AlertKind::from_i32),
        obj.get("last_action_id")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .and_then(TriageAction::from_i32),
    );
    TriageState {
        phase,
        repair_cycles,
    }
}

fn save_state(
    state: &mut Map<String, Value>,
    ts: TriageState,
    kind: Option<AlertKind>,
    action: TriageAction,
) {
    state.insert(
        STATE_KEY.into(),
        json!({
            "phase": phase_str(ts.phase),
            "phase_id": ts.phase.as_i32(),
            "repair_cycles": ts.repair_cycles,
            "last_kind_id": kind.map(AlertKind::as_i32),
            "last_action_id": action.as_i32(),
        }),
    );
}

fn alert_kind_of(key: &str) -> (AlertKind, bool) {
    let kind = key.split(':').next().unwrap_or(key);
    match kind {
        "owner_boundary" | "credential_expired" | "guardrail_out_of_range" => {
            (AlertKind::OwnerBoundary, true)
        }
        "db_unavailable" | "postgres_down" | "database_crash" => (AlertKind::DbUnavailable, false),
        "node_gate_host_fault" => (AlertKind::NodeGateHostFault, false),
        "host_fault_streak" | "host_fault" => (AlertKind::HostFaultStreak, false),
        "gate_degradation" => (AlertKind::GateDegradation, false),
        "graft_unhealthy" => (AlertKind::GraftUnhealthy, false),
        "source_main_red" => (AlertKind::SourceMainRed, false),
        "code_bloat" => (AlertKind::CodeBloat, false),
        "admission_wait" | "mission_idle" => (AlertKind::AdmissionWait, false),
        // `task_parked` and any other repairable operational alerts.
        _ => (AlertKind::TaskParked, false),
    }
}

const fn precedence(kind: AlertKind) -> u8 {
    match kind {
        AlertKind::OwnerBoundary => 0,
        AlertKind::DbUnavailable => 1,
        AlertKind::NodeGateHostFault | AlertKind::HostFaultStreak => 2,
        AlertKind::SourceMainRed => 3,
        AlertKind::GateDegradation => 4,
        AlertKind::GraftUnhealthy => 5,
        AlertKind::TaskParked => 6,
        AlertKind::CodeBloat => 7,
        AlertKind::AdmissionWait => 8,
    }
}

/// Evaluate open alerts with the Cairn-verified triage state machine.
pub(super) fn step_ops_triage(
    state: &mut Map<String, Value>,
    open_keys: &[String],
    db_healthy: bool,
    host_healthy: bool,
    snap_only: bool,
) -> TriageOutcome {
    let cur = load_state(state);
    let (chosen_kind, action, next) = if open_keys.is_empty() {
        let next = spawn_ops_triage_record_recovery(cur, db_healthy, host_healthy);
        let action = if next.phase == TriagePhase::Escalated {
            TriageAction::EscalateOwner
        } else if !db_healthy || !host_healthy {
            TriageAction::WaitRecovery
        } else {
            TriageAction::NoOp
        };
        (None, action, next)
    } else {
        let mut chosen = (AlertKind::AdmissionWait, false);
        let mut best_rank = u8::MAX;
        for key in open_keys {
            let (k, owner_boundary) = alert_kind_of(key);
            let rank = precedence(k);
            if rank < best_rank {
                best_rank = rank;
                chosen = (k, owner_boundary);
            }
        }
        let action =
            spawn_ops_triage_decide_action(cur, chosen.0, db_healthy, host_healthy, chosen.1);
        let next = spawn_ops_triage_apply_alert(cur, chosen.0, db_healthy, host_healthy, chosen.1);
        (Some(chosen.0), action, next)
    };
    if !snap_only {
        save_state(state, next, chosen_kind, action);
    }
    let suppress_ops_wake = matches!(action, TriageAction::NoOp | TriageAction::WaitRecovery);
    let summary = format!(
        "action={} phase={} cycles={}/3 db_ok={} host_ok={} open={}",
        action_str(action),
        phase_str(next.phase),
        next.repair_cycles,
        db_healthy,
        host_healthy,
        open_keys.len()
    );
    TriageOutcome {
        action,
        state: next,
        summary,
        suppress_ops_wake,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cairn_ops_triage_bounds_repairs_and_preserves_escalation_latch() {
        let mut st = Map::new();
        // Transient infra fault suppresses LLM wake via WaitRecovery.
        let r0 = step_ops_triage(
            &mut st,
            &["graft_unhealthy:graftd".into()],
            false,
            true,
            false,
        );
        assert_eq!(r0.action, TriageAction::WaitRecovery);
        assert!(r0.suppress_ops_wake);
        assert_eq!(r0.state.phase, TriagePhase::WaitingRecovery);

        // Recovery clears WaitingRecovery -> Healthy.
        let r1 = step_ops_triage(&mut st, &[], true, true, false);
        assert_eq!(r1.action, TriageAction::NoOp);
        assert_eq!(r1.state.phase, TriagePhase::Healthy);
        assert_eq!(r1.state.repair_cycles, 0);

        // Node host fault routes to QuarantineNode without waking escalation.
        let r2 = step_ops_triage(
            &mut st,
            &["node_gate_host_fault:n252".into()],
            true,
            true,
            false,
        );
        assert_eq!(r2.action, TriageAction::QuarantineNode);
        assert!(!r2.suppress_ops_wake);
        assert_eq!(r2.state.phase, TriagePhase::Quarantined);

        // Repairable alerts dispatch up to 3 cycles, then escalate to owner.
        for expected_cycle in 1..=3 {
            let r = step_ops_triage(
                &mut st,
                &["source_main_red:spawn".into()],
                true,
                true,
                false,
            );
            assert_eq!(r.action, TriageAction::DispatchRepair);
            assert_eq!(r.state.phase, TriagePhase::Repairing);
            assert_eq!(r.state.repair_cycles, expected_cycle);
        }
        let esc = step_ops_triage(
            &mut st,
            &["source_main_red:spawn".into()],
            true,
            true,
            false,
        );
        assert_eq!(esc.action, TriageAction::EscalateOwner);
        assert_eq!(esc.state.phase, TriagePhase::Escalated);
        assert_eq!(esc.state.repair_cycles, 3);

        // Subsequent clean tick NEVER silently clears the Escalated latch.
        let after = step_ops_triage(&mut st, &[], true, true, false);
        assert_eq!(after.action, TriageAction::EscalateOwner);
        assert_eq!(after.state.phase, TriagePhase::Escalated);
        assert_eq!(after.state.repair_cycles, 3);
    }

    #[test]
    fn owner_boundary_takes_precedence_even_when_infra_degraded() {
        let mut st = Map::new();
        let out = step_ops_triage(
            &mut st,
            &[
                "db_unavailable:pg".into(),
                "credential_expired:astergate".into(),
            ],
            false,
            false,
            false,
        );
        assert_eq!(out.action, TriageAction::EscalateOwner);
        assert!(!out.suppress_ops_wake);
        assert_eq!(out.state.phase, TriagePhase::Escalated);
    }
}
