//! Tests for `spawn_core::quota_view` closed ADTs and zero-secret snapshot validation.

use spawn_core::quota_view::{
    BillingTier, ChannelGroup, ChannelState, QuotaExtraSnapshot, QuotaWindowKind,
    is_safe_masked_label, is_valid_account_fp,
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
