#![cfg(test)]

use serde_json::{Value, json};

use super::{
    OWNER_DEPLOYED_AT_MS, OWNER_LANDED_AT_MS, build_with_owner_landings, deploy_at, mission,
    owner_landing_at,
};

/// The answer over a mapping of three domains (one with no objective and
/// a deliverable, a research, a documentation and an objective child; one
/// that names objective 1, with an owner-landed child and a child of
/// objective 5, which never lands; one with a documentation child only),
/// with `crates/x/src/lib.rs` and `docs/guide.md` landed by the gated owner
/// landing.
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
            {"id": "cap-never-landed", "title": "Never landed", "kind": "capability",
             "parent": "domain-objective", "files": ["crates/w/src/lib.rs"],
             "sources": [{"kind": "objective", "objective": 5}]},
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
    let mut owner = owner_landing_at("crates/x/src/lib.rs");
    let files = owner.get_mut(&4).expect("mission 4");
    let landing = files["crates/x/src/lib.rs"].clone();
    files.insert("docs/guide.md".to_string(), landing);
    let answer = build_with_owner_landings(
        &[row],
        &json!({"landings": landings, "verifications": []}),
        deploys,
        &anchor,
        &json!([]),
        &owner,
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
/// of them are, and its gap names the children behind. A research child is
/// not a deliverable; a documentation child delivers its documents.
#[test]
fn a_domain_without_objectives_rolls_up_its_direct_children() {
    // Objective 3 never landed: one child planned holds the domain at
    // planned, and the gap names the children behind.
    let answer = rollup_answer(&json!([]), &json!([deploy_at(OWNER_DEPLOYED_AT_MS)]));
    assert_eq!(feature_in(&answer, "cap-owner-landed")["state"], "live");
    assert_eq!(feature_in(&answer, "cap-objective")["state"], "planned");
    assert_eq!(feature_in(&answer, "docs-child")["state"], "live");
    let domain = feature_in(&answer, "domain-rolled");
    assert_eq!(domain["state"], "planned", "{domain}");
    assert_eq!(domain["implemented"], false);
    assert_eq!(
        domain["rollup"],
        json!({"kind": "direct_children",
               "children": ["cap-owner-landed", "cap-objective", "docs-child"]}),
        "a research child is not rolled up"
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
               {"id": "cap-objective", "state": "planned"},
               {"id": "docs-child", "state": "live"}])
    );
    assert!(
        behind["detail"]
            .as_str()
            .unwrap()
            .starts_with("the domain names no objective; 3 of its 3 direct capabilities"),
        "{behind}"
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
    // The three children, the domain and the owner-landed capability under
    // the objective domain.
    assert_eq!(answer["missions"][0]["counts"]["live"], 5, "{answer}");

    // Without a deploy all three children are implemented, and so is the
    // domain.
    let answer = rollup_answer(
        &json!([{"mission": 4, "objective": 3, "task": 30, "landed_ms": 100, "event": 102}]),
        &json!([]),
    );
    assert_eq!(feature_in(&answer, "domain-rolled")["state"], "implemented");
}

/// C3 of the 11-30 capability map audit: a domain that names objectives
/// is no further than the least advanced of its own objectives and its
/// direct children. Its objective landed and deployed no longer makes it
/// live (and complete) while a child is planned, as `domain-missions-fleet`
/// was over two planned children; one whose children all hold is live.
#[test]
fn a_domain_that_names_objectives_is_no_further_than_its_children() {
    let deploys = json!([deploy_at(OWNER_DEPLOYED_AT_MS)]);
    // Objective 1 (the domain's own) landed before the deploy; objective
    // 5 (cap-never-landed) never lands.
    let own_landed =
        json!([{"mission": 4, "objective": 1, "task": 10, "landed_ms": 100, "event": 101}]);
    let answer = rollup_answer(&own_landed, &deploys);
    assert_eq!(
        feature_in(&answer, "cap-under-objective-domain")["state"],
        "live"
    );
    assert_eq!(feature_in(&answer, "cap-never-landed")["state"], "planned");
    let domain = feature_in(&answer, "domain-objective");
    assert_eq!(domain["state"], "planned", "{domain}");
    assert_eq!(domain["implemented"], false);
    assert_eq!(domain["live"], false);
    assert_eq!(domain["complete"], false);
    assert_eq!(
        domain["rollup"],
        json!({"kind": "objectives_and_direct_children",
               "children": ["cap-under-objective-domain", "cap-never-landed"]})
    );
    let behind = domain["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|gap| gap["kind"] == "children_behind")
        .expect("the children behind");
    assert_eq!(
        behind["detail"],
        "2 of its 2 direct capabilities are not yet live and verified"
    );
    // Its own unverified objective is still named.
    assert!(
        domain["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "unverified" && gap["objectives"] == json!([1])),
        "{domain}"
    );

    // Objective 5 lands too: every child holds, and so does the domain.
    let all_landed = json!([
        {"mission": 4, "objective": 1, "task": 10, "landed_ms": 100, "event": 101},
        {"mission": 4, "objective": 5, "task": 50, "landed_ms": 110, "event": 111}
    ]);
    let answer = rollup_answer(&all_landed, &deploys);
    let domain = feature_in(&answer, "domain-objective");
    assert_eq!(domain["state"], "live", "{domain}");
    assert_eq!(domain["implemented"], true);
    assert_eq!(domain["verified"], false);
    assert_eq!(domain["complete"], false);
    assert_eq!(
        domain["evidence"]["newest_landing_at_ms"],
        OWNER_LANDED_AT_MS
    );

    // Its own objective never landed: the domain's own evidence holds it,
    // whatever its children did.
    let answer = rollup_answer(
        &json!([{"mission": 4, "objective": 5, "task": 50, "landed_ms": 110, "event": 111}]),
        &deploys,
    );
    let domain = feature_in(&answer, "domain-objective");
    assert_eq!(feature_in(&answer, "cap-never-landed")["state"], "live");
    assert_eq!(domain["state"], "planned", "{domain}");
}

/// A domain whose only child is documentation rolls up from it: planned
/// while the documents never landed.
#[test]
fn a_documentation_child_holds_its_domain() {
    let answer = rollup_answer(&json!([]), &json!([deploy_at(OWNER_DEPLOYED_AT_MS)]));
    let empty = feature_in(&answer, "domain-empty");
    assert_eq!(empty["state"], "planned", "{empty}");
    assert_eq!(
        empty["rollup"],
        json!({"kind": "direct_children", "children": ["docs-only-child"]})
    );
    assert_eq!(feature_in(&answer, "docs-only-child")["state"], "planned");
}
