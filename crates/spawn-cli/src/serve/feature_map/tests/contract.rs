#![cfg(test)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{MapOptions, build_with_fallback};
use crate::config::FeatureCoverageSource;
use crate::feature_inventory::api_coverage_payload_from_source;
use crate::serve::feature_map::build_truth_payload;

const CONTRACT_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const CONTRACT_NOW_MS: i64 = 1_765_000_000_000;
const CONTRACT_TODAY: &str = "2026-12-06";

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/test/fixtures/feature-contract.json")
}

fn temp_dir(tag: &str) -> crate::test_scratch::TestScratch {
    crate::test_scratch::TestScratch::new("fm", tag)
}

fn empty_prov(objs: &[&str]) -> Value {
    json!({
        "objectives": objs, "tasks": [], "agents": [], "commits": [],
        "tests": [], "deploys": [], "artifacts": [], "discussions": []
    })
}

fn write_code_registry(dir: &Path) -> PathBuf {
    let path = dir.join("docs/feature-map/registry.json");
    std::fs::create_dir_all(path.parent().unwrap()).expect("create registry dir");
    let registry = json!({
        "schema_version": 1, "initiative_id": "contract",
        "boundary": {
            "project_name": "ContractSample",
            "description": "Deterministic contract fixture registry",
            "included_categories": ["tracked-source"], "exclusions": []
        },
        "intent": [{
            "id": "intent-contract",
            "statement": "Contract capabilities trace back to a root intent.",
            "examples": ["a capability with a derived_from link"],
            "counterexamples": ["an unlinked internal shell"]
        }],
        "features": [
            {"id": "cap-contract-code", "title": "Contract Code Feature", "kind": "capability",
             "parent": null, "summary": "A code-mapped feature for the contract fixture.",
             "files": ["crates/contract/src/lib.rs"],
             "relations": [{"kind": "depends_on", "target": "cap-contract-kernel"}],
             "derives_from": ["intent-contract"], "provenance": empty_prov(&["1/001"])},
            {"id": "cap-contract-kernel", "title": "Contract Kernel", "kind": "capability",
             "parent": null, "summary": "Shared kernel.", "files": [], "relations": [],
             "derives_from": ["intent-contract"], "provenance": empty_prov(&[])}
        ]
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&registry).unwrap()).expect("write registry");
    path
}

fn write_synthetic_workspace(parent: &Path) -> PathBuf {
    let root = parent.join("synth");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).expect("create synth src");
    std::fs::create_dir_all(root.join("docs/feature-map")).expect("create synth docs");
    for (rel, body) in [
        (
            "Cargo.toml",
            "[package]\nname = \"contract-sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\npath = \"src/lib.rs\"\n",
        ),
        (
            "src/lib.rs",
            "//! Contract sample crate root.\n//! It declares both modules but does not call across the capability\n//! boundary; the only cross-capability import is `a` -> `b`, which\n//! `cap-a` declares as `depends_on cap-b`.\nmod a;\nmod b;\n",
        ),
        (
            "src/a.rs",
            "use crate::b::answer;\n\npub fn run() -> i32 {\n    answer() + 1\n}\n",
        ),
        ("src/b.rs", "pub fn answer() -> i32 {\n    42\n}\n"),
    ] {
        std::fs::write(root.join(rel), body).expect("write synth source");
    }
    let prov = empty_prov(&[]);
    let registry = json!({
        "schema_version": 1, "initiative_id": "contract-synth",
        "boundary": {
            "project_name": "ContractSample",
            "description": "Deterministic closed synthetic workspace for the contract fixture.",
            "included_categories": ["tracked-source", "untracked-in-scope-artifacts"],
            "exclusions": []
        },
        "intent": [{
            "id": "intent-synth",
            "statement": "The synthetic capabilities trace to one root intent.",
            "examples": ["a capability with a declared dependency"],
            "counterexamples": ["an unowned file"]
        }],
        "features": [
            {"id": "dom-root", "title": "Contract Sample Domain", "kind": "domain", "parent": null,
             "summary": "Root domain grouping the two synthetic capabilities.", "files": [],
             "relations": [{"kind": "contains", "target": "cap-a"}, {"kind": "contains", "target": "cap-b"}],
             "derives_from": ["intent-synth"], "provenance": prov},
            {"id": "cap-a", "title": "Synthetic Capability A", "kind": "capability", "parent": "dom-root",
             "summary": "Owns a.rs and depends on cap-b for the answer.", "files": ["src/a.rs"],
             "relations": [{"kind": "depends_on", "target": "cap-b"}],
             "derives_from": ["intent-synth"], "provenance": prov},
            {"id": "cap-b", "title": "Synthetic Capability B", "kind": "capability", "parent": "dom-root",
             "summary": "Owns the crate root, manifest and b.rs kernel.",
             "files": ["Cargo.toml", "src/lib.rs", "src/b.rs", "docs/feature-map/registry.json"],
             "relations": [], "derives_from": ["intent-synth"], "provenance": prov}
        ]
    });
    std::fs::write(
        root.join("docs/feature-map/registry.json"),
        serde_json::to_vec_pretty(&registry).unwrap(),
    )
    .expect("write synth registry");
    root
}

fn build_contract(missions: &[Value], live_anchor: &Value, release_head: Option<&str>) -> Value {
    let empty_truth = BTreeMap::new();
    build_with_fallback(
        missions,
        &json!([]),
        live_anchor,
        &json!([]),
        MapOptions {
            release_head,
            fallback: None,
            canonical: None,
            single_truth: &empty_truth,
            now: CONTRACT_NOW_MS,
        },
    )
}

fn contract_features_answer(code_registry: &Path) -> Value {
    let missions = vec![
        json!({
            "id": 1, "text": "Spawn Code", "state": "active", "sources": [], "gate": null,
            "accept": "review", "halted": null, "baseline": null,
            "features_file": code_registry.display().to_string(), "backlog": null,
            "objectives": [{"id": 1, "title": "Code objective", "status": "open", "landings": [],
                            "solved_on_base": null,
                            "adt_contract": {"summary": "One closed enum", "types": ["enum Kind"],
                                             "invariants": ["No duplicate rows"]}}],
            "tasks": []
        }),
        json!({
            "id": 2, "text": "Media Library", "state": "active", "sources": [], "gate": null,
            "accept": "review", "halted": null, "baseline": null, "features_file": Value::Null,
            "backlog": "/srv/media/backlog", "backlog_error": null,
            "objectives": [{"id": 1, "title": "Media asset catalog", "status": "open",
                            "landings": [], "solved_on_base": null}],
            "tasks": []
        }),
    ];
    let live_anchor = json!({
        "event": 900_001, "at_ms": 1_765_000_000_000_i64, "ok": true,
        "head": CONTRACT_HEAD, "by": "release", "reason": ""
    });
    build_contract(&missions, &live_anchor, None)
}

fn mission(answer: &Value, id: i64) -> &Value {
    answer["missions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .unwrap_or_else(|| panic!("mission {id} present"))
}

#[test]
fn features_payload_carries_server_build_head_and_closed_truth_supported() {
    let dir = temp_dir("feature-contract");
    let answer = contract_features_answer(&write_code_registry(&dir));
    assert_eq!(answer["server_build_head"], json!(CONTRACT_HEAD));
    assert_eq!(answer["generated_at_ms"], json!(CONTRACT_NOW_MS));

    let code = mission(&answer, 1);
    assert_eq!(code["truth_supported"], json!(true));
    assert_eq!(code["mapping"]["kind"], json!("file"));
    assert!(code["mapping"]["error"].is_null());
    assert_eq!(code["intent"][0]["id"], json!("intent-contract"));
    let code_features = code["features"].as_array().expect("features");
    for feature in code_features {
        assert_eq!(feature["derives_from"], json!(["intent-contract"]));
    }
    let contract_code = code_features
        .iter()
        .find(|f| f["id"] == "cap-contract-code")
        .expect("cap-contract-code");
    assert_eq!(contract_code["objectives"], json!([1]));
    assert_eq!(
        contract_code["objective_rows"],
        json!([{"id": 1, "title": "Code objective", "status": "open",
                "adt_contract": {"summary": "One closed enum", "types": ["enum Kind"],
                                 "invariants": ["No duplicate rows"]}}])
    );

    let media = mission(&answer, 2);
    assert_eq!(media["truth_supported"], json!(false));
    assert_eq!(media["mapping"]["kind"], json!("objectives"));
    assert!(media["mapping"]["path"].is_null());
    assert_eq!(media["intent"], json!([]));
    assert_eq!(media["features"][0]["derives_from"], json!([]));
    assert!(code["truth_supported"].is_boolean());
    assert!(media["truth_supported"].is_boolean());
    assert!(answer["server_build_head"].is_string());
}

#[test]
fn live_file_mapping_without_features_file_reports_truth_unsupported() {
    let dir = temp_dir("feature-contract-live-no-reg");
    let reg_text = std::fs::read_to_string(write_code_registry(&dir)).expect("read registry");
    let missions = vec![
        json!({
            "id": 15, "text": "Media Wave 2", "state": "active", "sources": [], "gate": null,
            "accept": "review", "halted": null, "baseline": null, "features_file": Value::Null,
            "feature_map_live": {
                "registry_path": "docs/feature-map/registry.json",
                "registry": reg_text,
                "head_commit": CONTRACT_HEAD,
            },
            "backlog": null, "backlog_error": null,
            "objectives": [{"id": 1, "title": "Wave 2", "status": "open", "landings": [], "solved_on_base": null}],
            "tasks": []
        }),
        json!({
            "id": 16, "text": "Configured Repo", "state": "active", "sources": [], "gate": null,
            "accept": "review", "halted": null, "baseline": null,
            "features_file": "docs/feature-map/registry.json",
            "feature_map_live": {
                "registry_path": "docs/feature-map/registry.json",
                "registry": reg_text,
                "head_commit": CONTRACT_HEAD,
            },
            "backlog": null, "backlog_error": null,
            "objectives": [{"id": 1, "title": "Configured", "status": "open", "landings": [], "solved_on_base": null}],
            "tasks": []
        }),
    ];
    let live_anchor = json!({
        "event": 900_002, "at_ms": 1_765_000_000_000_i64, "ok": true,
        "head": CONTRACT_HEAD, "by": "release", "reason": ""
    });
    let answer = build_contract(&missions, &live_anchor, None);

    let unconfigured = mission(&answer, 15);
    assert_eq!(unconfigured["mapping"]["kind"], json!("file"));
    assert_eq!(unconfigured["truth_supported"], json!(false));

    let configured = mission(&answer, 16);
    assert_eq!(configured["mapping"]["kind"], json!("file"));
    assert_eq!(configured["truth_supported"], json!(true));
}

#[test]
fn checked_in_fixture_locks_the_contract() {
    let path = fixture_path();
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read contract fixture {}: {e}", path.display()));
    let fixture: Value = serde_json::from_str(&raw).expect("contract fixture is JSON");
    assert_eq!(fixture["schema"], json!("spawn-feature-contract/v1"));

    let features = &fixture["features_response"];
    assert_eq!(features["server_build_head"], json!(CONTRACT_HEAD));
    let (code, media) = (mission(features, 1), mission(features, 2));
    assert_eq!(code["truth_supported"], json!(true));
    assert_eq!(code["mapping"]["kind"], json!("file"));
    assert_eq!(code["intent"][0]["id"], json!("intent-contract"));
    let contract_code = code["features"]
        .as_array()
        .expect("features")
        .iter()
        .find(|f| f["id"] == "cap-contract-code")
        .expect("cap-contract-code");
    assert_eq!(contract_code["derives_from"], json!(["intent-contract"]));
    assert_eq!(contract_code["objective_rows"][0]["id"], json!(1));
    assert_eq!(
        contract_code["objective_rows"][0]["adt_contract"]["summary"],
        json!("One closed enum")
    );
    assert_eq!(media["truth_supported"], json!(false));
    assert_eq!(media["mapping"]["kind"], json!("objectives"));
    assert_eq!(media["intent"], json!([]));

    let truth = &fixture["truth_response"];
    assert_eq!(truth["schema_version"], json!(1));
    assert_eq!(truth["counts"]["enforced_violations"], json!(0));
    assert!(truth["findings"].is_array());
    assert_eq!(truth["purity"]["clean"], json!(true));

    let coverage = &fixture["coverage_response"];
    assert!(coverage["features"].is_array());
    assert_eq!(coverage["report"]["counts"]["unassociated_wild"], json!(0));
    assert_eq!(coverage["report"]["counts"]["stale_references"], json!(0));
}

#[test]
fn export_contract_fixture() {
    if std::env::var("SPAWN_REGEN_CONTRACT_FIXTURE").is_err() {
        return;
    }
    let dir = temp_dir("feature-contract");
    let features = contract_features_answer(&write_code_registry(&dir));
    let synth_root = write_synthetic_workspace(&dir)
        .canonicalize()
        .expect("canonicalize synth root");
    let synth_registry = synth_root.join("docs/feature-map/registry.json");
    let truth = build_truth_payload(
        &synth_root,
        &synth_registry,
        Some(CONTRACT_HEAD),
        CONTRACT_TODAY,
    )
    .expect("build truth payload");
    let coverage = api_coverage_payload_from_source(&FeatureCoverageSource::LiveRepo {
        root: synth_root.clone(),
        registry: synth_registry,
    })
    .expect("build coverage payload");

    let mut fixture = json!({
        "schema": "spawn-feature-contract/v1", "generated_for": "Stream A2 Scenarios 1/4/5",
        "features_response": features, "truth_response": truth, "coverage_response": coverage,
    });
    let sanitize = |value: &mut Value, with_synth: bool| {
        let mut text = serde_json::to_string(value).unwrap();
        if with_synth {
            text = text.replace(&synth_root.display().to_string(), "<spawn-root>");
        }
        text = text.replace(&dir.display().to_string(), "<contract-temp-root>");
        *value = serde_json::from_str(&text).unwrap();
    };
    sanitize(&mut fixture["features_response"], false);
    sanitize(&mut fixture["truth_response"], true);
    sanitize(&mut fixture["coverage_response"], true);

    let path = fixture_path();
    std::fs::create_dir_all(path.parent().unwrap()).expect("fixtures dir");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&fixture).unwrap() + "\n",
    )
    .expect("write contract fixture");
    println!("wrote {}", path.display());
}

#[test]
fn release_build_head_reads_head_rejects_symlinks_and_falls_back_to_live_anchor() {
    use super::super::sources::release_build_head;

    let dir = temp_dir("release-build-head");
    let (snap_head, legacy_head) = ("a".repeat(40), "b".repeat(40));
    let write_snap = |name: &str, body: Value| {
        let p = dir.join(name);
        std::fs::write(&p, body.to_string()).expect("write snapshot");
        p
    };
    let snap_path = write_snap(
        "feature-coverage.json",
        json!({"snapshot_head": snap_head, "head": legacy_head}),
    );
    let head_only = write_snap("head-only.json", json!({"head": legacy_head}));
    let bad_hex = write_snap(
        "bad-hex.json",
        json!({"snapshot_head": "not-a-valid-commit"}),
    );
    for (p, want) in [
        (&snap_path, Some(snap_head.clone())),
        (&head_only, Some(legacy_head.clone())),
        (&bad_hex, None),
    ] {
        assert_eq!(
            release_build_head(&FeatureCoverageSource::PrecomputedSnapshot {
                snapshot_path: p.clone()
            }),
            want
        );
    }

    #[cfg(unix)]
    {
        let sym_path = dir.join("symlink-coverage.json");
        std::os::unix::fs::symlink(&snap_path, &sym_path).expect("create symlink");
        assert_eq!(
            release_build_head(&FeatureCoverageSource::PrecomputedSnapshot {
                snapshot_path: sym_path
            }),
            None,
            "O_NOFOLLOW must refuse symlinks"
        );
    }

    assert_eq!(
        release_build_head(&FeatureCoverageSource::LiveRepo {
            root: dir.0.clone(),
            registry: dir.join("registry.json"),
        }),
        None
    );

    let live_anchor = json!({"ok": true, "head": legacy_head});
    assert_eq!(
        build_contract(&[], &live_anchor, Some(&snap_head))["server_build_head"],
        json!(snap_head)
    );
    assert_eq!(
        build_contract(&[], &live_anchor, None)["server_build_head"],
        json!(legacy_head)
    );
}
