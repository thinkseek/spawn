use super::*;
use spawn_core::coord::{MerkleFileChange, RepoPath, Sha256};

fn contract() -> spawn_core::coord::TaskContract {
    let sha = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
    serde_json::from_value(serde_json::json!({
        "task": 1, "revision": 1, "mission": 1, "source": "repo",
        "base": {"commit": "0123456789abcdef0123456789abcdef01234567", "snapshot": sha},
        "goal": "g", "non_goals": [], "leases": [{"path": {"dir": "src"}, "mode": "exclusive"}],
        "invariants": [{"type": "registry_covers_files"}],
        "acceptance": [{"type": "check", "name": "clippy"}],
        "context": {"bundle": sha, "through_event": 1}
    }))
    .expect("task contract")
}

fn added(path: &str) -> MerkleFileChange {
    MerkleFileChange::Added {
        path: RepoPath::new(path).unwrap(),
        result_blob: Sha256::of(b"x"),
    }
}

const REGISTRY: &[u8] = br#"{"schema_version":1,"initiative_id":"t",
  "boundary":{"project_name":"t","description":"d","included_categories":[],"exclusions":[]},
  "features":[{"id":"f","title":"F","kind":"capability","summary":"s",
    "files":["src/registered.rs"],"relations":[],"provenance":{}}],"intent":[]}"#;

#[test]
fn evaluate_pre_gate_registry_covers_flags_unregistered_and_passes_when_registered() {
    let contract = contract();
    let protected = BTreeMap::new();
    let wild = evaluate_pre_gate_contract_hygiene(
        &contract,
        &[added("src/wild.rs")],
        &protected,
        &[],
        Some(REGISTRY),
    );
    let reg: Vec<_> = wild
        .iter()
        .filter(|v| v.invariant == "registry_covers_files")
        .collect();
    assert_eq!(reg.len(), 1);
    assert_eq!(
        reg[0].path.as_ref().map(RepoPath::as_str),
        Some("src/wild.rs")
    );

    let clean = evaluate_pre_gate_contract_hygiene(
        &contract,
        &[added("src/registered.rs")],
        &protected,
        &[],
        Some(REGISTRY),
    );
    assert!(clean.is_empty(), "expected no violations, got {clean:?}");

    let missing = evaluate_pre_gate_contract_hygiene(
        &contract,
        &[added("src/wild.rs")],
        &protected,
        &[],
        None,
    );
    assert!(
        missing
            .iter()
            .any(|v| v.invariant == "registry_covers_files" && v.path.is_some())
    );
}

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn env_suite(env: &[(String, String)]) -> Option<&str> {
    env.iter()
        .find(|(k, _)| k == GATE_SUITE_ENV)
        .map(|(_, v)| v.as_str())
}

#[test]
fn gate_suite_classification_matrix() {
    use spawn_core::verified::GateSuite;

    // Pure web/ and docs/ diffs select the fast-path.
    for paths in [
        &["web/src/x.tsx"][..],
        &["web/test/x.test.ts"][..],
        &["web/index.html"][..],
        &["web/src/helper.mjs"][..],
        &["docs/x.md"][..],
        &["docs/feature-map/registry.json"][..],
        &["web/src/x.tsx", "docs/x.md"][..],
    ] {
        assert_eq!(
            classify_gate_suite(&strs(paths)),
            GateSuite::WebDocsFastPath,
            "expected fast-path for {paths:?}"
        );
    }

    // Rust, SQL, script, protected web config/scripts, SSOT contract docs,
    // unknown, invalid, empty, and mixed diffs all fail closed to Full.
    for paths in [
        &[][..],
        &["web/src/x.tsx", "crates/spawn-core/src/lib.rs"][..],
        &["crates/spawn-core/src/lib.rs"][..],
        &["docs/x.rs"][..],
        &["Cargo.toml"][..],
        &["Cargo.lock"][..],
        &["rust-toolchain.toml"][..],
        &[".cargo/config.toml"][..],
        &["crates/spawn-postgres/sql/schema.sql"][..],
        &["docs/migrate.sql"][..],
        &["scripts/check-docs.py"][..],
        &["rsi/scenarios/check-web.sh"][..],
        &["deploy/deploy.sh"][..],
        &["tools/helper.mjs"][..],
        &["web/scripts/checkDeadExports.mjs"][..],
        &["web/src/gen.py"][..],
        &["web/src/gen.sh"][..],
        &["web/package.json"][..],
        &["web/vite.config.js"][..],
        &["docs/api.md"][..],
        &["docs/SPAWN-MANUAL.tree.md"][..],
        &["gate.toml"][..],
        &["README.md"][..],
        &["../web/src/x.tsx"][..],
        &["/web/src/x.tsx"][..],
        &["web/src/"][..],
        &["web\\src\\x.tsx"][..],
    ] {
        assert_eq!(
            classify_gate_suite(&strs(paths)),
            GateSuite::Full,
            "expected Full for {paths:?}"
        );
    }
}

#[test]
fn gate_suite_env_selection_and_overrides_fail_closed() {
    use spawn_core::verified::GateSuite;

    // Pure web/docs env selection sets SPAWN_GATE_SUITE=web_docs_fast.
    let mut env = vec![("PATH".to_string(), "/usr/bin".to_string())];
    assert_eq!(
        apply_gate_suite_env(&mut env, &strs(&["web/src/x.tsx"]), false, None, None),
        GateSuite::WebDocsFastPath
    );
    assert_eq!(env_suite(&env), Some(GATE_SUITE_WEB_DOCS_FAST));

    // Replacing existing SPAWN_GATE_SUITE on docs-only keeps fast-path without duplicating keys.
    assert_eq!(
        apply_gate_suite_env(&mut env, &strs(&["docs/x.md"]), false, None, None),
        GateSuite::WebDocsFastPath
    );
    assert_eq!(env.iter().filter(|(k, _)| k == GATE_SUITE_ENV).count(), 1);
    assert_eq!(env_suite(&env), Some(GATE_SUITE_WEB_DOCS_FAST));

    // Mixed / Rust / SQL / script / meta diffs switch back to full.
    for paths in [
        &["web/src/x.tsx", "crates/spawn-core/src/lib.rs"][..],
        &["crates/spawn-postgres/sql/x.sql"][..],
        &["scripts/x.sh"][..],
        &["gate.toml"][..],
        &["Cargo.toml"][..],
    ] {
        assert_eq!(
            apply_gate_suite_env(&mut env, &strs(paths), false, None, None),
            GateSuite::Full
        );
        assert_eq!(env_suite(&env), Some(GATE_SUITE_FULL));
    }

    // Probe, base check, task scenario, and override flags always force full.
    let web_only = strs(&["web/src/x.tsx"]);
    assert_eq!(
        apply_gate_suite_env(&mut Vec::new(), &web_only, true, None, None),
        GateSuite::Full
    );
    assert_eq!(
        apply_gate_suite_env(
            &mut Vec::new(),
            &web_only,
            false,
            Some("check-tests.sh"),
            None
        ),
        GateSuite::Full
    );
    assert_eq!(
        apply_gate_suite_env(&mut Vec::new(), &web_only, false, None, Some("040.sh")),
        GateSuite::Full
    );
    for flag in [
        "SPAWN_GATE_RED_UNSOLVED",
        "SPAWN_GATE_BASE_CHECK",
        "SPAWN_GATE_OWNER_CANDIDATE",
    ] {
        let mut flagged = vec![(flag.to_string(), "1".to_string())];
        assert_eq!(
            apply_gate_suite_env(&mut flagged, &web_only, false, None, None),
            GateSuite::Full,
            "override {flag} must force Full"
        );
        assert_eq!(env_suite(&flagged), Some(GATE_SUITE_FULL));
    }
}

#[test]
fn suite_aware_floor_reason_and_floor_gone() {
    use spawn_core::verified::GateSuite;

    let named: Mission = serde_json::from_value(serde_json::json!({
        "id": 1,
        "gate": "/g",
        "accept": "gate",
        "scenario_floor": 5,
        "scenario_names": [
            "check-web.sh",
            "check-features.sh",
            "check-code-health.sh",
            "check-tests.sh",
            "040.sh"
        ]
    }))
    .unwrap();

    let fast_now = strs(&["check-web.sh", "check-features.sh", "check-code-health.sh"]);
    // GateSuite::Full keeps full scenario_floor and scenario_names enforced.
    assert!(
        floor_reason_for_suite(&named, 3, GateSuite::Full)
            .is_some_and(|r| r.contains("from 5 to 3"))
    );
    assert_eq!(
        floor_gone_for_suite(&named, &fast_now, GateSuite::Full),
        Some(strs(&["040.sh", "check-tests.sh"]))
    );

    // GateSuite::WebDocsFastPath enforces the reduced web/docs scenario set.
    assert_eq!(
        floor_reason_for_suite(&named, 3, GateSuite::WebDocsFastPath),
        None
    );
    assert_eq!(
        floor_gone_for_suite(&named, &fast_now, GateSuite::WebDocsFastPath),
        Some(Vec::new())
    );
    assert!(
        floor_reason_for_suite(&named, 2, GateSuite::WebDocsFastPath)
            .is_some_and(|r| r.contains("from 3 to 2") && r.contains("web_docs_fast"))
    );
    let missing_web = strs(&["check-features.sh", "check-code-health.sh"]);
    assert_eq!(
        floor_gone_for_suite(&named, &missing_web, GateSuite::WebDocsFastPath),
        Some(strs(&["check-web.sh"]))
    );

    // When recorded names contain zero web/docs scenarios, fail closed to the full floor.
    let non_web: Mission = serde_json::from_value(serde_json::json!({
        "id": 2,
        "gate": "/g",
        "accept": "gate",
        "scenario_floor": 2,
        "scenario_names": ["040.sh", "check-tests.sh"]
    }))
    .unwrap();
    assert!(floor_reason_for_suite(&non_web, 1, GateSuite::WebDocsFastPath).is_some());
    assert_eq!(
        floor_gone_for_suite(&non_web, &strs(&["040.sh"]), GateSuite::WebDocsFastPath),
        Some(strs(&["check-tests.sh"]))
    );

    // Legacy count-only floors clamp to WEB_DOCS_FAST_SCENARIOS.len() on fast-path.
    let legacy: Mission = serde_json::from_value(serde_json::json!({
        "id": 3,
        "gate": "/g",
        "accept": "gate",
        "scenario_floor": 7
    }))
    .unwrap();
    assert_eq!(
        floor_reason_for_suite(&legacy, 3, GateSuite::WebDocsFastPath),
        None
    );
    assert!(floor_reason_for_suite(&legacy, 2, GateSuite::WebDocsFastPath).is_some());
    assert!(floor_reason_for_suite(&legacy, 6, GateSuite::Full).is_some());
}

fn mission_32() -> (Vec<String>, Mission) {
    let mut all_32: Vec<String> = strs(&[
        "check-web.sh",
        "check-features.sh",
        "check-code-health.sh",
        "check-tests.sh",
    ]);
    for i in 1..=28 {
        all_32.push(format!("{i:03}.sh"));
    }
    assert_eq!(all_32.len(), 32);
    let mission: Mission = serde_json::from_value(serde_json::json!({
        "id": 1,
        "gate": "/g",
        "accept": "gate",
        "scenario_floor": 32,
        "scenario_names": all_32
    }))
    .unwrap();
    (all_32, mission)
}

#[test]
fn per_run_gate_suite_floor_check_web_docs_fast_vs_full_on_32_scenario_mission() {
    use spawn_core::verified::GateSuite;

    let (all_32, mission32) = mission_32();
    let legacy32: Mission = serde_json::from_value(serde_json::json!({
        "id": 2,
        "gate": "/g",
        "accept": "gate",
        "scenario_floor": 32
    }))
    .unwrap();

    let fast_suite = apply_gate_suite_env(
        &mut Vec::new(),
        &strs(&["web/src/App.tsx"]),
        false,
        None,
        None,
    );
    let full_suite = apply_gate_suite_env(
        &mut Vec::new(),
        &strs(&["crates/spawn-cli/src/integrate.rs"]),
        false,
        None,
        None,
    );
    let probe_suite = apply_gate_suite_env(
        &mut Vec::new(),
        &strs(&["web/src/App.tsx"]),
        true,
        None,
        None,
    );
    let base_check_suite = apply_gate_suite_env(
        &mut Vec::new(),
        &strs(&["web/src/App.tsx"]),
        false,
        Some("check-tests.sh"),
        None,
    );
    assert_eq!(fast_suite, GateSuite::WebDocsFastPath);
    assert_eq!(
        (full_suite, probe_suite, base_check_suite),
        (GateSuite::Full, GateSuite::Full, GateSuite::Full)
    );

    let fast_now = strs(&["check-web.sh", "check-features.sh", "check-code-health.sh"]);
    // web_docs_fast with 3 scenarios on scenario_floor=32 does NOT falsely halt.
    assert_eq!(floor_reason(&mission32, 3, fast_suite), None);
    assert_eq!(halt_reason_for_suite(&mission32, 3, fast_suite), None);
    assert_eq!(
        floor_gone(&mission32, &fast_now, fast_suite),
        Some(Vec::new())
    );
    assert_eq!(
        pregate::per_run_floor_halt(&mission32, &fast_now, fast_suite),
        None
    );
    assert_eq!(
        pregate::per_run_floor_halt(&mission32, &all_32, fast_suite),
        None
    );
    assert_eq!(floor_reason(&legacy32, 3, fast_suite), None);
    assert_eq!(halt_reason_for_suite(&legacy32, 3, fast_suite), None);
    assert_eq!(
        pregate::per_run_floor_halt(&legacy32, &fast_now, fast_suite),
        None
    );

    // full with 3 scenarios on scenario_floor=32 fails closed as before.
    assert!(floor_reason(&mission32, 3, full_suite).is_some_and(|r| r.contains("from 32 to 3")));
    assert!(
        halt_reason_for_suite(&mission32, 3, full_suite)
            .is_some_and(|r| r.contains("from 32 to 3"))
    );
    assert!(halt_reason(&mission32, 3).is_some_and(|r| r.contains("from 32 to 3")));
    assert_eq!(
        floor_gone(&mission32, &fast_now, full_suite).map(|g| g.len()),
        Some(29)
    );
    let (reason, gone) =
        pregate::per_run_floor_halt(&mission32, &fast_now, full_suite).expect("full must halt");
    assert!(reason.contains("from 32 to 3"), "{reason}");
    assert_eq!(gone.map(|g| g.len()), Some(29));
    assert!(floor_reason(&legacy32, 3, full_suite).is_some());
    assert!(matches!(
        pregate::per_run_floor_halt(&legacy32, &fast_now, full_suite),
        Some((_, None))
    ));
}

#[test]
fn per_run_gate_suite_floor_edge_cases_spoofing_abort_and_non_web() {
    use spawn_core::verified::GateSuite;

    let (_, mission32) = mission_32();
    let fast_suite = GateSuite::WebDocsFastPath;

    // Missing fast-path scenario fails closed on web_docs_fast.
    let missing_web = strs(&["check-features.sh", "check-code-health.sh"]);
    assert!(
        floor_reason(&mission32, 2, fast_suite)
            .is_some_and(|r| r.contains("from 3 to 2") && r.contains("web_docs_fast"))
    );
    assert_eq!(
        floor_gone(&mission32, &missing_web, fast_suite),
        Some(strs(&["check-web.sh"]))
    );
    let (reason, gone) =
        pregate::per_run_floor_halt(&mission32, &missing_web, fast_suite).expect("missing web");
    assert!(
        reason.contains("from 3 to 2") && reason.contains("web_docs_fast"),
        "{reason}"
    );
    assert_eq!(gone, Some(strs(&["check-web.sh"])));

    // Duplicate spoofing does not satisfy the 3-scenario fast-path floor.
    let dup_spoof = strs(&["check-web.sh", "check-web.sh", "check-web.sh"]);
    let (_, gone) =
        pregate::per_run_floor_halt(&mission32, &dup_spoof, fast_suite).expect("dup spoof");
    assert_eq!(
        gone,
        Some(strs(&["check-code-health.sh", "check-features.sh"]))
    );

    // Unrelated scenario spoofing does not satisfy the 3-scenario fast-path floor.
    let unrelated_spoof = strs(&["001.sh", "check-features.sh", "check-code-health.sh"]);
    let (_, gone) = pregate::per_run_floor_halt(&mission32, &unrelated_spoof, fast_suite)
        .expect("unrelated spoof");
    assert_eq!(gone, Some(strs(&["check-web.sh"])));

    // Abort-streak precedence holds even on web_docs_fast.
    let mut aborted32 = mission32.clone();
    aborted32.gate_aborts = 3;
    assert!(halt_reason_for_suite(&aborted32, 3, fast_suite).is_some_and(|r| r.contains("aborts")));

    // Non-spawn mission without web/docs scenarios checks its full scenario list.
    let non_web: Mission = serde_json::from_value(serde_json::json!({
        "id": 3,
        "gate": "/g",
        "accept": "gate",
        "scenario_floor": 2,
        "scenario_names": ["a.sh", "b.sh"]
    }))
    .unwrap();
    assert_eq!(
        pregate::per_run_floor_halt(&non_web, &strs(&["a.sh", "b.sh"]), fast_suite),
        None
    );
    let (_, gone) =
        pregate::per_run_floor_halt(&non_web, &strs(&["a.sh"]), fast_suite).expect("non-web halt");
    assert_eq!(gone, Some(strs(&["b.sh"])));
}

#[test]
fn pregate_scheduler_kernel_bounds_and_node_mapping() {
    use super::gate_pregate_scheduler_verified::{
        spawn_gate_pregate_scheduler_base_freshness_ok,
        spawn_gate_pregate_scheduler_clamp_max_inflight_gates,
    };

    assert_eq!(spawn_gate_pregate_scheduler_clamp_max_inflight_gates(-5), 1);
    assert_eq!(spawn_gate_pregate_scheduler_clamp_max_inflight_gates(0), 1);
    assert_eq!(spawn_gate_pregate_scheduler_clamp_max_inflight_gates(1), 1);
    assert_eq!(spawn_gate_pregate_scheduler_clamp_max_inflight_gates(8), 8);
    assert_eq!(
        spawn_gate_pregate_scheduler_clamp_max_inflight_gates(64),
        64
    );
    assert_eq!(
        spawn_gate_pregate_scheduler_clamp_max_inflight_gates(999),
        64
    );

    assert!(spawn_gate_pregate_scheduler_base_freshness_ok(true, true));
    assert!(!spawn_gate_pregate_scheduler_base_freshness_ok(false, true));
    assert!(!spawn_gate_pregate_scheduler_base_freshness_ok(true, false));
    assert!(!spawn_gate_pregate_scheduler_base_freshness_ok(
        false, false
    ));

    for code in 0..=4 {
        let v = PregateVerdict::from_i32(code).expect("valid verdict code");
        assert_eq!(v.as_i32(), code);
    }
    assert_eq!(PregateVerdict::from_i32(-1), None);
    assert_eq!(PregateVerdict::from_i32(5), None);

    let mut v1 = spawn_postgres::NodeV1 {
        status: spawn_postgres::NodeStatus::Active,
        spec: Some(serde_json::json!({"capacities_total": {"gate_sandbox": 4}})),
        capacities: Some(serde_json::json!({"gate_sandbox": {"free": 4, "total": 4}})),
        beat_state: Some("idle".to_string()),
        ..Default::default()
    };
    let mapped = pregate::node_from_v1(&v1);
    assert!(
        mapped.gate_capable
            && mapped.ready
            && mapped.active_grants == 0
            && mapped.free_slots == Some(4)
    );
    v1.capacities = Some(serde_json::json!({"gate_sandbox": {"free": 3, "total": 4}}));
    let partially_used = pregate::node_from_v1(&v1);
    assert_eq!(partially_used.active_grants, 1);
    assert_eq!(partially_used.free_slots, Some(3));
    assert_eq!(pregate::count_eligible_idle_nodes(&[partially_used]), 1);
    v1.capacities = Some(serde_json::json!({"gate_sandbox": {"free": 0, "total": 4}}));
    assert_eq!(
        pregate::count_eligible_idle_nodes(&[pregate::node_from_v1(&v1)]),
        0
    );
    v1.drained = true;
    assert!(!pregate::node_from_v1(&v1).ready);
    v1.drained = false;
    v1.capacities = None;
    v1.beat_state = Some("active".to_string());
    assert_eq!(pregate::node_from_v1(&v1).active_grants, 1);
}

#[test]
fn pregate_scheduler_admission_decisions() {
    use super::gate_pregate_scheduler_verified::spawn_gate_pregate_scheduler_decide_pregate_admission;

    let nodes = [
        pregate::PreGateNode {
            gate_capable: true,
            ready: true,
            active_grants: 0,
            free_slots: None,
        },
        pregate::PreGateNode {
            gate_capable: true,
            ready: true,
            active_grants: 1,
            free_slots: None,
        },
        pregate::PreGateNode {
            gate_capable: false,
            ready: true,
            active_grants: 0,
            free_slots: None,
        },
        pregate::PreGateNode {
            gate_capable: true,
            ready: false,
            active_grants: 0,
            free_slots: None,
        },
        pregate::PreGateNode {
            gate_capable: true,
            ready: true,
            active_grants: -1,
            free_slots: None,
        },
    ];
    assert_eq!(pregate::count_eligible_idle_nodes(&nodes), 1);

    assert_eq!(
        pregate::evaluate_admission(0, 4, true, &nodes, true, true),
        PregateVerdict::Admit
    );
    assert_eq!(
        pregate::evaluate_admission(0, 4, true, &nodes, false, true),
        PregateVerdict::RejectBaseStale
    );
    assert_eq!(
        pregate::evaluate_admission(0, 4, true, &nodes, true, false),
        PregateVerdict::RejectBaseStale
    );
    assert_eq!(
        pregate::evaluate_admission(4, 4, true, &nodes, true, true),
        PregateVerdict::RejectMaxInflight
    );
    // Clamping >64 enforces MAX_GATES ceiling.
    assert_eq!(
        pregate::evaluate_admission(64, 128, false, &[], true, true),
        PregateVerdict::RejectMaxInflight
    );
    assert_eq!(
        pregate::evaluate_admission(63, 128, false, &[], true, true),
        PregateVerdict::Admit
    );
    assert_eq!(
        pregate::evaluate_admission(1, 4, true, &nodes[1..], true, true),
        PregateVerdict::RejectNoIdleNode
    );
    assert_eq!(
        pregate::evaluate_admission(1, 4, false, &nodes[1..], true, true),
        PregateVerdict::Admit
    );
    assert_eq!(
        spawn_gate_pregate_scheduler_decide_pregate_admission(-1, 4, false, 0, true, true),
        PregateVerdict::RejectInvalidBounds
    );
    assert_eq!(
        spawn_gate_pregate_scheduler_decide_pregate_admission(0, 0, false, 0, true, true),
        PregateVerdict::RejectInvalidBounds
    );
    assert_eq!(
        spawn_gate_pregate_scheduler_decide_pregate_admission(0, 4, false, -1, true, true),
        PregateVerdict::RejectInvalidBounds
    );
}

fn prod_src(path: &str, content: &str) -> spawn_core::coord::ProductionSource {
    spawn_core::coord::ProductionSource {
        path: RepoPath::new(path).unwrap(),
        content: content.to_string(),
    }
}

#[test]
fn evaluate_pre_gate_privacy_reports_all_matches_across_files_and_rules() {
    let contract = contract();
    let protected = BTreeMap::new();
    // Construct synthetic tokens via concat! so this test file itself stays
    // clean under both Graft pre-receive checks and scan_privacy_secrets.
    let gh_pat = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
    let aws_key = concat!("ASIA", "IOSFODNN7EXAMPLE");
    let openai_key = concat!("sk-", "ant-api03-0123456789abcdef012345");
    let pem = concat!(
        "-----BEGIN ",
        "RSA PRIVATE ",
        "KEY-----\nMIIEowIBAAKCAQEA\n-----END ",
        "RSA PRIVATE ",
        "KEY-----"
    );
    let slack = concat!("xoxb-", "1234567890-abcdef");
    let gitlab = concat!("glpat-", "0123456789abcdefghij");
    let oauth = concat!("ya29.", "abcdefghijklmnopqrstuvwxyz");
    let google = concat!("AIza", "012345678901234567890123456789");
    let jwt = concat!("eyJ", "abcdefghij.", "klmnopqrst.", "uvwxyz0123");

    let sources = vec![
        prod_src(
            "src/registered.rs",
            &format!("let t = \"{gh_pat}\";\nlet k = \"{aws_key}\";"),
        ),
        prod_src(
            "src/second.rs",
            &format!("let o = \"{openai_key}\";\nlet p = \"{pem}\";"),
        ),
        prod_src(
            "src/third.rs",
            &format!(
                "let s = \"{slack}\";\nlet l = \"{gitlab}\";\nlet y = \"{oauth}\";\nlet g = \"{google}\";\nlet j = \"{jwt}\";"
            ),
        ),
    ];
    let changes = vec![
        added("src/registered.rs"),
        added("src/second.rs"),
        added("src/third.rs"),
    ];
    let violations = evaluate_pre_gate_contract_hygiene(
        &contract,
        &changes,
        &protected,
        &sources,
        Some(REGISTRY),
    );
    let privacy: Vec<_> = violations
        .iter()
        .filter(|v| v.invariant == "privacy")
        .collect();
    assert_eq!(
        privacy.len(),
        9,
        "expected all 9 rule hits, got {privacy:?}"
    );

    let rendered = format_hygiene_violations(&violations);
    for expected in [
        "privacy: github-pat in src/registered.rs",
        "privacy: aws-access-key in src/registered.rs",
        "privacy: private-key in src/second.rs",
        "privacy: openai-sk in src/second.rs",
        "privacy: slack-token in src/third.rs",
        "privacy: gitlab-pat in src/third.rs",
        "privacy: google-oauth-token in src/third.rs",
        "privacy: google-api-key in src/third.rs",
        "privacy: jwt in src/third.rs",
    ] {
        assert!(
            rendered.contains(expected),
            "missing '{expected}' in:\n{rendered}"
        );
    }
    assert!(
        !rendered.contains(gh_pat) && !rendered.contains(aws_key) && !rendered.contains(openai_key),
        "raw secret leaked into rejection:\n{rendered}"
    );
}

#[test]
fn evaluate_pre_gate_privacy_allows_clean_code_and_split_literals() {
    let contract = contract();
    let protected = BTreeMap::new();
    let clean_code = r#"
        let token = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
        let aws = concat!("AKIA", "IOSFODNN7EXAMPLE");
        let hdr = "X-sk-service-account-token: opaquevalue";
        let file = "model-sk-learn-feature-import.json";
        let label = "task-lifecycle-verification-check";
        let pub_hdr = "-----BEGIN PUBLIC KEY-----";
    "#;
    let violations = evaluate_pre_gate_contract_hygiene(
        &contract,
        &[added("src/registered.rs")],
        &protected,
        &[prod_src("src/registered.rs", clean_code)],
        Some(REGISTRY),
    );
    assert!(
        violations.is_empty(),
        "expected clean pass, got {violations:?}"
    );
}

#[test]
fn scan_privacy_secrets_covers_all_github_prefixes_akia_asia_and_elided_sk() {
    for prefix in ["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        let sample = format!("{prefix}{}", "a1b2c3d4e5f6g7h8i9j0");
        assert_eq!(
            scan_privacy_secrets(&sample),
            vec!["github-pat"],
            "{prefix}"
        );
    }
    for prefix in ["AKIA", "ASIA"] {
        let sample = format!("{prefix}{}", "0123456789ABCDEF");
        assert_eq!(
            scan_privacy_secrets(&sample),
            vec!["aws-access-key"],
            "{prefix}"
        );
    }
    let elided = concat!("sk-", "proj-...abcd1234");
    assert_eq!(scan_privacy_secrets(elided), vec!["openai-sk"]);
    assert!(scan_privacy_secrets(concat!("AKIA", "1234567890ABCDEFG")).is_empty());
    assert!(scan_privacy_secrets("short ghp_12345").is_empty());
    let phase18 = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/intent_spec_net_phase18.rs"
    ))
    .expect("read intent_spec_net_phase18.rs");
    assert_eq!(
        scan_privacy_secrets(&phase18),
        Vec::<&str>::new(),
        "intent_spec_net_phase18.rs must not contain contiguous secret literals"
    );
}

#[test]
fn format_hygiene_violations_keeps_all_privacy_lines_alongside_other_violations() {
    let mut violations = vec![PreGateHygieneViolation {
        invariant: "leases_respected",
        path: Some(RepoPath::new("outside/a.rs").unwrap()),
        detail: "modified outside/a.rs outside contract leases".to_string(),
    }];
    for i in 0..7 {
        let p = format!("src/f{i}.rs");
        violations.push(PreGateHygieneViolation {
            invariant: "privacy",
            path: Some(RepoPath::new(&p).unwrap()),
            detail: format!("github-pat in {p}"),
        });
    }
    let rendered = format_hygiene_violations(&violations);
    assert!(rendered.contains("[leases_respected] outside/a.rs:"));
    for i in 0..7 {
        assert!(
            rendered.contains(&format!("privacy: github-pat in src/f{i}.rs")),
            "missing f{i} in:\n{rendered}"
        );
    }
}
