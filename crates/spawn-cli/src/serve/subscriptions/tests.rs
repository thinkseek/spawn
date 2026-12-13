//! Read-only subscription & runtime capacity tests (`serve/subscriptions.rs`).

use super::super::support_tests::{exchange, post};
use super::*;
use serde_json::json;

fn sample_account(account_id: &str, pool_id: Option<&str>, status: &str) -> BudgetAccountSummary {
    BudgetAccountSummary {
        account_id: account_id.to_string(),
        provider: "anthropic".to_string(),
        billing_kind: "subscription".to_string(),
        status: status.to_string(),
        status_reason: (status != "active").then(|| format!("account {status}")),
        pool_id: pool_id.map(str::to_string),
        budget_micro_usd: Some(50_000_000),
        budget_verified: true,
        spent_micro_usd: 1_250_000,
        committed_micro_usd: 0,
        in_flight_reserved_micro_usd: 500_000,
        available_micro_usd: Some(48_250_000),
        updated_at_ms: 1_000_000,
    }
}

fn unavailable_keep() -> KeepRead {
    KeepRead::Unavailable("no agent in tests".to_string())
}

#[test]
fn a_masked_account_keeps_no_raw_identifier() {
    assert_eq!(mask_account("alice@example.com"), "a***@example.com");
    assert_eq!(mask_account("abcdef"), "ab***f");
    assert_eq!(mask_account("abc"), "***");
    assert!(!mask_account("alice@example.com").contains("alice"));
}

#[test]
fn keep_clock_skew_makes_the_source_unavailable() {
    let now = 1_000_000_000;
    let keep = KeepRead::State {
        state: KeepState {
            node: "n252".to_string(),
            mode: "connected".to_string(),
            last_contact: None,
            held: Vec::new(),
        },
        last_contact_ms: Some(now - KEEP_STALE_MS - 1),
    };
    let source = keep_source(&keep, now, &[]);
    assert_eq!(source["available"], false);
    assert_eq!(source["stale"], true);
    assert_eq!(source["clock_skew_ms"], KEEP_STALE_MS + 1);
    let future = KeepRead::State {
        state: KeepState {
            node: "n252".to_string(),
            mode: "connected".to_string(),
            last_contact: None,
            held: Vec::new(),
        },
        last_contact_ms: Some(now + KEEP_STALE_MS + 1),
    };
    assert_eq!(keep_source(&future, now, &[])["stale"], true);
}

#[test]
fn a_shared_pool_is_counted_once() {
    let now = 1_000_000;
    let keep = KeepRead::State {
        state: KeepState {
            node: "n252".to_string(),
            mode: "connected".to_string(),
            last_contact: None,
            held: vec![
                KeepHeld {
                    lease: KeepLease {
                        lease_id: "kl_1".to_string(),
                        entry_id: "claude-main".to_string(),
                        kind: "claude_cli".to_string(),
                        route: "claude".to_string(),
                        node: "n252".to_string(),
                        session: Some("session_1".to_string()),
                        issued_at: Some("1970-01-01T00:16:30Z".to_string()),
                        expires_at: Some("1970-01-01T00:33:20Z".to_string()),
                    },
                },
                KeepHeld {
                    lease: KeepLease {
                        lease_id: "kl_2".to_string(),
                        entry_id: "claude-main".to_string(),
                        kind: "claude_cli".to_string(),
                        route: "claude".to_string(),
                        node: "n252".to_string(),
                        session: Some("session_2".to_string()),
                        issued_at: Some("1970-01-01T00:16:35Z".to_string()),
                        expires_at: Some("1970-01-01T00:33:25Z".to_string()),
                    },
                },
            ],
        },
        last_contact_ms: Some(now),
    };
    let accounts = vec![
        sample_account("acct-1", Some("anthropic:keep:claude-main"), "active"),
        sample_account("acct-2", Some("anthropic:keep:claude-main"), "active"),
    ];
    let answer = view(&keep, &accounts, &[], now);
    let pools = answer["pools"].as_array().expect("pools");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0]["counted_once"], true);
    assert_eq!(pools[0]["available"], true);
    assert_eq!(pools[0]["source"], "keep+budget");
    assert_eq!(pools[0]["leases_in_use"], 2);
    assert_eq!(pools[0]["accounts"].as_array().map(Vec::len), Some(2));
    assert_eq!(answer["counts"]["pools"], 1);
    assert_eq!(answer["counts"]["available_pools"], 1);
    assert_eq!(answer["counts"]["leases_in_use"], 2);
}

#[test]
fn the_answer_holds_no_credential_shaped_field() {
    let now = 1_000_000;
    let accounts = vec![sample_account("alice@example.com", None, "active")];
    let answer = view(&unavailable_keep(), &accounts, &[], now);
    let text = answer.to_string();
    for forbidden in [
        "\"api_key\":",
        "\"apikey\":",
        "\"secret\":",
        "\"token\":",
        "\"password\":",
        "\"credential\":",
        "\"authorization\":",
    ] {
        assert!(
            !text.to_ascii_lowercase().contains(forbidden),
            "{forbidden} must not appear: {text}"
        );
    }
    assert!(text.contains("a***@example.com"));
    assert!(!text.contains("alice@example.com"));
}

#[test]
fn keep_state_parses_leases_and_times() {
    let state: KeepState = serde_json::from_str(
        r#"{"node":"n252","mode":"connected","last_contact":"2026-12-13T01:54:22.941577214Z",
            "held":[{"lease":{"lease_id":"kl_e4","entry_id":"agy-neon-2","kind":"agy_cli",
            "generation":2,"route":"agy","node":"n252","session":"agent-2f",
            "issued_at":"2026-12-13T01:35:49.004768558Z",
            "expires_at":"2026-12-13T01:58:18.847855374Z"},"dir":"/run/x"}]}"#,
    )
    .expect("state");
    assert_eq!(state.mode, "connected");
    assert_eq!(
        state.last_contact.as_deref().and_then(parse_rfc3339_ms),
        Some(1_797_126_862_941)
    );
    let lease = &state.held[0].lease;
    assert_eq!(lease_provider(lease), "google");
    assert_eq!(
        keep_pool("google", &lease.entry_id),
        "google:keep:agy-neon-2"
    );
}

#[test]
fn rfc3339_reads_offsets_and_rejects_other_shapes() {
    assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01.5Z"), Some(1_500));
    assert_eq!(
        parse_rfc3339_ms("2026-12-13T01:54:22.941577214Z"),
        Some(1_797_126_862_941)
    );
    assert_eq!(
        parse_rfc3339_ms("2026-12-13T02:54:22.941+01:00"),
        Some(1_797_126_862_941)
    );
    assert_eq!(
        parse_rfc3339_ms("2024-02-29T23:59:59Z"),
        Some(1_709_251_199_000)
    );
    assert_eq!(parse_rfc3339_ms("2024-13-01T00:00:00Z"), None);
    assert_eq!(parse_rfc3339_ms("not a time"), None);
}

/// `GET /api/subscriptions` is strictly read-only runtime truth; `POST` on it
/// is 405 and the retired fake CRUD write routes return 404.
#[test]
fn the_subscription_routes_answer_and_hold_no_credential() {
    let headers = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n";
    let read = exchange(
        Some("secret"),
        "",
        None,
        &format!("GET /api/subscriptions HTTP/1.1\r\n{headers}Connection: close\r\n\r\n"),
    );
    assert_eq!(read.status, 200, "{:?}", read.body);
    assert_eq!(read.body["read_only"], json!(true));
    assert!(read.body["keep"].is_object());
    assert!(read.body["accounts"].is_array());
    assert!(read.body["pools"].is_array());
    assert!(read.body["presets"].is_array());
    let text = read.body.to_string();
    for forbidden in ["\"secret\":", "\"token\":", "\"credential\":"] {
        assert!(!text.contains(forbidden), "{forbidden} in {text}");
    }

    let post_self = post(
        Some("secret"),
        "",
        None,
        "/api/subscriptions",
        &format!("{headers}Content-Type: application/json\r\n"),
        "{}",
    );
    assert_eq!(post_self.status, 405, "{:?}", post_self.body);

    for removed in [
        "/api/subscriptions/discover",
        "/api/subscriptions/connect",
        "/api/subscriptions/nope/verify",
        "/api/subscriptions/nope/reauth",
        "/api/subscriptions/nope/revoke",
    ] {
        let resp = post(
            Some("secret"),
            "",
            None,
            removed,
            &format!("{headers}Content-Type: application/json\r\n"),
            "{}",
        );
        assert_eq!(resp.status, 404, "{removed}: {:?}", resp.body);
    }
}
