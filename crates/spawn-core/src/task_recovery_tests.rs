use super::*;
use crate::node_proto::codec::EMPTY_SHA256;
use crate::node_proto::json::OrderedMap;
use crate::node_proto::result::{
    AUTH_FAILURE, AUTH_REVOKED, AgentReturn, QUOTA_EXHAUSTED, RATE_LIMITED,
};

fn base_meta() -> ResultMeta {
    ResultMeta {
        v: 1,
        job_id: "agent-00000001".to_string(),
        lease_epoch: 1,
        exit_code: None,
        signal: None,
        timed_out: false,
        self_fenced: false,
        seconds: 12,
        verdict_raw: None,
        stdout_bytes: 0,
        log_bytes: 0,
        log_sha256: EMPTY_SHA256.to_string(),
        truncated: None,
        inputs: None,
        env: None,
        wrapper_error: None,
        agent_return: None,
        tmpfs_peak_mb: None,
    }
}

fn zero_return() -> AgentReturn {
    let base = "a".repeat(40);
    AgentReturn {
        base: base.clone(),
        head: base,
        bundle_bytes: 0,
        bundle_sha256: EMPTY_SHA256.to_string(),
        report: String::new(),
    }
}

fn candidate(
    preset_id: &str,
    engine: &str,
    model: &str,
    pool: &str,
    grade: SkillGrade,
    cost_rank: u32,
) -> FailoverCandidate {
    FailoverCandidate {
        preset_id: preset_id.to_string(),
        engine: engine.to_string(),
        model: model.to_string(),
        quota_pool: pool.to_string(),
        grade,
        authorization: CandidateAuth::Authorized {},
        capabilities: vec!["unattended".to_string(), "tools".to_string()],
        context_window_tokens: Some(200_000),
        rpm_limit: Some(60),
        price_per_mtok_micros: Some(3_000_000),
        cost_rank,
        cooling_until_ms: None,
    }
}

#[test]
fn retry_after_parses_delta_seconds_http_date_and_rfc3339() {
    let now = parse_utc_timestamp_ms("2026-12-13T05:00:00Z").unwrap();
    assert_eq!(parse_retry_after_ms("45", now), Some(45_000));
    assert_eq!(parse_retry_after_ms("0", now), Some(MIN_RATE_LIMIT_MS));
    assert_eq!(
        parse_retry_after_ms("2026-12-13T05:02:00Z", now),
        Some(120_000)
    );
    assert_eq!(
        parse_retry_after_ms("Sun, 13 Dec 2026 05:01:30 GMT", now),
        Some(90_000)
    );
    assert_eq!(parse_retry_after_ms("garbage", now), None);
}

#[test]
fn fault_classification_distinguishes_429_quota_auth_and_ordinary_exit() {
    let now = 1_800_000_000_000_i64;

    // 1. Transient 429 with Retry-After=15s
    let mut m429 = base_meta();
    m429.wrapper_error = Some(RATE_LIMITED.to_string());
    m429.env = Some(OrderedMap(vec![(
        "retry_after".to_string(),
        "15".to_string(),
    )]));
    assert_eq!(
        classify_remote_fault(&m429, &FaultHints::default(), now),
        Some(RemoteFaultKind::RateLimited {
            retry_after_ms: Some(15_000)
        })
    );

    // 2. Hard quota exhaustion with reset timestamp
    let mut mquota = base_meta();
    mquota.wrapper_error = Some(QUOTA_EXHAUSTED.to_string());
    mquota.env = Some(OrderedMap(vec![(
        "quota_reset_at_ms".to_string(),
        (now + 600_000).to_string(),
    )]));
    assert_eq!(
        classify_remote_fault(&mquota, &FaultHints::default(), now),
        Some(RemoteFaultKind::QuotaExhausted {
            reset_at_ms: Some(now + 600_000)
        })
    );

    // 3. Auth failure (401 vs revoked)
    let mut m401 = base_meta();
    m401.wrapper_error = Some(AUTH_FAILURE.to_string());
    assert_eq!(
        classify_remote_fault(&m401, &FaultHints::default(), now),
        Some(RemoteFaultKind::AuthFailure {
            auth_cause: AuthFailureCause::Http401 {}
        })
    );
    let mut mrev = base_meta();
    mrev.wrapper_error = Some(AUTH_REVOKED.to_string());
    assert_eq!(
        classify_remote_fault(&mrev, &FaultHints::default(), now),
        Some(RemoteFaultKind::AuthFailure {
            auth_cause: AuthFailureCause::Revoked {}
        })
    );

    // 4. Ordinary non-zero exit with no commits is NEVER misclassified as quota exhaustion!
    let mut mexit = base_meta();
    mexit.exit_code = Some(1);
    mexit.agent_return = Some(zero_return());
    assert_eq!(
        classify_remote_fault(&mexit, &FaultHints::default(), now),
        Some(RemoteFaultKind::ExitNoCommits { exit_code: Some(1) })
    );

    // 5. Unknown side-effect state asks for verification instead of blind replay.
    let mut munknown = base_meta();
    munknown.timed_out = true;
    assert!(matches!(
        classify_remote_fault(&munknown, &FaultHints::default(), now),
        Some(RemoteFaultKind::UnknownSideEffect { .. })
    ));
}

#[test]
fn shared_pool_never_loops_and_peer_admission_enforces_all_caps() {
    let now = 1_800_000_000_000_i64;
    let mut pools = PoolTracker::default();
    pools.apply(&QuotaPoolEvent::Cooled {
        pool_id: "pool-primary".to_string(),
        cooling_until_ms: now + 60_000,
        reason: "quota_exhausted".to_string(),
    });

    let mut shared_sibling = candidate(
        "p-shared",
        "claude",
        "sonnet",
        "pool-primary",
        SkillGrade::L3,
        1,
    );
    shared_sibling.cooling_until_ms = None; // preset itself not marked, but pool IS cooling!

    let mut unauth = candidate("p-unauth", "claude", "sonnet", "pool-b", SkillGrade::L3, 2);
    unauth.authorization = CandidateAuth::Unauthorized {};

    let mut low_ctx = candidate("p-lowctx", "claude", "sonnet", "pool-c", SkillGrade::L3, 3);
    low_ctx.context_window_tokens = Some(32_000);

    let mut low_rpm = candidate("p-lowrpm", "claude", "sonnet", "pool-d", SkillGrade::L3, 4);
    low_rpm.rpm_limit = Some(5);

    let mut expensive = candidate(
        "p-expensive",
        "claude",
        "sonnet",
        "pool-e",
        SkillGrade::L3,
        5,
    );
    expensive.price_per_mtok_micros = Some(20_000_000);

    let mut unknown_price = candidate("p-noprice", "claude", "sonnet", "pool-f", SkillGrade::L3, 6);
    unknown_price.price_per_mtok_micros = None;

    let good = candidate(
        "p-good",
        "codex",
        "gpt-5",
        "pool-independent",
        SkillGrade::L2,
        10,
    );

    let req = CandidateRequirements {
        required_grade: SkillGrade::L2,
        allowed_engines: vec!["claude".to_string(), "codex".to_string()],
        allowed_models: vec!["sonnet".to_string(), "gpt-5".to_string()],
        required_capabilities: vec!["unattended".to_string()],
        min_context_tokens: Some(128_000),
        min_rpm: Some(30),
        max_price_per_mtok_micros: Some(5_000_000),
        exclude_pools: vec!["pool-primary".to_string()],
        exclude_presets: vec!["p-primary".to_string()],
    };

    let all = vec![
        shared_sibling,
        unauth,
        low_ctx,
        low_rpm,
        expensive,
        unknown_price,
        good.clone(),
    ];
    match select_failover_candidate(&all, &req, &pools, now) {
        FailoverSelection::Selected { candidate, skipped } => {
            assert_eq!(candidate.preset_id, "p-good");
            assert_eq!(candidate.quota_pool, "pool-independent");
            assert_eq!(skipped.len(), 6);
            assert!(matches!(
                skipped[0].reason,
                CandidateSkipReason::SharedQuotaPool { .. }
            ));
            assert!(matches!(
                skipped[1].reason,
                CandidateSkipReason::Unauthorized {}
            ));
            assert!(matches!(
                skipped[2].reason,
                CandidateSkipReason::InsufficientContext {}
            ));
            assert!(matches!(
                skipped[3].reason,
                CandidateSkipReason::InsufficientRateLimit {}
            ));
            assert!(matches!(
                skipped[4].reason,
                CandidateSkipReason::ExceedsPriceCap {}
            ));
            assert!(matches!(
                skipped[5].reason,
                CandidateSkipReason::ExceedsPriceCap {}
            ));
        }
        other @ FailoverSelection::AllExhausted { .. } => {
            panic!("expected Selected(p-good), got {other:?}")
        }
    }
}

#[test]
fn revocation_and_consecutive_401s_trigger_reauth_only_once() {
    let mut tracker = PoolTracker::default();
    // First 401 does not trigger yet.
    assert_eq!(
        tracker.apply(&QuotaPoolEvent::AuthFailed {
            pool_id: "pool-a".to_string(),
            cause: AuthFailureCause::Http401 {},
            at_ms: 1000,
            reason: "401 #1".to_string(),
        }),
        PoolEventOutcome::Updated {}
    );
    // Second consecutive 401 triggers re-auth ONCE.
    assert_eq!(
        tracker.apply(&QuotaPoolEvent::AuthFailed {
            pool_id: "pool-a".to_string(),
            cause: AuthFailureCause::Http401 {},
            at_ms: 2000,
            reason: "401 #2".to_string(),
        }),
        PoolEventOutcome::TriggerReauthOnce {
            pool_id: "pool-a".to_string(),
            cause: AuthFailureCause::Http401 {},
        }
    );
    // Third 401 and revocation on the same incident do NOT trigger again.
    assert_eq!(
        tracker.apply(&QuotaPoolEvent::AuthFailed {
            pool_id: "pool-a".to_string(),
            cause: AuthFailureCause::Http401 {},
            at_ms: 3000,
            reason: "401 #3".to_string(),
        }),
        PoolEventOutcome::Updated {}
    );
    assert_eq!(tracker.get("pool-a").unwrap().reauth_triggers, 1);

    // Revocation on a fresh pool triggers immediately ONCE.
    assert_eq!(
        tracker.apply(&QuotaPoolEvent::AuthFailed {
            pool_id: "pool-b".to_string(),
            cause: AuthFailureCause::Revoked {},
            at_ms: 4000,
            reason: "revoked".to_string(),
        }),
        PoolEventOutcome::TriggerReauthOnce {
            pool_id: "pool-b".to_string(),
            cause: AuthFailureCause::Revoked {},
        }
    );
    assert_eq!(
        tracker.apply(&QuotaPoolEvent::AuthFailed {
            pool_id: "pool-b".to_string(),
            cause: AuthFailureCause::Revoked {},
            at_ms: 5000,
            reason: "revoked again".to_string(),
        }),
        PoolEventOutcome::Updated {}
    );
    assert_eq!(tracker.get("pool-b").unwrap().reauth_triggers, 1);
}

#[test]
fn scheduled_retry_wakes_once_and_stops_on_takeover_or_cancel() {
    let t0 = 10_000;
    let retry_at = t0 + 30_000;
    let events = vec![TaskRecoveryEvent::RetryScheduled {
        task_id: 7,
        record: RecoveryAttemptRecord {
            attempt: 1,
            job_id: "job-1".to_string(),
            at_ms: t0,
            engine: Some("claude".to_string()),
            model: Some("sonnet".to_string()),
            preset_id: Some("p1".to_string()),
            quota_pool: Some("pool-1".to_string()),
            outcome: AttemptOutcome::RateLimited {},
            reason: "429 Retry-After 30s".to_string(),
            fallback_to_preset: None,
            fallback_to_pool: None,
            next_retry_at_ms: Some(retry_at),
        },
        max_attempts: 3,
        next_retry_at_ms: retry_at,
        wake_seq: 1,
        fault: RemoteFaultKind::RateLimited {
            retry_after_ms: Some(30_000),
        },
    }];

    let mut state = TaskRecoveryState::fold(&events);
    // Not due before retry_at.
    assert_eq!(state.due_wake_seq("delivered", true, retry_at - 1), None);
    // Stopped immediately when mission paused or task cancelled.
    assert_eq!(state.due_wake_seq("delivered", false, retry_at), None);
    assert_eq!(state.due_wake_seq("cancelled", true, retry_at), None);
    // Due once at retry_at.
    assert_eq!(state.due_wake_seq("delivered", true, retry_at), Some(1));

    // Consuming wake #1 prevents double wake.
    state.apply(&TaskRecoveryEvent::WakeConsumed {
        task_id: 7,
        wake_seq: 1,
        new_job_id: "job-2".to_string(),
        at_ms: retry_at,
        preset_id: Some("p1".to_string()),
        quota_pool: Some("pool-1".to_string()),
    });
    assert_eq!(state.due_wake_seq("delivered", true, retry_at + 1000), None);

    // Human takeover stops any future retry immediately.
    let mut taken_over = TaskRecoveryState::fold(&events);
    taken_over.apply(&TaskRecoveryEvent::ControlStopped {
        task_id: 7,
        stop_reason: RecoveryStopReason::HumanTakeover {},
        by: "owner".to_string(),
        at_ms: t0 + 1000,
        reason: "operator took over".to_string(),
    });
    assert_eq!(
        taken_over.due_wake_seq("delivered", true, retry_at + 5000),
        None
    );
}

#[test]
fn duplicate_upstream_charges_preserve_both_bills_and_flag_reconciliation() {
    let bills = vec![
        TaskChargeRecord {
            task_id: 42,
            execution_id: "exec_job-1".to_string(),
            message_id: "msg_a".to_string(),
            model: "claude-sonnet-4-6".to_string(),
            usd: "0.30".to_string(),
            at_ms: 1000,
        },
        TaskChargeRecord {
            task_id: 42,
            execution_id: "exec_job-2".to_string(),
            message_id: "msg_b".to_string(),
            model: "claude-sonnet-4-6".to_string(),
            usd: "0.30".to_string(),
            at_ms: 2000,
        },
    ];
    let alert = detect_duplicate_charges(42, &bills, true).expect("reconciliation flagged");
    assert_eq!(alert.bill_count, 2);
    assert_eq!(alert.total_usd, "0.60");
    assert_eq!(alert.preserved_bills.len(), 2);
    assert_eq!(alert.preserved_bills[0].message_id, "msg_a");
    assert_eq!(alert.preserved_bills[1].message_id, "msg_b");
}

fn charge(task_id: i64, execution: &str, message: &str, usd: &str, at_ms: i64) -> TaskChargeRecord {
    TaskChargeRecord {
        task_id,
        execution_id: execution.to_string(),
        message_id: message.to_string(),
        model: "claude-sonnet-4-6".to_string(),
        usd: usd.to_string(),
        at_ms,
    }
}

#[test]
fn normal_multi_execution_task_without_recovery_never_flags() {
    // Ordinary `revise` rework / manual restart yields several executions
    // with many chat turns but ZERO recovery events: never a failover charge.
    let bills = vec![
        charge(7, "exec_1", "turn_1", "0.10", 1_000),
        charge(7, "exec_1", "turn_2", "0.20", 2_000),
        charge(7, "exec_2", "turn_3", "0.15", 3_000),
        charge(7, "exec_2", "turn_4", "0.25", 4_000),
    ];
    assert_eq!(detect_duplicate_charges(7, &bills, false), None);
}

#[test]
fn post_recovery_aggregates_many_turns_to_one_summary_per_execution() {
    // Two billed executions after failover, each with multiple chat turns.
    // The alert must count executions (2), not per-message rows (4), and sum
    // each execution's USD while keeping the latest timestamp and the first
    // representative message/model.
    let bills = vec![
        charge(9, "exec_primary", "p_msg_1", "0.10", 1_000),
        charge(9, "exec_primary", "p_msg_2", "0.20", 2_000),
        charge(9, "exec_failover", "f_msg_1", "0.05", 3_000),
        charge(9, "exec_failover", "f_msg_2", "0.15", 4_000),
    ];
    let alert = detect_duplicate_charges(9, &bills, true).expect("reconciliation flagged");
    assert_eq!(alert.bill_count, 2);
    assert_eq!(alert.total_usd, "0.50");
    assert_eq!(alert.preserved_bills.len(), 2);

    let primary = &alert.preserved_bills[0];
    assert_eq!(primary.execution_id, "exec_primary");
    assert_eq!(primary.message_id, "p_msg_1");
    assert_eq!(primary.model, "claude-sonnet-4-6");
    assert_eq!(primary.usd, "0.30");
    assert_eq!(primary.at_ms, 2_000);

    let failover = &alert.preserved_bills[1];
    assert_eq!(failover.execution_id, "exec_failover");
    assert_eq!(failover.message_id, "f_msg_1");
    assert_eq!(failover.usd, "0.20");
    assert_eq!(failover.at_ms, 4_000);
}

#[test]
fn post_recovery_single_billed_execution_with_many_turns_returns_none() {
    // Recovery happened but only one execution was actually billed: many chat
    // turns inside it are one bill stream, not a cross-failover double charge.
    let bills = vec![
        charge(11, "exec_only", "m1", "0.10", 1_000),
        charge(11, "exec_only", "m2", "0.20", 2_000),
        charge(11, "exec_only", "m3", "0.30", 3_000),
    ];
    assert_eq!(detect_duplicate_charges(11, &bills, true), None);
}

#[test]
fn detector_ignores_zero_or_negative_usd_and_other_tasks() {
    let bills = vec![
        charge(12, "exec_a", "a1", "0.30", 1_000),
        charge(12, "exec_b", "b1", "0.00", 2_000),
        charge(12, "exec_c", "c1", "-0.50", 3_000),
        charge(99, "exec_other", "o1", "0.90", 4_000),
    ];
    // Only one positive billed execution for task 12 -> no reconciliation.
    assert_eq!(detect_duplicate_charges(12, &bills, true), None);
}
