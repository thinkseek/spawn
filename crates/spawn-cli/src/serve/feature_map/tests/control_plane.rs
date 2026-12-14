#![cfg(test)]

use serde_json::{Value, json};
use std::collections::BTreeMap;

use super::{
    ControlPlaneFallback, MapOptions, build_with_fallback, mission, specs_for_with_fallback,
};

#[test]
fn control_plane_fallback_loads_registry_when_mission_has_no_mapping() {
    let dir = std::env::temp_dir().join(format!("spawn-fm-cp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let reg = dir.join("registry.json");
    std::fs::write(
        &reg,
        serde_json::to_string(&json!({
            "schema_version": 1, "initiative_id": "t559u",
            "boundary": {"project_name": "Spawn", "description": "Spawn", "included_categories": [], "exclusions": []},
            "features": [{"id": "dom-core", "title": "Core", "kind": "domain", "summary": "Core", "files": [], "relations": [], "provenance": {}}]
        }))
        .unwrap(),
    )
    .unwrap();
    let fb = ControlPlaneFallback {
        registry: &reg,
        canonical_spawn_repo: None,
    };
    let m = mission();
    let (specs, _, _) = specs_for_with_fallback(&m, Some(fb));
    assert!(!specs.is_empty());
    let empty_truth = BTreeMap::new();
    let built = build_with_fallback(
        &[m],
        &json!([]),
        &Value::Null,
        &json!([]),
        MapOptions {
            release_head: None,
            fallback: Some(fb),
            canonical: fb.canonical_spawn_repo,
            single_truth: &empty_truth,
            now: 0,
        },
    );
    assert!(built["missions"].is_array());
    let _ = std::fs::remove_dir_all(&dir);
}
