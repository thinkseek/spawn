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

fn keep_state(last_contact_ms: Option<i64>, held: Vec<KeepHeld>) -> KeepRead {
    KeepRead::State {
        state: KeepState {
            node: "n252".to_string(),
            mode: "connected".to_string(),
            last_contact: None,
            held,
        },
        last_contact_ms,
    }
}

fn held_claude(id: &str, session: &str, issued: &str, expires: &str) -> KeepHeld {
    KeepHeld {
        lease: KeepLease {
            lease_id: id.to_string(),
            entry_id: "claude-main".to_string(),
            kind: "claude_cli".to_string(),
            route: "claude".to_string(),
            node: "n252".to_string(),
            session: Some(session.to_string()),
            issued_at: Some(issued.to_string()),
            expires_at: Some(expires.to_string()),
        },
    }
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
    let source = keep_source(
        &keep_state(Some(now - KEEP_STALE_MS - 1), Vec::new()),
        now,
        &[],
    );
    assert_eq!(source["available"], false);
    assert_eq!(source["stale"], true);
    assert_eq!(source["clock_skew_ms"], KEEP_STALE_MS + 1);
    assert_eq!(
        keep_source(
            &keep_state(Some(now + KEEP_STALE_MS + 1), Vec::new()),
            now,
            &[]
        )["stale"],
        true
    );
}

#[test]
fn a_shared_pool_is_counted_once() {
    let now = 1_000_000;
    let keep = keep_state(
        Some(now),
        vec![
            held_claude(
                "kl_1",
                "session_1",
                "1970-01-01T00:16:30Z",
                "1970-01-01T00:33:20Z",
            ),
            held_claude(
                "kl_2",
                "session_2",
                "1970-01-01T00:16:35Z",
                "1970-01-01T00:33:25Z",
            ),
        ],
    );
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
    assert_eq!(
        (
            &answer["counts"]["pools"],
            &answer["counts"]["available_pools"],
            &answer["counts"]["leases_in_use"]
        ),
        (&json!(1), &json!(1), &json!(2))
    );
}

#[test]
fn the_answer_holds_no_credential_shaped_field() {
    let answer = view(
        &KeepRead::Unavailable("no agent in tests".to_string()),
        &[sample_account("alice@example.com", None, "active")],
        &[],
        1_000_000,
    );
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
            "{forbidden} in {text}"
        );
    }
    assert!(text.contains("a***@example.com") && !text.contains("alice@example.com"));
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
    for (raw, want) in [
        ("1970-01-01T00:00:00Z", Some(0)),
        ("1970-01-01T00:00:01.5Z", Some(1_500)),
        ("2026-12-13T01:54:22.941577214Z", Some(1_797_126_862_941)),
        ("2026-12-13T02:54:22.941+01:00", Some(1_797_126_862_941)),
        ("2024-02-29T23:59:59Z", Some(1_709_251_199_000)),
        ("2024-13-01T00:00:00Z", None),
        ("not a time", None),
    ] {
        assert_eq!(parse_rfc3339_ms(raw), want, "{raw}");
    }
}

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
    for key in ["accounts", "pools", "presets"] {
        assert!(read.body[key].is_array(), "{key}");
    }
    let text = read.body.to_string();
    for forbidden in ["\"secret\":", "\"token\":", "\"credential\":"] {
        assert!(!text.contains(forbidden), "{forbidden} in {text}");
    }

    let post_hdrs = format!("{headers}Content-Type: application/json\r\n");
    assert_eq!(
        post(
            Some("secret"),
            "",
            None,
            "/api/subscriptions",
            &post_hdrs,
            "{}"
        )
        .status,
        405
    );
    for removed in [
        "/api/subscriptions/discover",
        "/api/subscriptions/connect",
        "/api/subscriptions/nope/verify",
        "/api/subscriptions/nope/reauth",
        "/api/subscriptions/nope/revoke",
    ] {
        let resp = post(Some("secret"), "", None, removed, &post_hdrs, "{}");
        assert_eq!(resp.status, 404, "{removed}: {:?}", resp.body);
    }
}

fn sample_fleet_digest(now: i64) -> KeepFleetDigest {
    KeepFleetDigest {
        updated_at_ms: Some(now - 5_000),
        entries: vec![
            KeepFleetEntry {
                id: "agy-neon-1".into(),
                kind: "agy_cli".into(),
                route: Some("agy".into()),
                disabled: false,
                max_concurrency: 32,
                max_nodes: 16,
                tags: vec!["node:n252".into(), "node:n199".into(), "node:orb".into()],
                cooldown_until: None,
                active: 1,
                nodes: vec!["n252".into()],
            },
            KeepFleetEntry {
                id: "claude-astergate".into(),
                kind: "claude_proxy".into(),
                route: Some("claude".into()),
                disabled: true,
                max_concurrency: 16,
                max_nodes: 0,
                tags: vec!["provider:anthropic".into(), "node:n252".into()],
                cooldown_until: None,
                active: 0,
                nodes: Vec::new(),
            },
            KeepFleetEntry {
                id: "orb.spawn.env".into(),
                kind: "static_secret".into(),
                route: None,
                disabled: false,
                max_concurrency: 0,
                max_nodes: 0,
                tags: vec!["node:orb".into()],
                cooldown_until: None,
                active: 0,
                nodes: Vec::new(),
            },
        ],
        leases: vec![KeepLease {
            lease_id: "kl_fleet_1".into(),
            entry_id: "agy-neon-1".into(),
            kind: "agy_cli".into(),
            route: "agy".into(),
            node: "n252".into(),
            session: Some("agent-1".into()),
            issued_at: Some("1970-01-01T00:33:00Z".into()),
            expires_at: Some("1970-01-01T00:40:00Z".into()),
        }],
    }
}

#[test]
fn fleet_keep_digest_and_node_local_pools_project_without_secrets_or_standby() {
    let now = 2_000_000;
    let keep = keep_state(Some(now), Vec::new());
    let digest = sample_fleet_digest(now);
    let make_node = |name: &str, drained: bool, last_beat_ms: i64, spec: Value| {
        serde_json::from_value::<NodeV1>(json!({
            "name": name, "node_id": format!("id-{name}"), "cell_id": "c0",
            "status": "active", "drained": drained, "degraded": false,
            "lost_recorded": false, "host_fault_strikes": 0, "beat_seq": 1,
            "warm_bases": [], "last_beat_ms": last_beat_ms, "spec": spec,
        }))
        .expect("node")
    };
    let nodes = vec![
        make_node(
            "n199",
            false,
            now - 1_000,
            json!({"engine_models": {"agy": ["ark/kimi-k3.1-pro"]}}),
        ),
        make_node(
            "orb",
            true,
            now - 600_000,
            json!({"engine_models": {"agy": ["stale/model"]}}),
        ),
    ];
    let fleet = FleetSources {
        digest: Some(&digest),
        nodes: &nodes,
        lost_after_ms: 120_000,
        ..FleetSources::default()
    };
    let answer = view_with_fleet(&keep, &[], &[], &fleet, now);
    let pools = answer["pools"].as_array().expect("pools");
    assert_eq!(pools.len(), 3, "{pools:?}");
    let agy = pools
        .iter()
        .find(|p| p["id"] == "google:keep:agy-neon-1")
        .expect("agy pool");
    assert_eq!(
        (&agy["available"], &agy["leases_in_use"]),
        (&json!(true), &json!(1))
    );
    assert_eq!(agy["active_nodes"], json!(["n252"]));
    assert_eq!(agy["authorized_nodes"], json!(["n199", "n252"]));
    assert_eq!(agy["nodes"], json!(["n199", "n252"]));
    assert_eq!(agy["max_concurrency"], json!(32));
    assert_eq!(agy["max_nodes"], json!(16));
    assert_eq!(agy["kind"], json!("agy_cli"));
    let claude = pools
        .iter()
        .find(|p| p["id"] == "anthropic:keep:claude-astergate")
        .expect("claude pool");
    assert_eq!(claude["available"], false);
    assert_eq!(claude["unavailable_reason"], "disabled in Keep");
    assert_eq!(claude["active_nodes"], json!([]));
    assert_eq!(claude["authorized_nodes"], json!(["n252"]));
    assert_eq!(claude["max_concurrency"], json!(16));
    assert_eq!(claude["max_nodes"], json!(null));
    let ark = pools
        .iter()
        .find(|p| p["id"] == "ark:node:n199:ark/kimi-k3.1-pro")
        .expect("n199 pool");
    assert_eq!(
        (&ark["source"], &ark["available"]),
        (&json!("node"), &json!(true))
    );
    assert_eq!(
        (
            &answer["counts"]["pools"],
            &answer["counts"]["available_pools"],
            &answer["counts"]["leases_in_use"]
        ),
        (&json!(3), &json!(2), &json!(1))
    );
    assert!(!answer.to_string().contains("orb.spawn.env"));
    assert!(!answer.to_string().contains("stale/model"));
}

#[test]
fn local_node_quotas_project_and_gate_exhausted_node_pools() {
    let now = 2_000_000;
    let keep = keep_state(Some(now), Vec::new());
    let n252 = serde_json::from_value::<NodeV1>(json!({
        "name": "n252", "node_id": "id-n252", "cell_id": "c0",
        "status": "active", "drained": false, "degraded": false,
        "lost_recorded": false, "host_fault_strikes": 0, "beat_seq": 2,
        "warm_bases": [], "last_beat_ms": now - 1_000,
        "spec": {"engine_models": {"agy": ["gemini-pro-orchestrator-neon"]}},
        "local_quotas": [{
            "engine": "agy", "profile": "t3-ac0a3dfd", "family": "gemini",
            "remaining_pct": 0, "five_hour_pct": 0, "weekly_pct": 84,
            "disabled": false, "reset_at_ms": now + 600_000, "probed_at_ms": now - 5_000
        }]
    }))
    .expect("n252");
    let fleet = FleetSources {
        digest: None,
        nodes: &[n252],
        lost_after_ms: 120_000,
        ..FleetSources::default()
    };
    let answer = view_with_fleet(&keep, &[], &[], &fleet, now);
    let quotas = answer["local_quotas"].as_array().expect("local_quotas");
    assert_eq!(quotas.len(), 1);
    assert_eq!(quotas[0]["node"], "n252");
    assert_eq!(quotas[0]["available"], false);
    assert_eq!(quotas[0]["weekly_pct"], 84);
    let pool = answer["pools"]
        .as_array()
        .expect("pools")
        .iter()
        .find(|p| p["id"] == "google:node:n252:gemini-pro-orchestrator-neon")
        .expect("gemini pool");
    assert_eq!(pool["available"], false);
    assert_eq!(pool["unavailable_reason"], "local quota exhausted");
    assert_eq!(pool["cooldown_until_ms"], now + 600_000);
}

#[test]
fn extra_quota_loader_refuses_symlinks_invalid_emails_and_marks_stale() {
    let dir = std::env::temp_dir().join(format!("spawn-quota-extra-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let now = 1_800_000_000_000i64;
    let fresh_json = format!(
        r#"{{"schema_version":1,"source":"vultr-astergate","generated_at_ms":{},"accounts":[{{"provider":"codex","family":"codex","account_fp":"0123456789abcdef","account_label":"q1***","group":"frontier_core","billing_tier":"fixed_subscription","state":"active","active_schedulable":true,"windows":[{{"kind":"weekly","remaining_pct":17,"reset_at_ms":{}}}]}}]}}"#,
        now - 30_000,
        now + 86_400_000
    );
    std::fs::write(dir.join("astergate.json"), &fresh_json).unwrap();
    let stale_json = format!(
        r#"{{"schema_version":1,"source":"old-gw","generated_at_ms":{},"accounts":[]}}"#,
        now - crate::serve::quota_extra::QUOTA_EXTRA_STALE_MS - 5_000
    );
    std::fs::write(dir.join("stale.json"), &stale_json).unwrap();
    #[cfg(unix)]
    {
        let target = dir.join(".hidden-target");
        std::fs::write(&target, &fresh_json).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("link.json")).unwrap();
    }
    let read = crate::serve::quota_extra::read_extra_quotas_dir(&dir, now);
    assert_eq!(read.fresh.len(), 1);
    assert_eq!(read.fresh[0].source, "vultr-astergate");
    assert_eq!(read.stale_sources, vec!["old-gw".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn extra_quotas_and_split_reset_fields_surface_on_subscriptions_view() {
    let now = 1_800_000_000_000i64;
    let keep = keep_state(Some(now), Vec::new());
    let n252 = serde_json::from_value::<NodeV1>(json!({
        "name": "n252", "node_id": "id-n252", "cell_id": "c0",
        "status": "active", "drained": false, "degraded": false,
        "lost_recorded": false, "host_fault_strikes": 0, "beat_seq": 3,
        "warm_bases": [], "last_beat_ms": now - 2_000,
        "local_quotas": [{
            "engine": "agy", "profile": "default", "family": "gemini",
            "remaining_pct": 30, "five_hour_pct": 95, "weekly_pct": 30,
            "disabled": false, "reset_at_ms": now + 3_600_000,
            "five_hour_reset_at_ms": now + 3_600_000,
            "weekly_reset_at_ms": now + 86_400_000,
            "account_fp": "0123456789abcdef", "account_label": "q1***",
            "probed_at_ms": now - 5_000
        }]
    }))
    .expect("node");
    let extra: QuotaExtraSnapshot = serde_json::from_str(&format!(
        r#"{{"schema_version":1,"source":"vultr-astergate","generated_at_ms":{},"accounts":[]}}"#,
        now - 1_000
    ))
    .expect("extra");
    let stale = vec!["old-gw".to_string()];
    let fleet = FleetSources {
        nodes: &[n252],
        lost_after_ms: 120_000,
        extra_quotas: &[extra],
        stale_extra_sources: &stale,
        ..FleetSources::default()
    };
    let answer = view_with_fleet(&keep, &[], &[], &fleet, now);
    assert_eq!(answer["local_quotas"][0]["account_fp"], "0123456789abcdef");
    assert_eq!(answer["local_quotas"][0]["account_label"], "q1***");
    assert_eq!(
        answer["local_quotas"][0]["five_hour_reset_at_ms"],
        now + 3_600_000
    );
    assert_eq!(
        answer["local_quotas"][0]["weekly_reset_at_ms"],
        now + 86_400_000
    );
    assert_eq!(answer["quota_summary"]["stale_sources"], json!(["old-gw"]));
    assert_eq!(answer["counts"]["channels"], 1);
}

#[test]
fn unified_channels_deduplicate_cross_machine_fp_and_merge_extra_quotas() {
    let now = 1_800_000_000_000i64;
    let keep = keep_state(Some(now), Vec::new());
    let mk_node = |name: &str, profile: &str, fp: &str, label: &str, weekly: u8| {
        serde_json::from_value::<NodeV1>(json!({
            "name": name, "node_id": format!("id-{name}"), "cell_id": "c0",
            "status": "active", "drained": false, "degraded": false,
            "lost_recorded": false, "host_fault_strikes": 0, "beat_seq": 3,
            "warm_bases": [], "last_beat_ms": now - 2_000,
            "local_quotas": [{
                "engine": "agy", "profile": profile, "family": "gemini",
                "remaining_pct": weekly, "five_hour_pct": 95, "weekly_pct": weekly,
                "disabled": false, "reset_at_ms": now + 3_600_000,
                "five_hour_reset_at_ms": now + 3_600_000,
                "weekly_reset_at_ms": now + 86_400_000,
                "account_fp": fp, "account_label": label, "probed_at_ms": now - 5_000
            }]
        }))
        .expect("node")
    };
    let nodes = [
        mk_node("n252", "q12", "0123456789abcdef", "q1***", 30),
        mk_node("mac24", "default", "0123456789abcdef", "q1***", 29),
        mk_node("n252", "ano", "fedcba9876543210", "an***", 84),
    ];
    let extra: QuotaExtraSnapshot = serde_json::from_str(&format!(
        r#"{{"schema_version":1,"source":"vultr-astergate","generated_at_ms":{},"accounts":[
            {{"provider":"codex","family":"codex","account_fp":"aaaa1111bbbb2222","account_label":"q1***","group":"frontier_core","billing_tier":"fixed_subscription","state":"active","active_schedulable":true,"windows":[{{"kind":"weekly","remaining_pct":17,"reset_at_ms":{}}}]}},
            {{"provider":"xai","family":"grok","account_fp":"cccc3333dddd4444","account_label":"12***","group":"other","billing_tier":"fixed_subscription","state":"standby_disabled","active_schedulable":false,"windows":[{{"kind":"weekly","remaining_pct":89,"reset_at_ms":{}}}]}}
        ]}}"#,
        now - 10_000,
        now + 50_000_000,
        now + 40_000_000
    ))
    .expect("extra");
    let fleet = FleetSources {
        nodes: &nodes,
        lost_after_ms: 120_000,
        extra_quotas: &[extra],
        ..FleetSources::default()
    };
    let answer = view_with_fleet(&keep, &[], &[], &fleet, now);
    let channels = answer["channels"].as_array().expect("channels");
    assert_eq!(
        channels.len(),
        4,
        "mac24 + n252 q1*** must collapse into 1 channel"
    );
    let q1 = channels
        .iter()
        .find(|c| c["id"] == "google:gemini:acct:0123456789abcdef")
        .expect("deduped q1");
    assert_eq!(q1["shared_nodes"], json!(["mac24", "n252"]));
    assert_eq!(q1["weekly_pct"], 29);
    assert_eq!(q1["counted_once"], true);
    let summary = &answer["quota_summary"];
    assert_eq!(summary["active_weekly_pct"], 43.3);
    assert_eq!(summary["other_standby_weekly_pct"], 89.0);
    assert_eq!(summary["bottleneck"]["remaining_pct"], 17);
}

#[test]
fn extra_quota_merge_keeps_earliest_reset_and_detects_deepseek_presets() {
    let now = 1_800_000_000_000i64;
    let keep = keep_state(Some(now), Vec::new());
    let mk_extra = |source: &str, pct: u8, reset_ms: i64| -> QuotaExtraSnapshot {
        serde_json::from_str(&format!(
            r#"{{"schema_version":1,"source":"{source}","generated_at_ms":{now},"accounts":[{{"provider":"codex","family":"codex","account_fp":"aaaa1111bbbb2222","account_label":"q1***","group":"frontier_core","billing_tier":"fixed_subscription","state":"active","active_schedulable":true,"windows":[{{"kind":"weekly","remaining_pct":{pct},"reset_at_ms":{reset_ms}}},{{"kind":"five_hour","remaining_pct":{pct},"reset_at_ms":{reset_ms}}}]}}]}}"#
        ))
        .expect("extra")
    };
    let extras = [
        mk_extra("gw-a", 25, now + 90_000_000),
        mk_extra("gw-b", 18, now + 10_000_000),
        serde_json::from_str(&format!(
            r#"{{"schema_version":1,"source":"gw-ds","generated_at_ms":{now},"accounts":[{{"provider":"deepseek","family":"api","account_fp":"dddd1111eeee2222","account_label":"De***","group":"other","billing_tier":"payg_api","state":"deprecated","active_schedulable":false,"windows":[]}}]}}"#
        ))
        .expect("deprecated ds"),
    ];
    let preset = GradedPreset {
        preset_id: "ds-direct".into(),
        engine_label: "claude".into(),
        model_label: "deepseek/deepseek-flash".into(),
        model_profile: spawn_core::event::ModelProfile::Default,
        execution_profile: None,
        cost_rank: 1,
        state: spawn_core::grading::PresetState::Active,
        onboarded_grade: Some(spawn_core::grading::SkillGrade::L1),
        calibrated_grade: Some(spawn_core::grading::SkillGrade::L1),
        locked_grade: None,
        window_start_ms: 0,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 0,
        cooling_until_ms: None,
        async_only: false,
    };
    let fleet = FleetSources {
        extra_quotas: &extras,
        ..FleetSources::default()
    };
    let answer = view_with_fleet(&keep, &[], &[preset], &fleet, now);
    let channels = answer["channels"].as_array().expect("channels");
    let codex = channels
        .iter()
        .find(|c| c["id"] == "codex:codex:acct:aaaa1111bbbb2222")
        .expect("codex");
    assert_eq!(codex["weekly_pct"], 18);
    assert_eq!(codex["weekly_reset_at_ms"], now + 10_000_000);
    assert_eq!(codex["five_hour_reset_at_ms"], now + 10_000_000);
    let ds = channels
        .iter()
        .find(|c| c["id"] == "deepseek:api:preset")
        .expect("active deepseek preset must not be shadowed by deprecated snapshot");
    assert_eq!(ds["provider"], "deepseek");
}
