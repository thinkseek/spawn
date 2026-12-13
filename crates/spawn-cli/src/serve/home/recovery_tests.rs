//! Home `/api/home` projection tests for issue #735:
//! - In-flight tasks carry explicit `handler` and `next_retry_at_ms`;
//! - `ScheduledRetry` and non-terminal `ReconcileBilling` appear as `know` (informational, never `act` without an action); terminal `ReconcileBilling` clears off Home;
//! - `Escalated`, `ReauthRequired`, and `NeedsVerification` appear as `act`.

use serde_json::json;
use spawn_core::task_recovery::{
    BillingReconciliationAlert, HandlerKind, HumanDecisionReason, RecoveryPhase, RemoteFaultKind,
    TaskChargeRecord, TaskRecoveryView,
};

use super::actions::{ActionSubject, ActionTone};
use super::build;
use super::test_fixtures::{NOW, healthy_supervisor, inputs};

fn sample_views(retry_at: i64) -> (TaskRecoveryView, TaskRecoveryView, TaskRecoveryView) {
    let scheduled = TaskRecoveryView {
        handler: HandlerKind::AutoRetry {
            next_retry_at_ms: retry_at,
            attempt: 1,
            max_attempts: 3,
        },
        phase: RecoveryPhase::ScheduledRetry {
            attempt: 1,
            max_attempts: 3,
            next_retry_at_ms: retry_at,
            wake_seq: 1,
            fault: RemoteFaultKind::RateLimited {
                retry_after_ms: Some(45_000),
            },
            reason: "429 Retry-After 45s".to_string(),
        },
        attempts: Vec::new(),
        billing_reconciliation: None,
        updated_at_ms: Some(NOW - 1_000),
    };
    let verify = TaskRecoveryView {
        handler: HandlerKind::Human {
            reason: HumanDecisionReason::VerifySideEffect {},
        },
        phase: RecoveryPhase::NeedsVerification {
            job_id: "agent-00000009".to_string(),
            reason: "side effects unknown after timeout".to_string(),
        },
        attempts: Vec::new(),
        billing_reconciliation: None,
        updated_at_ms: Some(NOW - 500),
    };
    let billing = TaskRecoveryView {
        handler: HandlerKind::Human {
            reason: HumanDecisionReason::ReconcileBilling {},
        },
        phase: RecoveryPhase::Clear {},
        attempts: Vec::new(),
        billing_reconciliation: Some(BillingReconciliationAlert {
            task_id: 3,
            bill_count: 2,
            total_usd: "0.60".to_string(),
            reason: "upstream billed 2 distinct charges".to_string(),
            preserved_bills: vec![
                TaskChargeRecord {
                    task_id: 3,
                    execution_id: "exec_a".to_string(),
                    message_id: "m1".to_string(),
                    model: "claude-sonnet-4-6".to_string(),
                    usd: "0.30".to_string(),
                    at_ms: NOW - 3_000,
                },
                TaskChargeRecord {
                    task_id: 3,
                    execution_id: "exec_b".to_string(),
                    message_id: "m2".to_string(),
                    model: "claude-sonnet-4-6".to_string(),
                    usd: "0.30".to_string(),
                    at_ms: NOW - 1_000,
                },
            ],
        }),
        updated_at_ms: Some(NOW - 200),
    };
    (scheduled, verify, billing)
}

#[test]
fn home_distinguishes_auto_retry_from_human_decisions_and_suppresses_duplicate_dead_letter() {
    let mut input = inputs(healthy_supervisor());
    let retry_at = NOW + 45_000;
    let (scheduled_view, verify_view, billing_view) = sample_views(retry_at);

    input.missions = Ok(json!({
        "missions": [{
            "id": 1,
            "mission_name": "Alpha",
            "state": "active",
            "tasks": [
                {
                    "id": 1,
                    "task_title": "Auto retrying task",
                    "state": "delivered",
                    "updated_at_ms": NOW - 1_000,
                    "recovery": scheduled_view,
                },
                {
                    "id": 2,
                    "task_title": "Unknown outcome task",
                    "state": "delivered",
                    "updated_at_ms": NOW - 500,
                    "recovery": verify_view,
                },
                {
                    "id": 3,
                    "task_title": "Double billed task",
                    "state": "reported",
                    "updated_at_ms": NOW - 200,
                    "recovery": billing_view,
                },
                {
                    "id": 4,
                    "task_title": "Landed double billed task",
                    "state": "landed",
                    "updated_at_ms": NOW - 100,
                    "recovery": billing_view,
                },
            ],
        }],
        "residents": [],
        "holds": [],
    }));
    // Raw dead-letter alert for task #1 must be suppressed while task #1 has ScheduledRetry!
    input.alerts = Ok(json!([{
        "key": "remote_agent_dead:agent-00000001",
        "kind": "remote_agent_dead_letter",
        "state": "open",
        "subject": "task #1",
        "text": "task #1 dead-lettered",
        "fired_at_ms": NOW - 1_000,
        "evidence": {"task": 1, "command": "spawn task restart --id 1"},
    }]));

    let home = build(&input);

    // 1. In-flight tasks carry explicit handler + next_retry_at_ms on Home.
    let in_flight = &home.missions.items[0].in_flight;
    let t1 = in_flight.iter().find(|t| t.task_id == Some(1)).expect("t1");
    assert_eq!(t1.next_retry_at_ms, Some(retry_at));
    assert!(matches!(t1.handler, Some(HandlerKind::AutoRetry { .. })));

    // 2. ScheduledRetry is `know` (not crying wolf as `act`), and raw dead-letter alert is folded out!
    assert!(
        !home
            .action_required
            .items
            .iter()
            .any(|item| matches!(&item.subject, ActionSubject::Alert { alert_kind, .. } if alert_kind == "remote_agent_dead_letter")),
        "raw dead-letter alert for auto-retrying task #1 must be folded"
    );
    let rec1 = home
        .action_required
        .items
        .iter()
        .find(|item| item.key == "task_recovery:1:scheduled_retry")
        .expect("scheduled_retry item");
    assert_eq!(rec1.tone, ActionTone::Know);

    // 3. NeedsVerification requires human `act`; non-terminal InfoOnly ReconcileBilling
    // is `know` (never stuck in `act` without an action), and terminal task #4 clears off Home.
    assert_eq!(home.action_required.act_count, 1);
    assert_eq!(home.action_required.know_count, 2);
    assert!(home.action_required.items.iter().any(|item| item.key
        == "task_recovery:2:needs_verification"
        && item.tone == ActionTone::Act));
    assert!(home.action_required.items.iter().any(|item| matches!(
        &item.subject,
        ActionSubject::TaskRecovery {
            task_id: 3,
            bill_count: Some(2),
            total_usd: Some(total),
            ..
        } if total == "0.60"
    ) && item.tone == ActionTone::Know));
    assert!(
        !home
            .action_required
            .items
            .iter()
            .any(|item| item.key == "task_recovery:4:reconcile_billing"),
        "terminal task #4 billing audit note must not stay pinned on Home"
    );
}
