//! The subscription center's tests: described in `serve/subscriptions.rs`.

use super::super::support_tests::{exchange, post};
use super::*;
use serde_json::json;

fn record(source: &str, now: i64, outcome: &str) -> Record {
    Record {
        id: "anthropic-cli-000000000000".to_string(),
        provider: "anthropic".to_string(),
        auth_method: "oauth_token".to_string(),
        source: source.to_string(),
        engine: (source != "keep").then(|| "claude".to_string()),
        label: "Claude Code (claude)".to_string(),
        account: Some("a***@example.com".to_string()),
        identity_known: false,
        plan: None,
        allowed_models: Vec::new(),
        presets: Vec::new(),
        pool_id: "anthropic:cli:claude:unidentified".to_string(),
        entry_id: None,
        node: None,
        slots_limit: Some(1),
        created_at_ms: now,
        updated_at_ms: now,
        revoked_at_ms: None,
        reauth_required: false,
        last_probe: Some(Observation {
            at_ms: now,
            outcome: outcome.to_string(),
            detail: None,
            expires_at_ms: None,
        }),
    }
}

fn unchecked() -> KeepRead {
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
fn identifiers_are_stable_and_do_not_reveal_their_input() {
    let one = stable_hash("alice@example.com");
    assert_eq!(one, stable_hash("alice@example.com"));
    assert_eq!(one.len(), 16);
    assert!(!one.contains("alice"));
    assert_ne!(one, stable_hash("bob@example.com"));
    assert_eq!(
        pool_id("anthropic", "cli", None, Some("claude")),
        "anthropic:cli:claude:unidentified"
    );
    assert_eq!(keep_pool("google", "agy-neon-2"), "google:keep:agy-neon-2");
}

#[test]
fn a_known_account_is_one_pool_across_nodes_and_never_written() {
    let one = pool_id(
        "anthropic",
        "cli",
        Some("alice@example.com"),
        Some("claude"),
    );
    assert_eq!(
        one,
        pool_id(
            "anthropic",
            "cli",
            Some("alice@example.com"),
            Some("claude")
        )
    );
    assert_ne!(
        one,
        pool_id("anthropic", "cli", Some("bob@example.com"), Some("claude"))
    );
    assert_ne!(
        one,
        pool_id("anthropic", "cli", None, Some("claude")),
        "an unidentified pool never merges with a known account"
    );
    assert!(!one.contains("alice"));
    assert!(!one.contains("example.com"));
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
fn availability_is_never_guessed() {
    let now = 1_000_000;
    let cli = record("cli", now, "ok");
    assert_eq!(
        availability(&cli, &unchecked(), now, &[]),
        ("available", None)
    );
    let mut failed = cli.clone();
    failed.last_probe = Some(Observation {
        at_ms: now,
        outcome: "auth_failed".to_string(),
        detail: Some("claude auth status says not logged in".to_string()),
        expires_at_ms: None,
    });
    assert_eq!(
        availability(&failed, &unchecked(), now, &[]).0,
        "unavailable"
    );
    let mut offline = cli.clone();
    offline.last_probe = Some(Observation {
        at_ms: now,
        outcome: "offline".to_string(),
        detail: Some("not started".to_string()),
        expires_at_ms: None,
    });
    assert_eq!(
        availability(&offline, &unchecked(), now, &[]).0,
        "unavailable"
    );
    let mut expired = cli.clone();
    expired.last_probe = Some(Observation {
        at_ms: now,
        outcome: "ok".to_string(),
        detail: None,
        expires_at_ms: Some(now - 1),
    });
    assert_eq!(availability(&expired, &unchecked(), now, &[]).0, "expired");
    let stale = record("cli", now - PROBE_TTL_MS - 1, "ok");
    assert_eq!(availability(&stale, &unchecked(), now, &[]).0, "unknown");
    let mut revoked = cli.clone();
    revoked.revoked_at_ms = Some(now);
    assert_eq!(
        availability(&revoked, &unchecked(), now, &[]).0,
        "unavailable"
    );
    assert_eq!(availability(&cli, &unchecked(), now, &[]).0, "available");
}

#[test]
fn a_shared_pool_is_counted_once() {
    let now = 1_000_000;
    let mut first = record("cli", now, "ok");
    let mut second = first.clone();
    second.id = "anthropic-cli-111111111111".to_string();
    second.presets = vec!["default".to_string()];
    first.presets = vec!["cheap".to_string()];
    let keep = unchecked();
    let view = view(&[first.clone(), second.clone()], &keep, now, None);
    let pools = view["pools"].as_array().expect("pools");
    assert_eq!(pools.len(), 1);
    assert_eq!(pools[0]["counted_once"], true);
    assert_eq!(pools[0]["available"], true);
    assert_eq!(
        pools[0]["slots"]["check"], "unknown",
        "a CLI login's concurrency is unobserved"
    );
    assert_eq!(view["counts"]["pools"], 1);
    assert_eq!(view["counts"]["available_pools"], 1);
    let presets = pools[0]["presets"].as_array().expect("presets");
    assert_eq!(presets.len(), 2);
}

#[test]
fn revoking_stops_new_leases_and_names_when_the_held_ones_end() {
    let now = 1_000_000;
    let mut revoked = record("cli", now, "ok");
    revoked.revoked_at_ms = Some(now);
    let keep = KeepRead::State {
        state: KeepState {
            node: "n252".to_string(),
            mode: "connected".to_string(),
            last_contact: None,
            held: vec![KeepHeld {
                lease: KeepLease {
                    lease_id: "kl_1".to_string(),
                    entry_id: "shared".to_string(),
                    kind: "claude_cli".to_string(),
                    route: "claude".to_string(),
                    node: "n252".to_string(),
                    session: Some("session_1".to_string()),
                    issued_at: Some("1970-01-01T00:16:30Z".to_string()),
                    expires_at: Some("1970-01-01T00:33:20Z".to_string()),
                },
            }],
        },
        last_contact_ms: Some(now),
    };
    let leases = leases_for(&keep, "anthropic:keep:shared");
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].expires_at_ms, Some(2_000_000));
    assert_eq!(availability(&revoked, &keep, now, &leases).0, "unavailable");
    assert_eq!(
        availability(&revoked, &keep, now, &leases).1.as_deref(),
        Some("revoked")
    );
}

#[test]
fn the_answer_holds_no_credential_shaped_field() {
    let now = 1_000_000;
    let view = view(&[record("cli", now, "ok")], &unchecked(), now, None);
    let text = view.to_string();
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
fn claude_status_is_fail_closed() {
    let logged_in = claude_status(
        r#"{"loggedIn":true,"authMethod":"oauth_token","email":"alice@example.com",
            "subscriptionType":"max","loginExpiresAt":null}"#,
    );
    assert!(logged_in.logged_in);
    assert_eq!(logged_in.auth_method.as_deref(), Some("oauth_token"));
    assert_eq!(logged_in.account.as_deref(), Some("a***@example.com"));
    assert_eq!(logged_in.plan.as_deref(), Some("max"));
    let out = claude_status(r#"{"loggedIn":false}"#);
    assert!(!out.logged_in);
    assert!(out.detail.is_some());
    assert!(!codex_status("Not logged in").logged_in);
    assert!(codex_status("Logged in").logged_in);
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

#[test]
fn the_store_round_trips_and_refuses_a_bad_file() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-subscriptions-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("subscriptions.json");
    let store = Store::at(Some(path.clone()));
    let now = 1_000_000;
    store
        .insert(record("cli", now, "ok"), |_| Ok(()))
        .expect("insert");
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("a***@example.com"));
    assert!(!text.contains("alice@example.com"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let reopened = Store::at(Some(path.clone()));
    assert_eq!(reopened.snapshot().0.len(), 1);
    std::fs::write(&path, "not json").expect("write");
    let broken = Store::at(Some(path));
    assert!(broken.insert(record("cli", now, "ok"), |_| Ok(())).is_err());
    let _ = std::fs::remove_file(dir.join("subscriptions.json"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Issue #732: a read-only viewer reads the subscription center and
/// changes nothing of it.
#[test]
fn a_read_only_viewer_cannot_change_subscriptions() {
    let now = super::super::auth_token::current_epoch_secs().expect("the clock");
    let (viewer, _) =
        super::super::auth_token::mint_viewer_token("secret", now, 60).expect("mint a viewer");
    let answer = post(
        Some("secret"),
        "",
        None,
        "/api/subscriptions/discover",
        &format!(
            "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\n\
             Content-Type: application/json\r\n"
        ),
        "{}",
    );
    assert_eq!(answer.status, 403);
    assert_eq!(
        answer.body["error"],
        super::super::auth_token::READONLY_MUTATION_ERROR
    );
}

/// Issue #732's routes answer through the owner's token: a read, a
/// zero-cost discovery with no providers named, a missing subscription,
/// and a paid probe refused before anything costs money. Nothing the
/// answer carries is credential-shaped.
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
    let subscriptions = read.body["subscriptions"]
        .as_array()
        .unwrap_or_else(|| panic!("an array of subscriptions: {:?}", read.body));
    assert_eq!(
        read.body["counts"]["subscriptions"].as_u64(),
        Some(subscriptions.len() as u64)
    );
    assert_eq!(read.body["storage"]["durable"], true);
    let text = read.body.to_string();
    for forbidden in ["\"secret\":", "\"token\":", "\"credential\":"] {
        assert!(!text.contains(forbidden), "{forbidden} in {text}");
    }
    let discover = post(
        Some("secret"),
        "",
        None,
        "/api/subscriptions/discover",
        &format!("{headers}Content-Type: application/json\r\n"),
        r#"{"providers":[]}"#,
    );
    assert_eq!(discover.status, 200, "{:?}", discover.body);
    assert_eq!(discover.body["candidates"], json!([]));
    let missing = post(
        Some("secret"),
        "",
        None,
        "/api/subscriptions/nope/verify",
        &format!("{headers}Content-Type: application/json\r\n"),
        "{}",
    );
    assert_eq!(missing.status, 404);
    let paid = post(
        Some("secret"),
        "",
        None,
        "/api/subscriptions/nope/verify",
        &format!("{headers}Content-Type: application/json\r\n"),
        r#"{"probe":"paid"}"#,
    );
    assert_eq!(paid.status, 501);
    assert!(
        paid.body["error"]
            .as_str()
            .is_some_and(|error| error.contains("no paid connectivity probe"))
    );
}
