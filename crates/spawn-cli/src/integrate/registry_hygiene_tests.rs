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
