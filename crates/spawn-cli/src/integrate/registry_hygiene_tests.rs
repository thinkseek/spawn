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
