#![cfg(test)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::{
    TruthCache, compute_or_get_truth_answer, resolve_truth_target, with_test_default_project,
};
use crate::serve::answers;

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("spawn-truth-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(root: &std::path::Path, args: &[&str]) -> String {
    let root_str = root.to_string_lossy().to_string();
    let mut full = vec!["-C", &root_str];
    full.extend_from_slice(args);
    crate::sources::test_git(&full).unwrap()
}

fn write_fixture_repo(root: &std::path::Path, declare_dep: bool, add_domain_file: bool) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("docs/feature-map")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub mod a;\npub mod b;\n").unwrap();
    std::fs::write(
        root.join("src/a.rs"),
        "use crate::b::val;\npub fn f() -> u32 { val() }\n",
    )
    .unwrap();
    std::fs::write(root.join("src/b.rs"), "pub fn val() -> u32 { 7 }\n").unwrap();

    let relations = if declare_dep {
        json!([{"kind": "depends_on", "target": "cap-b"}])
    } else {
        json!([])
    };
    let domain_files = if add_domain_file {
        json!(["src/lib.rs"])
    } else {
        json!([])
    };
    let registry = json!({
        "schema_version": 1,
        "initiative_id": "fx",
        "boundary": {
            "project_name": "TruthSample",
            "description": "Fixture for /api/features/truth",
            "included_categories": ["tracked-source"],
            "exclusions": []
        },
        "features": [
            {
                "id": "dom-root",
                "title": "Root Domain",
                "kind": "domain",
                "summary": "Domain root",
                "files": domain_files,
                "relations": [],
                "provenance": {}
            },
            {
                "id": "cap-a",
                "title": "Feature A",
                "kind": "capability",
                "parent": "dom-root",
                "summary": "Depends on B in code",
                "files": ["src/a.rs"],
                "relations": relations,
                "provenance": {}
            },
            {
                "id": "cap-b",
                "title": "Feature B",
                "kind": "capability",
                "parent": "dom-root",
                "summary": "Library base",
                "files": ["Cargo.toml", "src/b.rs", "src/lib.rs"],
                "relations": [],
                "provenance": {}
            }
        ]
    });
    std::fs::write(
        root.join("docs/feature-map/registry.json"),
        format!("{}\n", serde_json::to_string_pretty(&registry).unwrap()),
    )
    .unwrap();
}

fn init_git_commit(root: &std::path::Path, msg: &str) {
    if !root.join(".git").exists() {
        crate::sources::test_git(&[
            "init",
            "-q",
            "--initial-branch=main",
            &root.to_string_lossy(),
        ])
        .unwrap();
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", msg]);
}

fn snapshot_mtimes(root: &std::path::Path) -> BTreeMap<PathBuf, (u64, u128)> {
    let mut out = BTreeMap::new();
    for rel in [
        "Cargo.toml",
        "src/a.rs",
        "src/b.rs",
        "docs/feature-map/registry.json",
    ] {
        let p = root.join(rel);
        let meta = std::fs::metadata(&p).unwrap();
        let nanos = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        out.insert(p, (meta.len(), nanos));
    }
    out
}

#[test]
fn truth_payload_etag_cache_hit_and_invalidation_on_registry_and_head() {
    let repo = TempRepo::new("cache-invalidation");
    write_fixture_repo(&repo.0, false, true);
    init_git_commit(&repo.0, "initial");
    let reg_path = repo.0.join("docs/feature-map/registry.json");
    let before = snapshot_mtimes(&repo.0);

    let mut cache = TruthCache::new(16);
    let (first, hit1) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(!hit1);
    assert_eq!(first.status, 200);
    let etag1 = first.etag.as_deref().expect("weak etag").to_string();
    assert!(etag1.starts_with("W/\""));
    assert!(answers::not_modified(Some(&etag1), &etag1));

    // Strictly read-only: zero files on disk were modified.
    assert_eq!(snapshot_mtimes(&repo.0), before);

    let payload1: Value = serde_json::from_str(&first.body).unwrap();
    assert_eq!(payload1["project"], "TruthSample");
    assert_eq!(payload1["counts"]["under_declared"], 1);
    assert_eq!(payload1["counts"]["enforced_violations"], 1);
    assert_eq!(payload1["purity"]["clean"], false);
    assert_eq!(payload1["purity"]["counts"]["error"], 1);
    let head1 = payload1["git_head"].as_str().unwrap().to_string();

    // Repeated request hits cache and keeps exact weak ETag.
    let (second, hit2) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(hit2);
    assert_eq!(second.etag.as_deref(), Some(etag1.as_str()));

    // Editing registry.json changes mtime/size and invalidates the cache.
    write_fixture_repo(&repo.0, true, false);
    let (third, hit3) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(!hit3);
    let etag3 = third.etag.as_deref().expect("updated etag");
    assert_ne!(etag3, etag1);
    let payload3: Value = serde_json::from_str(&third.body).unwrap();
    assert_eq!(payload3["counts"]["under_declared"], 0);
    assert_eq!(payload3["counts"]["enforced_violations"], 0);
    assert_eq!(payload3["purity"]["clean"], true);

    // Committing to git changes HEAD and invalidates the cache even with identical registry bytes.
    init_git_commit(&repo.0, "declare dependency and clean domain");
    let (fourth, hit4) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(!hit4);
    let payload4: Value = serde_json::from_str(&fourth.body).unwrap();
    let head4 = payload4["git_head"].as_str().unwrap().to_string();
    assert_ne!(head4, head1);
    assert_ne!(fourth.etag.as_deref(), Some(etag3));
}

#[test]
fn truth_cache_evicts_oldest_entries_beyond_bound() {
    let mut cache = TruthCache::new(2);
    let ans = std::sync::Arc::new(answers::Answer {
        status: 200,
        body: "{}".to_string(),
        etag: Some("W/\"1\"".to_string()),
    });
    for idx in 0..4 {
        let key = super::TruthCacheKey {
            canonical_root: PathBuf::from(format!("/repo-{idx}")),
            canonical_registry: PathBuf::from(format!(
                "/repo-{idx}/docs/feature-map/registry.json"
            )),
            registry_mtime_nanos: 1,
            registry_size: 2,
            git_head: None,
            today: "2026-11-26".to_string(),
        };
        cache.insert(key, std::sync::Arc::clone(&ans));
    }
    assert_eq!(cache.entries.len(), 2);
    assert_eq!(cache.entries[0].0.canonical_root, PathBuf::from("/repo-2"));
    assert_eq!(cache.entries[1].0.canonical_root, PathBuf::from("/repo-3"));
}

#[test]
fn query_project_and_mission_resolution_enforces_boundaries() {
    let repo = TempRepo::new("query-resolve");
    write_fixture_repo(&repo.0, true, false);
    let reg_path = repo.0.join("docs/feature-map/registry.json");

    with_test_default_project(&repo.0, &reg_path, || {
        assert!(resolve_truth_target("").is_ok());
        assert!(resolve_truth_target("project=TruthSample").is_ok());
        assert!(resolve_truth_target("project=truthsample").is_ok());
        assert!(resolve_truth_target("project=default").is_ok());

        let (empty_st, empty_body) = resolve_truth_target("project=").unwrap_err();
        assert_eq!(empty_st, 400);
        assert_eq!(empty_body["code"], "bad_project");

        let (bare_st, bare_body) = resolve_truth_target("project").unwrap_err();
        assert_eq!(bare_st, 400);
        assert_eq!(bare_body["code"], "bad_project");

        let (missing_st, missing_body) =
            resolve_truth_target("project=../../etc/passwd").unwrap_err();
        assert_eq!(missing_st, 404);
        assert_eq!(missing_body["code"], "project_not_found");

        let (bad_mission_st, bad_mission_body) = resolve_truth_target("mission=abc").unwrap_err();
        assert_eq!(bad_mission_st, 400);
        assert_eq!(bad_mission_body["code"], "bad_mission");
    });

    let missing_default_reg = repo.0.join("docs/feature-map/missing.json");
    with_test_default_project(&repo.0, &missing_default_reg, || {
        let (st, body) = resolve_truth_target("project=default").unwrap_err();
        assert_eq!(st, 404);
        assert_eq!(body["code"], "project_not_found");
    });
}
