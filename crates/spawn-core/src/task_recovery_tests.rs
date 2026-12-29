use std::path::PathBuf;

use super::*;
use crate::node_proto::codec::sha256_hex;
use crate::task_recovery_verified::{
    SpawnTaskRecoveryAimdAuthCause as VerifiedAuthCause,
    SpawnTaskRecoveryAimdRetryGateDecision as VerifiedRetryGateDecision,
    spawn_task_recovery_aimd_aimd_cap_clamp, spawn_task_recovery_aimd_aimd_step_on_success,
    spawn_task_recovery_aimd_aimd_step_on_throttle, spawn_task_recovery_aimd_clamp_cooldown_ms,
    spawn_task_recovery_aimd_decide_auto_retry, spawn_task_recovery_aimd_should_trigger_reauth,
};

const I64_EDGES: [i64; 12] = [
    i64::MIN,
    -MAX_COOLDOWN_MS - 1,
    -1,
    0,
    1,
    MIN_RATE_LIMIT_MS - 1,
    MIN_RATE_LIMIT_MS,
    DEFAULT_RATE_LIMIT_MS,
    DEFAULT_QUOTA_COOLDOWN_MS,
    MAX_COOLDOWN_MS - 1,
    MAX_COOLDOWN_MS,
    i64::MAX,
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn cairn_task_recovery_aimd_proof_sha256_matches_source_and_rust_artifact() {
    let root = repo_root();
    let proof_raw = std::fs::read_to_string(root.join("spec/cairn/task_recovery_aimd.proof.json"))
        .expect("proof");
    let proof: serde_json::Value = serde_json::from_str(&proof_raw).expect("parse proof json");
    assert_eq!(proof["schema"], "cairn.proof.v1");
    assert_eq!(proof["extern_policy"], "require_real");
    assert_eq!(proof["emitted_targets"][0], "rust");
    assert_eq!(proof["sources"][0]["path"], "task_recovery_aimd.ca");
    assert!(proof["verified_cases"].as_u64().unwrap_or(0) >= 900);

    let ca_bytes = std::fs::read(root.join("spec/cairn/task_recovery_aimd.ca")).expect("read .ca");
    let want_ca = proof["sources"][0]["sha256"]
        .as_str()
        .expect("source sha256");
    assert_eq!(
        sha256_hex(&ca_bytes),
        want_ca,
        "spec/cairn/task_recovery_aimd.ca drifted from task_recovery_aimd.proof.json"
    );

    let rs_bytes = std::fs::read(root.join("crates/spawn-core/src/task_recovery_verified.rs"))
        .expect("read generated rust");
    let want_rs = proof["rust_sha256"].as_str().expect("rust_sha256");
    assert_eq!(
        sha256_hex(&rs_bytes),
        want_rs,
        "task_recovery_verified.rs drifted from task_recovery_aimd.proof.json"
    );
}

#[test]
fn task_recovery_aimd_clamp_cooldown_ms_boundaries_and_constants_hold() {
    let clamp = spawn_task_recovery_aimd_clamp_cooldown_ms;
    assert_eq!(MIN_RATE_LIMIT_MS, 1_000);
    assert_eq!(DEFAULT_RATE_LIMIT_MS, 30_000);
    assert_eq!(DEFAULT_QUOTA_COOLDOWN_MS, 1_800_000);
    assert_eq!(MAX_COOLDOWN_MS, 86_400_000);

    assert_eq!(
        clamp(0, MIN_RATE_LIMIT_MS, MIN_RATE_LIMIT_MS, MAX_COOLDOWN_MS),
        MIN_RATE_LIMIT_MS
    );
    assert_eq!(
        clamp(0, MIN_RATE_LIMIT_MS, DEFAULT_RATE_LIMIT_MS, MAX_COOLDOWN_MS),
        DEFAULT_RATE_LIMIT_MS
    );
    assert_eq!(
        clamp(0, 1, DEFAULT_QUOTA_COOLDOWN_MS, MAX_COOLDOWN_MS),
        DEFAULT_QUOTA_COOLDOWN_MS
    );
    assert_eq!(
        clamp(i64::MIN, MIN_RATE_LIMIT_MS, 0, MAX_COOLDOWN_MS),
        MIN_RATE_LIMIT_MS
    );
    assert_eq!(
        clamp(-1, MIN_RATE_LIMIT_MS, 0, MAX_COOLDOWN_MS),
        MIN_RATE_LIMIT_MS
    );
    assert_eq!(
        clamp(MIN_RATE_LIMIT_MS, MIN_RATE_LIMIT_MS, 0, MAX_COOLDOWN_MS),
        MIN_RATE_LIMIT_MS
    );
    assert_eq!(
        clamp(i64::MAX, MIN_RATE_LIMIT_MS, 0, MAX_COOLDOWN_MS),
        MAX_COOLDOWN_MS
    );
    assert_eq!(clamp(0, 5, 100, 2), 2);
    assert_eq!(clamp(7, 3, 0, 2), 2);

    for raw in I64_EDGES {
        for min in [1_i64, MIN_RATE_LIMIT_MS, DEFAULT_RATE_LIMIT_MS] {
            for default in [min, DEFAULT_RATE_LIMIT_MS, DEFAULT_QUOTA_COOLDOWN_MS] {
                let got = clamp(raw, min, default, MAX_COOLDOWN_MS);
                let base = if raw == 0 { default } else { raw };
                assert_eq!(got, base.clamp(min, MAX_COOLDOWN_MS));
                assert!(got >= min);
                assert!(got <= MAX_COOLDOWN_MS);
            }
        }
    }
}

#[test]
fn task_recovery_cooldown_helpers_match_legacy_formulas() {
    for now in [i64::MIN, -1_000, 0, 1_000, i64::MAX - 10, i64::MAX] {
        let rate_hints = [
            None,
            Some(i64::MIN),
            Some(-1),
            Some(0),
            Some(1),
            Some(MIN_RATE_LIMIT_MS - 1),
            Some(MIN_RATE_LIMIT_MS),
            Some(DEFAULT_RATE_LIMIT_MS),
            Some(MAX_COOLDOWN_MS),
            Some(MAX_COOLDOWN_MS + 1),
            Some(i64::MAX),
        ];
        for hint in rate_hints {
            let fault = RemoteFaultKind::RateLimited {
                retry_after_ms: hint,
            };
            let want_delay = hint
                .unwrap_or(DEFAULT_RATE_LIMIT_MS)
                .clamp(MIN_RATE_LIMIT_MS, MAX_COOLDOWN_MS);
            assert_eq!(
                cooldown_until_ms(&fault, now),
                Some(now.saturating_add(want_delay)),
                "rate limit hint={hint:?} now={now}"
            );
        }

        let mut resets = vec![
            None,
            Some(i64::MIN),
            Some(-1),
            Some(0),
            Some(1),
            Some(now.saturating_sub(1)),
            Some(now),
            Some(now.saturating_add(1)),
            Some(now.saturating_add(DEFAULT_QUOTA_COOLDOWN_MS)),
            Some(now.saturating_add(MAX_COOLDOWN_MS - 1)),
            Some(now.saturating_add(MAX_COOLDOWN_MS)),
            Some(now.saturating_add(MAX_COOLDOWN_MS + 1)),
            Some(i64::MAX),
        ];
        resets.sort_unstable();
        resets.dedup();
        for reset in resets {
            let fault = RemoteFaultKind::QuotaExhausted { reset_at_ms: reset };
            let want = reset.filter(|ts| *ts > now).map_or_else(
                || now.saturating_add(DEFAULT_QUOTA_COOLDOWN_MS),
                |ts| ts.min(now.saturating_add(MAX_COOLDOWN_MS)),
            );
            assert_eq!(
                cooldown_until_ms(&fault, now),
                Some(want),
                "quota reset={reset:?} now={now}"
            );
        }
    }

    for attempt in 0..=9 {
        let want = match attempt {
            0 | 1 => 30_000,
            2 => 60_000,
            3 => 120_000,
            4 => 240_000,
            _ => 300_000,
        };
        assert_eq!(bounded_retry_delay_ms(attempt, None), want);
    }
    for hint in I64_EDGES {
        assert_eq!(
            bounded_retry_delay_ms(2, Some(hint)),
            hint.clamp(MIN_RATE_LIMIT_MS, MAX_COOLDOWN_MS)
        );
    }

    assert_eq!(parse_retry_after_ms("", 0), None);
    assert_eq!(parse_retry_after_ms("   ", 0), None);
    assert_eq!(parse_retry_after_ms("0", 0), Some(MIN_RATE_LIMIT_MS));
    assert_eq!(parse_retry_after_ms("-3", 0), Some(MIN_RATE_LIMIT_MS));
    assert_eq!(parse_retry_after_ms("12", 0), Some(12_000));
    assert_eq!(parse_retry_after_ms("86400", 0), Some(MAX_COOLDOWN_MS));
    assert_eq!(
        parse_retry_after_ms(&i64::MAX.to_string(), 0),
        Some(MAX_COOLDOWN_MS)
    );
    assert_eq!(
        parse_retry_after_ms("1970-01-01T00:00:00Z", 0),
        Some(MIN_RATE_LIMIT_MS)
    );
    assert_eq!(parse_retry_after_ms("1970-01-01T00:00:02Z", 0), Some(2_000));
    assert_eq!(
        parse_retry_after_ms("1970-01-01T00:00:00Z", 50_000),
        Some(MIN_RATE_LIMIT_MS)
    );
}

#[test]
fn task_recovery_aimd_cap_and_steps_match_legacy_arithmetic() {
    let cap_clamp = spawn_task_recovery_aimd_aimd_cap_clamp;
    for (cap, want) in [
        (i64::MIN, 1),
        (-1, 1),
        (0, 1),
        (1, 1),
        (2, 2),
        (12, 12),
        (63, 63),
        (64, 64),
        (65, 64),
        (i64::MAX, 64),
    ] {
        assert_eq!(cap_clamp(cap), want, "cap={cap}");
        assert!((1..=64).contains(&cap_clamp(cap)));
    }
    assert_eq!(DEFAULT_POOL_ADMISSION_CAP, 12);
    assert_eq!(MAX_POOL_ADMISSION_CAP, 64);

    for cap in [1_u32, 2, 3, 12, 63, 64, 65, 200, u32::MAX] {
        let tracker = PoolTracker::with_cap(cap);
        assert_eq!(
            tracker.cap,
            u32::try_from(cap_clamp(i64::from(cap))).unwrap_or(1)
        );
        assert!((1..=MAX_POOL_ADMISSION_CAP).contains(&tracker.cap));
        assert_eq!(tracker.cap, cap.clamp(1, MAX_POOL_ADMISSION_CAP));
    }

    let success = spawn_task_recovery_aimd_aimd_step_on_success;
    for cap in [1_i64, 2, 3, 12, 63, 64] {
        for admitted in [0_i64, 1, 2, 3, 11, 12, 13, 62, 63, 64, 65, 100, i64::MAX] {
            let got = success(admitted, cap);
            assert_eq!(got, admitted.saturating_add(1).min(cap));
            assert!((1..=cap).contains(&got));
            assert!((1..=64).contains(&cap));
        }
    }
    for cap in [i64::MIN, -1, 0, 65, 100, i64::MAX] {
        for admitted in [i64::MIN, -1, 0, 1, 63, 64, 65, 100_000, i64::MAX] {
            let got = success(admitted, cap);
            assert!((1..=64).contains(&got));
            assert!(got <= cap_clamp(cap));
        }
    }

    let throttle = spawn_task_recovery_aimd_aimd_step_on_throttle;
    for cap in [1_i64, 2, 3, 12, 63, 64] {
        for admitted in [
            0_i64,
            1,
            2,
            3,
            4,
            5,
            8,
            15,
            16,
            24,
            25,
            63,
            64,
            65,
            127,
            128,
            129,
            200,
            i64::MAX,
        ] {
            let got = throttle(admitted, cap);
            assert_eq!(got, (admitted / 2).max(1).min(cap));
            assert!((1..=cap).contains(&got));
            assert!((1..=64).contains(&cap));
        }
    }
    for cap in [i64::MIN, -1, 0, 65, 100, i64::MAX] {
        for admitted in [i64::MIN, -1, 0, 1, 2, 3, 64, 128, 129, 1_000, i64::MAX] {
            let got = throttle(admitted, cap);
            assert!((1..=64).contains(&got));
            assert!(got <= cap_clamp(cap));
        }
    }
}

#[test]
fn task_recovery_pool_tracker_aimd_fold_matches_verified_steps() {
    let throttle = spawn_task_recovery_aimd_aimd_step_on_throttle;
    let success = spawn_task_recovery_aimd_aimd_step_on_success;
    let cooled = |pool: &str, until_ms: i64| QuotaPoolEvent::Cooled {
        pool_id: pool.to_string(),
        cooling_until_ms: until_ms,
        reason: "rate_limited".to_string(),
    };

    let mut tracker = PoolTracker::with_cap(8);
    let mut expected = 8_i64;
    for (step, want) in [4_u32, 2, 1, 1, 1, 1, 1].into_iter().enumerate() {
        tracker.apply(&cooled(
            "pool-aimd",
            1_000 + i64::try_from(step).unwrap_or(0),
        ));
        let pool = tracker.get("pool-aimd").expect("pool");
        expected = throttle(expected, 8);
        assert_eq!(i64::from(pool.admitted), expected);
        assert_eq!(pool.admitted, want);
        assert!((1..=pool.cap).contains(&pool.admitted));
        assert!((1..=MAX_POOL_ADMISSION_CAP).contains(&pool.cap));
    }

    let mut ramp = PoolTracker::with_cap(3);
    ramp.apply(&cooled("pool-ramp", 1));
    let mut expected = 1_i64;
    for _ in 0..5 {
        ramp.apply(&QuotaPoolEvent::Succeeded {
            pool_id: "pool-ramp".into(),
        });
        let pool = ramp.get("pool-ramp").expect("pool");
        expected = success(expected, 3);
        assert_eq!(i64::from(pool.admitted), expected);
        assert!((1..=pool.cap).contains(&pool.admitted));
        assert_eq!(pool.consecutive_401, 0);
    }
    assert_eq!(ramp.get("pool-ramp").expect("pool").admitted, 3);
    assert_eq!(ramp.get("pool-ramp").expect("pool").cap, 3);

    let mut wide = PoolTracker::with_cap(u32::MAX);
    wide.apply(&cooled("pool-wide", 1));
    let pool = wide.get("pool-wide").expect("pool");
    assert_eq!(pool.cap, MAX_POOL_ADMISSION_CAP);
    assert_eq!(pool.admitted, 32);
}

#[test]
fn task_recovery_reauth_gate_single_fire_matrix_and_tracker_parity() {
    for cause in [VerifiedAuthCause::Revoked, VerifiedAuthCause::Http401] {
        for count in [i64::MIN, -1, 0, 1, 2, 3, i64::MAX] {
            for already_pending in [false, true] {
                let got =
                    spawn_task_recovery_aimd_should_trigger_reauth(cause, count, already_pending);
                let want = if already_pending {
                    false
                } else {
                    match cause {
                        VerifiedAuthCause::Revoked => true,
                        VerifiedAuthCause::Http401 => count >= 2,
                    }
                };
                assert_eq!(got, want);
                if already_pending {
                    assert!(!got);
                }
                if got {
                    assert!(!already_pending);
                }
            }
        }
    }
    assert_eq!(CONSECUTIVE_401_REAUTH_THRESHOLD, 2);
    assert!(VerifiedAuthCause::from_i32(-1).is_none());
    assert!(VerifiedAuthCause::from_i32(2).is_none());
    assert_eq!(AuthCause::from_i32(0).expect("revoked").as_i32(), 0);
    assert_eq!(AuthCause::from_i32(1).expect("http401").as_i32(), 1);

    let auth_failed = |cause: AuthFailureCause| QuotaPoolEvent::AuthFailed {
        pool_id: "pool-auth".into(),
        cause,
        at_ms: 1_000,
        reason: "auth".into(),
    };
    let mut tracker = PoolTracker::with_cap(4);
    assert_eq!(
        tracker.apply(&auth_failed(AuthFailureCause::Http401 {})),
        PoolEventOutcome::Updated {}
    );
    assert_eq!(tracker.get("pool-auth").expect("pool").consecutive_401, 1);
    assert!(matches!(
        tracker.apply(&auth_failed(AuthFailureCause::Http401 {})),
        PoolEventOutcome::TriggerReauthOnce { .. }
    ));
    assert_eq!(tracker.get("pool-auth").expect("pool").consecutive_401, 2);
    assert_eq!(
        tracker.apply(&auth_failed(AuthFailureCause::Http401 {})),
        PoolEventOutcome::Updated {}
    );
    assert_eq!(tracker.get("pool-auth").expect("pool").consecutive_401, 3);
    assert_eq!(tracker.get("pool-auth").expect("pool").reauth_triggers, 1);
    assert!(tracker.get("pool-auth").expect("pool").needs_reauth());
    tracker.apply(&QuotaPoolEvent::ReauthCompleted {
        pool_id: "pool-auth".into(),
        by: "operator".into(),
    });
    let pool = tracker.get("pool-auth").expect("pool");
    assert_eq!(pool.consecutive_401, 0);
    assert!(!pool.needs_reauth());

    let mut revoked = PoolTracker::with_cap(4);
    assert!(matches!(
        revoked.apply(&auth_failed(AuthFailureCause::Revoked {})),
        PoolEventOutcome::TriggerReauthOnce {
            cause: AuthFailureCause::Revoked {},
            ..
        }
    ));
    assert_eq!(
        revoked.apply(&auth_failed(AuthFailureCause::Revoked {})),
        PoolEventOutcome::Updated {}
    );
    assert_eq!(
        revoked.apply(&auth_failed(AuthFailureCause::Http401 {})),
        PoolEventOutcome::Updated {}
    );
    assert_eq!(revoked.get("pool-auth").expect("pool").reauth_triggers, 1);
    assert_eq!(revoked.get("pool-auth").expect("pool").consecutive_401, 1);
}

#[test]
fn task_recovery_decide_auto_retry_side_effect_and_budget_matrix() {
    let counts = [i64::MIN, -1, 0, 1, 2, 3, 4, i64::MAX];
    for side_effect_unknown in [false, true] {
        for fault_allows_auto_retry in [false, true] {
            for retries_used in counts {
                for max_retries in counts {
                    let got = decide_auto_retry(
                        side_effect_unknown,
                        fault_allows_auto_retry,
                        retries_used,
                        max_retries,
                    );
                    let emitted = spawn_task_recovery_aimd_decide_auto_retry(
                        side_effect_unknown,
                        fault_allows_auto_retry,
                        retries_used,
                        max_retries,
                    );
                    assert_eq!(got, emitted);
                    let want = if side_effect_unknown {
                        VerifiedRetryGateDecision::RequireVerify
                    } else if !fault_allows_auto_retry {
                        VerifiedRetryGateDecision::RejectNonRetryable
                    } else if retries_used >= max_retries {
                        VerifiedRetryGateDecision::EscalateBudgetExhausted
                    } else {
                        VerifiedRetryGateDecision::AllowAutoRetry
                    };
                    assert_eq!(got, want);
                    if side_effect_unknown {
                        assert_eq!(got, RetryGateDecision::RequireVerify);
                        assert_ne!(got, RetryGateDecision::AllowAutoRetry);
                    }
                    if got == RetryGateDecision::AllowAutoRetry {
                        assert!(!side_effect_unknown);
                        assert!(fault_allows_auto_retry);
                        assert!(retries_used < max_retries);
                    }
                    if fault_allows_auto_retry
                        && !side_effect_unknown
                        && retries_used >= max_retries
                    {
                        assert_eq!(got, RetryGateDecision::EscalateBudgetExhausted);
                    }
                }
            }
        }
    }
    for code in 0..=3 {
        let decision = VerifiedRetryGateDecision::from_i32(code).expect("decision code");
        assert_eq!(decision.as_i32(), code);
    }
    assert!(VerifiedRetryGateDecision::from_i32(-1).is_none());
    assert!(VerifiedRetryGateDecision::from_i32(4).is_none());
    assert_eq!(DEFAULT_MAX_AUTO_RETRIES, 3);
}
