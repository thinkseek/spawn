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
