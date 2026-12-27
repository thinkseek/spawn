//! Tests for `spawn_core::quota_view` closed ADTs and zero-secret snapshot validation.

use spawn_core::quota_view::{
    BillingTier, ChannelGroup, ChannelState, QuotaExtraSnapshot, QuotaWindowKind, UnifiedChannel,
    classify_billing_tier, classify_channel_group, is_safe_masked_label, is_valid_account_fp,
    summarize_channels,
};

#[test]
fn extra_snapshot_rejects_emails_bad_fps_and_secret_prefixes() {
    let mut snap: QuotaExtraSnapshot = serde_json::from_str(
        r#"{
        "schema_version": 1,
        "source": "vultr-astergate",
        "generated_at_ms": 1700000000000,
        "accounts": [{
            "provider": "codex",
            "family": "codex",
            "account_fp": "0123456789abcdef",
            "account_label": "q1***",
            "group": "frontier_core",
            "billing_tier": "fixed_subscription",
            "state": "active",
            "active_schedulable": true,
            "windows": [{"kind": "weekly", "remaining_pct": 17, "reset_at_ms": 1700500000000}]
        }]
    }"#,
    )
    .expect("valid snapshot");
    assert!(snap.is_valid());
    assert_eq!(snap.accounts[0].group, ChannelGroup::FrontierCore {});
    assert_eq!(
        snap.accounts[0].billing_tier,
        BillingTier::FixedSubscription {}
    );
    assert_eq!(snap.accounts[0].state, ChannelState::Active {});
    assert_eq!(snap.accounts[0].windows[0].kind, QuotaWindowKind::Weekly {});

    snap.accounts[0].account_label = "q1@gmail.com".into();
    assert!(!snap.is_valid());
    snap.accounts[0].account_label = "q1***".into();
    snap.accounts[0].account_fp = "ABCDEF0123456789".into();
    assert!(!snap.is_valid());
    snap.accounts[0].account_fp = "0123456789abcdef".into();
    snap.accounts[0].windows[0].remaining_pct = 101;
    assert!(!snap.is_valid());
    snap.accounts[0].windows[0].remaining_pct = 17;
    snap.accounts[0].note = Some("ops@example.com".into());
    assert!(!snap.is_valid());

    assert!(!is_valid_account_fp("not-hex"));
    assert!(!is_safe_masked_label("sk-secret"));
    assert!(!is_safe_masked_label("Bearer abc"));
    assert!(is_safe_masked_label("q1***"));
}

#[test]
fn extra_snapshot_denies_unknown_fields() {
    let raw = r#"{
        "schema_version": 1,
        "source": "vultr-astergate",
        "generated_at_ms": 1700000000000,
        "token": "leak"
    }"#;
    assert!(serde_json::from_str::<QuotaExtraSnapshot>(raw).is_err());
}

fn mk_channel(
    id: &str,
    group: ChannelGroup,
    billing_tier: BillingTier,
    state: ChannelState,
    active_schedulable: bool,
    weekly_pct: Option<u8>,
) -> UnifiedChannel {
    UnifiedChannel {
        id: id.into(),
        group,
        billing_tier,
        state,
        provider: "p".into(),
        family: "f".into(),
        label: id.into(),
        account_fp: None,
        shared_nodes: vec!["n252".into()],
        counted_once: true,
        active_schedulable,
        weekly_pct,
        five_hour_pct: None,
        weekly_reset_at_ms: Some(9_000),
        five_hour_reset_at_ms: None,
        last_probed_ms: 1_000,
        note: None,
    }
}

#[test]
fn summarize_isolates_active_remaining_from_standby_and_external() {
    let list = vec![
        mk_channel(
            "agy-q1",
            ChannelGroup::FrontierCore {},
            BillingTier::FixedSubscription {},
            ChannelState::Active {},
            true,
            Some(30),
        ),
        mk_channel(
            "agy-an",
            ChannelGroup::FrontierCore {},
            BillingTier::FixedSubscription {},
            ChannelState::Active {},
            true,
            Some(84),
        ),
        mk_channel(
            "codex-q1",
            ChannelGroup::FrontierCore {},
            BillingTier::FixedSubscription {},
            ChannelState::Active {},
            true,
            Some(17),
        ),
        mk_channel(
            "codex-te",
            ChannelGroup::FrontierCore {},
            BillingTier::ExternalKey {},
            ChannelState::Active {},
            false,
            Some(23),
        ),
        mk_channel(
            "xai",
            ChannelGroup::Other {},
            BillingTier::FixedSubscription {},
            ChannelState::StandbyDisabled {},
            false,
            Some(89),
        ),
        mk_channel(
            "super-relay",
            ChannelGroup::Other {},
            BillingTier::InternalFree {},
            ChannelState::Active {},
            true,
            None,
        ),
    ];
    let s = summarize_channels(&list, vec![]);
    assert_eq!(s.active_weekly_pct, Some(43.7));
    assert_eq!(s.frontier_active_weekly_pct, Some(43.7));
    assert_eq!(s.frontier_all_weekly_pct, Some(38.5));
    assert_eq!(s.other_standby_weekly_pct, Some(89.0));
    assert_eq!(s.other_active_non_pct_count, 1);
    assert_eq!(
        s.bottleneck
            .as_ref()
            .map(|b| (b.id.as_str(), b.remaining_pct)),
        Some(("codex-q1", 17))
    );
    assert_eq!(
        classify_channel_group("google", "gemini"),
        ChannelGroup::FrontierCore {}
    );
    assert_eq!(
        classify_channel_group("xai", "grok"),
        ChannelGroup::Other {}
    );
}

#[test]
fn classify_billing_tier_covers_payg_free_and_external() {
    for (p, m, ext, want) in [
        (
            "claude",
            "model_api/seed-serving",
            false,
            BillingTier::InternalFree {},
        ),
        (
            "claude",
            "deepseek/deepseek-flash",
            false,
            BillingTier::PaygApi {},
        ),
        (
            "claude",
            "kimi-k3-1-pro-261024",
            false,
            BillingTier::PaygApi {},
        ),
        ("", "ark/kimi-k3.1-pro", false, BillingTier::PaygApi {}),
        ("", "ark/kuka-t", false, BillingTier::InternalFree {}),
        ("codex", "gpt-6.3-astra", true, BillingTier::ExternalKey {}),
        (
            "astergate",
            "grok-4.7-build",
            false,
            BillingTier::PaygApi {},
        ),
        (
            "astergate",
            "doubao-seed-2-2-turbo",
            false,
            BillingTier::PaygApi {},
        ),
        (
            "astergate_ext",
            "gpt-6.3-astra",
            true,
            BillingTier::ExternalKey {},
        ),
    ] {
        assert_eq!(classify_billing_tier(p, m, ext), want, "{p} / {m}");
    }
}
