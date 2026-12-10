#![cfg(test)]

use std::path::Path;

use serde_json::{Value, json};

use super::{build, fallback_specs, mission, parse_mapping, read_mapping};

/// A mapping is identities and links only, native or external; a typo,
/// a duplicate objective or a non-http link is refused rather than
/// silently dropped.
#[test]
fn a_mapping_is_checked_and_holds_no_status() {
    let good = json!({"features": [
        {"id": "feature-map", "title": "Feature map",
         "summary": "capabilities",
         "sources": [
            {"kind": "objective", "objective": 488},
            {"kind": "objective", "mission": 4, "objective": 489},
            {"kind": "issue", "ref": "63", "title": "map",
             "url": "https://github.com/thinkseek/spawn/issues/63"},
            {"kind": "pr", "ref": "69", "url": "https://github.com/thinkseek/spawn/pull/69"},
            {"kind": "mission", "mission": 7},
            {"kind": "task", "task": 544},
            {"kind": "verification", "objective": 488},
            {"kind": "deploy", "event": 123},
            {"kind": "request", "ref": "owner-2026-11-21", "title": "make a feature map"}
         ]},
        {"id": "other", "title": "Other",
         "sources": [{"kind": "objective", "objective": 490}]}
    ]});
    let specs = parse_mapping(&good, 4).expect("a good mapping");
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].objectives, vec![488, 489]);
    assert_eq!(specs[0].sources[2].reference, "issue:63");
    assert_eq!(specs[0].sources[4].reference, "mission:7");
    assert_eq!(specs[0].sources[7].reference, "deploy:123");
    assert_eq!(specs[1].sources.len(), 1);
    // `mission add` validates before the mission has an id (0): a
    // mapping naming its own mission is accepted then, and still refused
    // for another mission the moment the id is known.
    let own = json!({"features": [{"id": "a", "title": "A", "sources": [
        {"kind": "objective", "mission": 7, "objective": 488}]}]});
    assert!(
        parse_mapping(&own, 0).is_ok(),
        "mission add's unknown mission"
    );
    assert!(parse_mapping(&own, 7).is_ok());
    assert!(parse_mapping(&own, 4).is_err(), "a foreign mission");
    // One source twice is one source, not an error.
    let deduped = json!({"features": [{"id": "a", "title": "A", "sources": [
        {"kind": "issue", "ref": "1", "title": "one"},
        {"kind": "issue", "ref": "1", "url": "https://github.com/o/r/issues/1"}
    ]}]});
    let specs = parse_mapping(&deduped, 4).expect("deduplicated");
    assert_eq!(specs[0].sources.len(), 1);
    assert_eq!(specs[0].sources[0].title.as_deref(), Some("one"));
    assert_eq!(
        specs[0].sources[0].url.as_deref(),
        Some("https://github.com/o/r/issues/1")
    );
    // The same objective named twice in one capability is one source,
    // not two capabilities ("in both `a` and `a`").
    let twice = json!({"features": [{"id": "a", "title": "A", "sources": [
        {"kind": "objective", "objective": 1},
        {"kind": "objective", "mission": 4, "objective": 1}
    ]}]});
    let specs = parse_mapping(&twice, 4).expect("one source, not a conflict");
    assert_eq!(specs[0].objectives, vec![1]);
    assert_eq!(specs[0].sources.len(), 1);
    for bad in [
        json!({"features": [{"id": "a", "title": "A", "status": "live"}]}),
        json!({"features": [{"id": "a", "title": "A", "sources": [
            {"kind": "objective", "objective": 1}]},
                            {"id": "a", "title": "B", "sources": [
            {"kind": "objective", "objective": 2}]}]}),
        json!({"features": [{"id": "a", "title": "A", "sources": [
            {"kind": "objective", "objective": 1}]},
                            {"id": "b", "title": "B", "sources": [
            {"kind": "objective", "objective": 1}]}]}),
        json!({"features": [{"id": "A", "title": "A"}]}),
        json!({"features": [{"id": "a", "title": "A", "sources": [
            {"kind": "issue", "ref": "1", "url": "file:///x"}]}]}),
        json!({"features": [{"id": "a", "title": "A", "sources": [
            {"kind": "objective", "objective": "1"}]}]}),
        json!({"features": [{"id": "a", "title": "A", "sources": [
            {"kind": "objective", "mission": 9, "objective": 1}]}]}),
        json!({"features": [{"id": "a", "title": "A", "sources": [
            {"kind": "deploy", "event": 0}]}]}),
        json!({"features": [{"id": "a", "title": "A", "sources": [
            {"kind": "issue", "ref": "1", "number": 1}]}]}),
        json!({"features": [{"id": "a", "title": ""}]}),
        json!({"features": "none"}),
        json!({"features": [], "extra": true}),
    ] {
        assert!(parse_mapping(&bad, 4).is_err(), "refused: {bad}");
    }
}

/// The fallback is one capability per backlog objective; a relative
/// features path is read beside the backlog.
#[test]
fn the_fallback_and_the_relative_mapping_file() {
    let specs = fallback_specs(&mission());
    assert_eq!(specs.len(), 5);
    assert_eq!(specs[0].id, "objective-001");
    assert_eq!(specs[0].objectives, vec![1]);

    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-map-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(dir.join("backlog")).expect("temp backlog");
    std::fs::write(
        dir.join("backlog/map.json"),
        r#"{"features":[{"id":"x","title":"X","sources":[{"kind":"objective","objective":1}]}]}"#,
    )
    .expect("a mapping");
    let mut row = mission();
    row["backlog"] = json!(dir.join("backlog").display().to_string());
    row["features_file"] = json!("map.json");
    let (specs, _, mapping) = super::specs_for(&row);
    assert_eq!(specs.len(), 1);
    assert_eq!(mapping["kind"], "file");
    assert_eq!(mapping["error"], Value::Null);
    row["features_file"] = json!("missing.json");
    let (specs, _, mapping) = super::specs_for(&row);
    assert_eq!(specs.len(), 5, "the fallback keeps the page useful");
    assert!(mapping["error"].as_str().unwrap().contains("missing.json"));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = read_mapping(Path::new("/definitely/not/here"), 4);
}

/// Minimal legacy mappings without hierarchy/relations/files remain 100%
/// backward-compatible with default values on derived rows and graph summary.
#[test]
fn legacy_mapping_defaults_remain_backward_compatible() {
    let legacy = json!({"features": [
        {"id": "core", "title": "Core", "sources": [{"kind": "objective", "objective": 1}]}
    ]});
    let specs = parse_mapping(&legacy, 4).expect("legacy mapping");
    assert_eq!(specs[0].parent, None);
    assert_eq!(specs[0].kind, "capability");
    assert_eq!(specs[0].tags, Vec::<String>::new());
    assert_eq!(specs[0].files, Vec::<String>::new());
    assert_eq!(specs[0].relations, Vec::new());

    let dir = std::env::temp_dir().join(format!(
        "spawn-legacy-mapping-compat-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let map_path = dir.join("legacy.json");
    std::fs::write(&map_path, legacy.to_string()).expect("write legacy mapping");

    let mut m = mission();
    m["features_file"] = json!(map_path.display().to_string());
    let answer = build(&[m], &json!([]), &Value::Null, &json!([]), 0);
    let _ = std::fs::remove_dir_all(&dir);
    let row = &answer["missions"][0]["features"][0];
    assert_eq!(row["parent"], Value::Null);
    assert_eq!(row["kind"], "capability");
    assert_eq!(row["tags"], json!([]));
    assert_eq!(row["files"], json!([]));
    assert_eq!(row["relations"], json!([]));
}

/// Rule ① reaches the map through the same reads: a registry's root intent
/// clauses and each node's `derives_from` are parsed, and the payload
/// carries them on the mission and on every capability. A plain mapping and
/// the objectives fallback carry none (an empty array for legacy readers).
#[test]
fn registry_intent_and_derives_from_reach_the_payload() {
    let registry = json!({
        "schema_version": 1,
        "boundary": {"project_name": "Acme", "exclusions": []},
        "intent": [{
            "id": "intent-a",
            "statement": "Ship the product.",
            "examples": ["a live proof"],
            "counterexamples": ["an internal shell"]
        }],
        "features": [
            {"id": "domain-a", "title": "Domain", "kind": "domain", "summary": "a domain"},
            {"id": "cap-a", "title": "Cap", "kind": "capability", "parent": "domain-a",
             "summary": "a capability", "derives_from": ["intent-a"]}
        ]
    });
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-map-intent-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("registry.json");
    std::fs::write(&path, registry.to_string()).expect("write registry");

    let mut row = mission();
    row["features_file"] = json!(path.display().to_string());
    let answer = build(&[row], &json!([]), &Value::Null, &json!([]), 0);
    let payload = &answer["missions"][0];
    assert_eq!(payload["intent"][0]["id"], "intent-a");
    assert_eq!(payload["intent"][0]["statement"], "Ship the product.");
    assert_eq!(payload["intent"][0]["examples"], json!(["a live proof"]));
    let features = payload["features"].as_array().expect("features");
    let cap = features
        .iter()
        .find(|feature| feature["id"] == "cap-a")
        .expect("cap-a");
    assert_eq!(cap["derives_from"], json!(["intent-a"]));

    // The objectives fallback (no registry) keeps both fields present but empty.
    let fallback = build(&[mission()], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(fallback["missions"][0]["intent"], json!([]));
    assert_eq!(
        fallback["missions"][0]["features"][0]["derives_from"],
        json!([])
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn registry_verification_spec_validates_closed_adt_and_preserves_omission() {
    use spawn_core::feature_coverage::{FeatureCheck, FeatureVerificationSpec};

    let valid = json!({
        "schema_version": 1,
        "features": [
            {
                "id": "dom-a",
                "title": "Domain A",
                "kind": "domain",
                "relations": [{"kind": "contains", "target": "cap-scen"}],
                "provenance": {}
            },
            {
                "id": "cap-scen",
                "title": "Scenario Cap",
                "kind": "capability",
                "parent": "dom-a",
                "provenance": {},
                "verification": {
                    "check": {"kind": "scenario", "name": "check-features"},
                    "invariants": ["leases_respected"]
                }
            },
            {
                "id": "cap-chk",
                "title": "Check Cap",
                "kind": "slice",
                "parent": "dom-a",
                "provenance": {},
                "verification": {"check": {"kind": "check", "name": "clippy"}}
            },
            {
                "id": "cap-tst",
                "title": "Test Cap",
                "kind": "subsystem",
                "parent": "dom-a",
                "provenance": {},
                "verification": {"check": {"kind": "test", "command": "cargo test -p spawn-core"}}
            },
            {
                "id": "cap-rev",
                "title": "Review Cap",
                "kind": "initiative",
                "provenance": {},
                "verification": {"check": {"kind": "review"}}
            },
            {
                "id": "cap-null",
                "title": "Null Verification",
                "kind": "research-initiative",
                "provenance": {},
                "verification": null
            }
        ]
    });
    let specs = parse_mapping(&valid, 4).expect("valid verification specs");
    assert_eq!(specs[0].verification, None);
    assert_eq!(
        specs[1].verification,
        Some(FeatureVerificationSpec {
            check: FeatureCheck::Scenario {
                name: "check-features".to_string()
            },
            invariants: vec!["leases_respected".to_string()],
        })
    );
    assert_eq!(
        specs[2].verification,
        Some(FeatureVerificationSpec {
            check: FeatureCheck::Check {
                name: "clippy".to_string()
            },
            invariants: Vec::new(),
        })
    );
    assert_eq!(
        specs[3].verification,
        Some(FeatureVerificationSpec {
            check: FeatureCheck::Test {
                command: "cargo test -p spawn-core".to_string()
            },
            invariants: Vec::new(),
        })
    );
    assert_eq!(
        specs[4].verification,
        Some(FeatureVerificationSpec {
            check: FeatureCheck::Review {},
            invariants: Vec::new(),
        })
    );
    assert_eq!(specs[5].verification, None);
}

#[test]
fn registry_verification_spec_rejects_invalid_and_legacy_shapes() {
    for bad in [
        json!({"schema_version": 1, "features": [{
            "id": "a", "title": "A", "provenance": {},
            "verification": {"check": {"kind": "review"}, "extra": 1}
        }]}),
        json!({"schema_version": 1, "features": [{
            "id": "a", "title": "A", "provenance": {},
            "verification": {"check": {"kind": "review", "extra": true}}
        }]}),
        json!({"schema_version": 1, "features": [{
            "id": "a", "title": "A", "provenance": {},
            "verification": {"check": {"kind": "manual"}}
        }]}),
        json!({"schema_version": 1, "features": [{
            "id": "a", "title": "A", "provenance": {},
            "verification": {"check": {"kind": "test", "name": "missing-command"}}
        }]}),
        json!({"schema_version": 1, "features": [{
            "id": "a", "title": "A", "provenance": {},
            "verification": "not-an-object"
        }]}),
        json!({"features": [{
            "id": "a", "title": "A",
            "verification": {"check": {"kind": "review"}}
        }]}),
        json!({"schema_version": 1, "features": [{
            "id": "a", "title": "A", "kind": "epic", "provenance": {}
        }]}),
    ] {
        assert!(parse_mapping(&bad, 4).is_err(), "must reject {bad}");
    }
}
