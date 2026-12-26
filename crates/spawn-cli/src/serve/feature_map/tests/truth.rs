#![cfg(test)]

use serde_json::json;

use super::{
    TruthCache, compute_or_get_truth_answer, resolve_truth_target, with_test_default_project,
};
use crate::config::FeatureCoverageSource;
use crate::serve::feature_map::truth::load_feature_input_digests;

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

#[test]
fn load_feature_input_digests_snapshot_requires_matching_head_and_valid_map() {
    let dir = crate::test_scratch::TestScratch::new("fm", "truth-load-digests");
    let head_a = "a".repeat(40);
    let head_b = "b".repeat(40);
    let cov = dir.join("feature-coverage.json");
    let truth = dir.join("feature-truth.json");
    let reg = dir.join("registry.json");
    std::fs::write(
        &reg,
        serde_json::json!({
            "schema_version": spawn_core::feature_coverage::SCHEMA_VERSION,
            "initiative_id": "t",
            "boundary": {"project_name": "t", "description": "t", "included_categories": [], "exclusions": []},
            "features": []
        })
        .to_string(),
    )
    .unwrap();
    let real_sha = crate::feature_landings::sha256_hex(&std::fs::read(&reg).unwrap());
    let mut cov_val = crate::feature_inventory::api_coverage_payload(&dir, &reg).unwrap();
    cov_val["snapshot_head"] = json!(head_a);
    cov_val["registry_sha256"] = json!(real_sha);
    std::fs::write(&cov, cov_val.to_string()).unwrap();
    let src = FeatureCoverageSource::PrecomputedSnapshot { snapshot_path: cov };
    let good_digest = format!("sha256:{}", "c".repeat(64));
    std::fs::write(
        &truth,
        json!({
            "snapshot_head": head_a,
            "registry_sha256": real_sha,
            "feature_input_digests": {"cap-a": good_digest},
        })
        .to_string(),
    )
    .unwrap();
    let loaded = load_feature_input_digests(&src, &head_a).expect("valid digests");
    assert_eq!(loaded["cap-a"].to_string(), good_digest);
    assert!(load_feature_input_digests(&src, &head_b).is_none());

    std::fs::write(
        &truth,
        json!({"snapshot_head": head_a, "registry_sha256": real_sha, "feature_input_digests": {"cap-a": "not-a-sha"}}).to_string(),
    )
    .unwrap();
    assert!(load_feature_input_digests(&src, &head_a).is_none());
}
