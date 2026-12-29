use super::*;
use crate::automation::tz::utc_ms;

#[test]
fn slots_in_window_keeps_sparse_leap_day_slots_beyond_400_days() {
    let tz = TimeZoneSpec::resolve("UTC", None).expect("UTC");
    let cron = CronExpr::parse("0 0 29 2 *").expect("cron");
    let after = utc_ms(2020, 2, 28, 0, 0);
    let until = utc_ms(2024, 3, 1, 0, 0);
    let slots = cron.slots_in_window(&tz, after, until);
    let keys: Vec<&str> = slots.iter().map(|slot| slot.slot_key.as_str()).collect();
    assert!(keys.contains(&"2020-02-29T00:00@UTC"), "{keys:?}");
    assert!(keys.contains(&"2024-02-29T00:00@UTC"), "{keys:?}");
}

#[test]
fn evaluate_interval_guards_extreme_timestamp_differences() {
    let skip = evaluate_interval(1, i64::MIN, i64::MIN, i64::MAX, MisfirePolicy::Skip {}, 0)
        .expect("extreme interval stays representable");
    assert!(skip.to_fire.is_empty());
    assert!(skip.next_due_ms.is_some());

    let late = evaluate_interval(1, i64::MIN, i64::MAX, i64::MAX, MisfirePolicy::Skip {}, 0)
        .expect("max watermark fits");
    assert!(late.to_fire.is_empty());
    assert!(late.next_due_ms.is_some());
}

#[test]
fn evaluate_cron_multi_year_gap_is_bounded_and_fast() {
    let tz = TimeZoneSpec::resolve("UTC", None).expect("UTC");
    let cron = CronExpr::parse("0 * * * *").expect("cron");
    let after = utc_ms(2000, 1, 1, 0, 0);
    let until = utc_ms(2026, 12, 28, 12, 5);
    let started = std::time::Instant::now();
    let skip = evaluate_cron(
        &cron,
        &tz,
        after,
        until,
        MisfirePolicy::Skip {},
        DEFAULT_ON_TIME_GRACE_MS,
    );
    let catch_up = evaluate_cron(
        &cron,
        &tz,
        after,
        until,
        MisfirePolicy::CatchUpOnce {},
        DEFAULT_ON_TIME_GRACE_MS,
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "multi-year gap took {:?}",
        started.elapsed()
    );
    assert!(skip.to_fire.is_empty());
    assert!(skip.skipped_slots.len() <= 1024);
    assert_eq!(catch_up.to_fire.len(), 1);
    assert!(catch_up.to_fire[0].is_catch_up);
    assert_eq!(catch_up.to_fire[0].fire_ms, utc_ms(2026, 12, 28, 12, 0));
    assert!(catch_up.skipped_slots.len() <= 1024);
}

#[test]
fn next_after_handles_min_timestamp_without_overflow() {
    let tz = TimeZoneSpec::resolve("UTC", None).expect("UTC");
    let cron = CronExpr::parse("0 0 1 1 *").expect("cron");
    assert!(cron.next_after(&tz, i64::MIN).is_some());
}

use crate::automation::*;

fn snapshot() -> ProjectBoundarySnapshot {
    ProjectBoundarySnapshot {
        expected_boundary: "b".into(),
        live_boundary: "b".into(),
        mission_state: "active".into(),
        mission_availability: MissionAvailability::Runnable,
    }
}

#[test]
fn paid_auth_expiry_and_cap_apply_even_to_subscription_triggers() {
    let expired = PaidUsageAuth::Authorized {
        max_usd_micros: 100_000,
        grant_id: "g".into(),
        expires_at_ms: Some(1_000),
    };
    assert!(matches!(
        evaluate_boundary_and_paid_auth(
            &AutomationState::Active {},
            &snapshot(),
            &expired,
            0,
            UsageBillingMode::Subscription,
            1_000,
        ),
        BoundaryVerdict::Denied { ref code, .. } if code == "paid_auth_expired"
    ));
    let capped = PaidUsageAuth::Authorized {
        max_usd_micros: 100_000,
        grant_id: "g".into(),
        expires_at_ms: None,
    };
    assert!(matches!(
        evaluate_boundary_and_paid_auth(
            &AutomationState::Active {},
            &snapshot(),
            &capped,
            100_000,
            UsageBillingMode::Subscription,
            0,
        ),
        BoundaryVerdict::Denied { ref code, .. } if code == "paid_cap_exceeded"
    ));
    assert!(matches!(
        evaluate_boundary_and_paid_auth(
            &AutomationState::Active {},
            &snapshot(),
            &capped,
            80_000,
            UsageBillingMode::Paid {
                estimated_usd_micros: 20_001,
            },
            0,
        ),
        BoundaryVerdict::Denied { ref code, .. } if code == "paid_cap_exceeded"
    ));
    assert_eq!(
        evaluate_boundary_and_paid_auth(
            &AutomationState::Active {},
            &snapshot(),
            &PaidUsageAuth::SubscriptionOnly {},
            0,
            UsageBillingMode::Subscription,
            0,
        ),
        BoundaryVerdict::Allowed {}
    );
    assert!(matches!(
        evaluate_boundary_and_paid_auth(
            &AutomationState::Active {},
            &snapshot(),
            &PaidUsageAuth::SubscriptionOnly {},
            0,
            UsageBillingMode::Paid {
                estimated_usd_micros: 1,
            },
            0,
        ),
        BoundaryVerdict::Denied { ref code, .. } if code == "paid_usage_not_authorized"
    ));
}

#[test]
fn outbound_retry_limit_requires_decision_after_preserved_attempts() {
    let auth = OutboundAuth::PublishAuthorized {
        channel: "sandbox_sink".into(),
        allowed_recipients: vec!["a@example.invalid".into()],
        grant_id: "g".into(),
        expires_at_ms: None,
    };
    let target = DeliveryTarget::OutboundChannel {
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
    };
    let state = OutboundState::OutcomeUnknown {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 0,
        verify_attempts: MAX_OUTBOUND_ATTEMPTS,
    };
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &state,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            0,
        ),
        OutboundDecision::NeedsDecision { .. }
    ));
    let sending = OutboundState::Sending {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 0,
        verify_attempts: 0,
    };
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &sending,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            0,
        ),
        OutboundDecision::SendInFlight { .. }
    ));
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &sending,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS,
        ),
        OutboundDecision::SendAuthorized { .. }
    ));
    let exhausted = OutboundState::Sending {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 0,
        verify_attempts: MAX_OUTBOUND_ATTEMPTS - 1,
    };
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &exhausted,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS,
        ),
        OutboundDecision::NeedsDecision { .. }
    ));
}

#[test]
fn sending_lease_treats_negative_clock_skew_as_expired_and_checks_confirmed_delivery_first() {
    let auth = OutboundAuth::PublishAuthorized {
        channel: "sandbox_sink".into(),
        allowed_recipients: vec!["a@example.invalid".into()],
        grant_id: "g".into(),
        expires_at_ms: None,
    };
    let target = DeliveryTarget::OutboundChannel {
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
    };
    let sending = OutboundState::Sending {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 1_000,
        verify_attempts: 0,
    };
    assert!(matches!(
        decide_outbound_step(&auth, &target, &sending, None, 999),
        OutboundDecision::VerifyBeforeRetry { .. }
    ));
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &sending,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            999,
        ),
        OutboundDecision::SendAuthorized { .. }
    ));
    let confirmed = OutboundVerifyOutcome::ConfirmedDelivered {
        receipt_id: "rcpt-1".into(),
    };
    assert_eq!(
        decide_outbound_step(&auth, &target, &sending, Some(&confirmed), 1_000),
        OutboundDecision::AlreadyDelivered {
            receipt_id: "rcpt-1".into()
        }
    );
}
