#![cfg(test)]

use serde_json::json;

use super::{
    TruthCache, compute_or_get_truth_answer, resolve_truth_target, with_test_default_project,
};
use crate::config::FeatureCoverageSource;

#[test]
fn truth_target_and_cache_compute_serve_and_hit_matrix() {
    let dir = std::env::temp_dir().join(format!("spawn-truth-m-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("docs/feature-map")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
    let reg_path = dir.join("docs/feature-map/registry.json");
    let reg = json!({
        "schema_version": 1, "initiative_id": "fx",
        "boundary": {"project_name": "fx", "description": "t", "included_categories": ["tracked-source"], "exclusions": []},
        "features": [{"id": "cap-a", "title": "A", "kind": "capability", "summary": "A", "files": ["Cargo.toml", "src/lib.rs"], "relations": [], "provenance": {}, "verification": {"check": {"kind": "test", "command": "cargo test -p fx"}}}]
    });
    std::fs::write(&reg_path, serde_json::to_string_pretty(&reg).unwrap()).unwrap();

    crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::LiveRepo {
            root: dir.clone(),
            registry: reg_path.clone(),
        },
        || {
            with_test_default_project(&dir, &reg_path, || {
                let (repo_root, _) = resolve_truth_target("").unwrap();
                assert_eq!(repo_root, dir);
                let mut cache = TruthCache::new(4);
                let (a1, _) =
                    compute_or_get_truth_answer(&dir, &reg_path, "2026-12-14", &mut cache);
                let (a2, _) =
                    compute_or_get_truth_answer(&dir, &reg_path, "2026-12-14", &mut cache);
                assert_eq!(a1.status, 200);
                assert_eq!(a1.etag, a2.etag);
                let payload: serde_json::Value = serde_json::from_str(&a1.body).unwrap();
                let digest = payload["feature_input_digests"]["cap-a"].as_str().unwrap();
                assert_eq!(digest.len(), 71);
                assert!(digest.starts_with("sha256:"));
                assert!(
                    digest[7..]
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                );
            });
        },
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn snapshot_truth_refuses_uppercase_hex_snapshot_head() {
    let dir = crate::test_scratch::TestScratch::new("fm", "truth-upper-oid");
    let cov = dir.join("feature-coverage.json");
    let truth = dir.join("feature-truth.json");
    let upper = "A".repeat(40);
    std::fs::write(&cov, "{}").unwrap();
    std::fs::write(
        &truth,
        json!({"snapshot_head": upper, "registry_sha256": "b".repeat(64)}).to_string(),
    )
    .unwrap();
    crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot { snapshot_path: cov },
        || {
            let ans = crate::serve::feature_map::feature_truth_answer("");
            assert_eq!(ans.status, 503);
            assert!(ans.body.contains("lowercase hex"), "{}", ans.body);
        },
    );
}
