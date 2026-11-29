#![cfg(test)]

use serde_json::{Value, json};

use super::{
    OWNER_DEPLOYED_AT_MS, OWNER_LANDED_AT_MS, build_with_owner_landings, deploy_at, mission,
    owner_landing_at,
};

/// The answer over a mapping of three domains (one with no objective and
/// a deliverable, a research, a documentation and an objective child;
/// one that names objective 1; one with documentation children only),
/// with `crates/x/src/lib.rs` landed by the gated owner landing.
fn rollup_answer(landings: &Value, deploys: &Value) -> Value {
    let map_json = json!({
        "features": [
            {"id": "domain-rolled", "title": "Rolled domain", "kind": "domain",
             "files": ["crates/x/src/lib.rs"]},
            {"id": "cap-owner-landed", "title": "Owner landed", "kind": "capability",
             "parent": "domain-rolled", "files": ["crates/x/src/lib.rs"]},
            {"id": "cap-objective", "title": "Objective backed", "kind": "capability",
             "parent": "domain-rolled", "files": ["crates/y/src/lib.rs"],
             "sources": [{"kind": "objective", "objective": 3}]},
            {"id": "research-child", "title": "Research", "kind": "research-initiative",
             "parent": "domain-rolled", "files": ["docs/research.md"]},
            {"id": "docs-child", "title": "Docs", "kind": "capability",
             "parent": "domain-rolled", "files": ["docs/guide.md"]},
            {"id": "domain-objective", "title": "Objective domain", "kind": "domain",
             "files": ["crates/z/src/lib.rs"],
             "sources": [{"kind": "objective", "objective": 1}]},
            {"id": "cap-under-objective-domain", "title": "Under", "kind": "capability",
             "parent": "domain-objective", "files": ["crates/x/src/lib.rs"]},
            {"id": "domain-empty", "title": "Empty domain", "kind": "domain",
             "files": ["docs/empty.md"]},
            {"id": "docs-only-child", "title": "Docs only", "kind": "slice",
             "parent": "domain-empty", "files": ["docs/only.md"]}
        ]
    });
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-rollup-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let map_path = dir.join("features.json");
    std::fs::write(&map_path, map_json.to_string()).expect("write map");
    let mut row = mission();
    row["features_file"] = json!(map_path.display().to_string());
    let anchor = deploys
        .as_array()
        .and_then(|deploys| deploys.first())
        .cloned()
        .unwrap_or(Value::Null);
    let answer = build_with_owner_landings(
        &[row],
        &json!({"landings": landings, "verifications": []}),
        deploys,
        &anchor,
        &json!([]),
        &owner_landing_at("crates/x/src/lib.rs"),
        42,
    );
    let _ = std::fs::remove_dir_all(&dir);
    answer
}

/// The row of feature `id` in a one-mission answer.
fn feature_in(answer: &Value, id: &str) -> Value {
    answer["missions"][0]["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|feature| feature["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("{id} in {answer}"))
}

/// Every row's `planned` is `!implemented`, rolled-up domains included:
/// the field is kept only for spawn-android, which reads it, and must
/// never say something `implemented` does not.
fn assert_planned_is_not_implemented(answer: &Value) {
    let mut rows = 0;
    for mission in answer["missions"].as_array().into_iter().flatten() {
        for row in mission["features"].as_array().into_iter().flatten() {
            let implemented = row["implemented"].as_bool().expect("implemented is a bool");
            assert_eq!(row["planned"], json!(!implemented), "{row}");
            rows += 1;
        }
    }
    assert!(rows > 0, "{answer}");
}

/// `planned` mirrors `implemented` in every row, before and after a
/// landing, for capabilities and rolled-up domains alike.
#[test]
fn planned_is_written_as_not_implemented_in_every_row() {
    let landed =
        json!([{"mission": 4, "objective": 3, "task": 30, "landed_ms": 100, "event": 102}]);
    for (landings, deploys) in [
        (json!([]), json!([])),
        (json!([]), json!([deploy_at(OWNER_DEPLOYED_AT_MS)])),
        (landed.clone(), json!([])),
        (landed, json!([deploy_at(OWNER_DEPLOYED_AT_MS)])),
    ] {
        let answer = rollup_answer(&landings, &deploys);
        assert_planned_is_not_implemented(&answer);
        let domain = feature_in(&answer, "domain-rolled");
        assert!(domain["rollup"].is_object(), "{domain}");
    }
}

/// A domain that names no objective is rolled up from its direct
/// deliverable children: implemented when all of them are, live when all
/// of them are, and its gap names the children behind. Research and
/// documentation-only children are not deliverables.
#[test]
fn a_domain_without_objectives_rolls_up_its_direct_children() {
    // Objective 3 never landed: one child planned holds the domain at
    // planned, and the gap names the children behind.
    let answer = rollup_answer(&json!([]), &json!([deploy_at(OWNER_DEPLOYED_AT_MS)]));
    assert_eq!(feature_in(&answer, "cap-owner-landed")["state"], "live");
    assert_eq!(feature_in(&answer, "cap-objective")["state"], "planned");
    let domain = feature_in(&answer, "domain-rolled");
    assert_eq!(domain["state"], "planned", "{domain}");
    assert_eq!(domain["implemented"], false);
    assert_eq!(
        domain["rollup"]["children"],
        json!(["cap-owner-landed", "cap-objective"]),
        "research and documentation-only children are not rolled up"
    );
    let behind = domain["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|gap| gap["kind"] == "children_behind")
        .expect("the gap names the children behind");
    assert_eq!(
        behind["features"],
        json!([{"id": "cap-owner-landed", "state": "live"},
               {"id": "cap-objective", "state": "planned"}])
    );
    assert!(
        !domain["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "no_objective"),
        "{domain}"
    );

    // Objective 3 lands before the deploy: every child is live, so the
    // domain is live; never verified while the owner landing is not.
    let answer = rollup_answer(
        &json!([{"mission": 4, "objective": 3, "task": 30, "landed_ms": 100, "event": 102}]),
        &json!([deploy_at(OWNER_DEPLOYED_AT_MS)]),
    );
    let domain = feature_in(&answer, "domain-rolled");
    assert_eq!(domain["state"], "live", "{domain}");
    assert_eq!(domain["implemented"], true);
    assert_eq!(domain["live"], true);
    assert_eq!(domain["verified"], false);
    assert_eq!(domain["complete"], false);
    assert_eq!(domain["blocked"], Value::Null);
    assert_eq!(
        domain["evidence"]["newest_landing_at_ms"],
        OWNER_LANDED_AT_MS
    );
    // The two children, the domain and the owner-landed capability under
    // the objective domain.
    assert_eq!(answer["missions"][0]["counts"]["live"], 4, "{answer}");

    // Without a deploy both children are implemented, and so is the
    // domain.
    let answer = rollup_answer(
        &json!([{"mission": 4, "objective": 3, "task": 30, "landed_ms": 100, "event": 102}]),
        &json!([]),
    );
    assert_eq!(feature_in(&answer, "domain-rolled")["state"], "implemented");
}

/// A domain that names objectives keeps its own derivation whatever its
/// children did, and one with documentation children only stays planned.
#[test]
fn a_domain_with_objectives_or_no_deliverable_child_is_not_rolled_up() {
    let answer = rollup_answer(
        &json!([{"mission": 4, "objective": 3, "task": 30, "landed_ms": 100, "event": 102}]),
        &json!([]),
    );
    // A domain that names objectives keeps its own derivation (objective
    // 1 never landed), whatever its children did; one with only
    // documentation children stays planned.
    let objective_domain = feature_in(&answer, "domain-objective");
    assert_eq!(objective_domain["state"], "planned", "{objective_domain}");
    assert_eq!(objective_domain["rollup"], Value::Null);
    assert_eq!(
        feature_in(&answer, "cap-under-objective-domain")["state"],
        "implemented"
    );
    let empty = feature_in(&answer, "domain-empty");
    assert_eq!(empty["state"], "planned", "{empty}");
    assert_eq!(empty["rollup"], Value::Null);
}
