#![cfg(test)]

use serde_json::{Value, json};

use super::{build, mission, parse_mapping};

/// Extended schema: explicit parent hierarchy, kind, tags, normalized
/// many-to-many files, and typed relations (with deduplication) flow into
/// both per-feature rows and mission-level `graph` summary.
#[test]
#[allow(clippy::too_many_lines)] // full end-to-end schema + graph summary fixture
fn extended_hierarchy_relations_and_shared_files_flow_into_graph_summary() {
    let map_json = json!({
        "features": [
            {
                "id": "ui-domain",
                "title": "Dashboard UI",
                "kind": "domain",
                "tags": ["web", "ui", "web"],
                "files": ["./web/src//shared.ts", "web/src/App.tsx"],
                "relations": [
                    {"kind": "contains", "target": "feature-mindmap"},
                    {"kind": "contains", "target": "feature-mindmap", "label": "owns view"}
                ]
            },
            {
                "id": "feature-mindmap",
                "title": "Feature Mind Map",
                "parent": "ui-domain",
                "kind": "initiative",
                "tags": ["web", "graph"],
                "files": ["web/src/shared.ts", "web/src/featuresGraph.ts"],
                "relations": [
                    {"kind": "depends_on", "target": "feature-api", "label": "reads /api/features"},
                    {"kind": "documented_by", "target": "mindmap-docs"}
                ],
                "sources": [{"kind": "objective", "objective": 2}]
            },
            {
                "id": "feature-api",
                "title": "Feature Map API",
                "kind": "subsystem",
                "files": ["crates/spawn-cli/src/serve/feature_map.rs", "web/src/shared.ts"],
                "relations": [
                    {"kind": "implements", "target": "ui-domain"}
                ],
                "sources": [{"kind": "objective", "objective": 3}]
            },
            {
                "id": "mindmap-docs",
                "title": "Mind Map Docs",
                "parent": "feature-mindmap",
                "kind": "slice",
                "files": ["docs/feature-map-mindmap.md"]
            }
        ]
    });
    let specs = parse_mapping(&map_json, 4).expect("valid hierarchical mapping");
    assert_eq!(specs.len(), 4);
    assert_eq!(specs[0].kind, "domain");
    assert_eq!(specs[0].tags, vec!["web", "ui"]);
    assert_eq!(specs[0].files, vec!["web/src/shared.ts", "web/src/App.tsx"]);
    assert_eq!(
        specs[0].relations.len(),
        1,
        "duplicate (kind, target) merged"
    );
    assert_eq!(specs[0].relations[0].label.as_deref(), Some("owns view"));
    assert_eq!(specs[1].parent.as_deref(), Some("ui-domain"));
    assert_eq!(specs[3].kind, "slice");

    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-graph-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let map_path = dir.join("features.json");
    std::fs::write(&map_path, map_json.to_string()).expect("write map");

    let mut row = mission();
    row["features_file"] = json!(map_path.display().to_string());
    let answer = build(
        &[row],
        &json!({"landings": [], "verifications": []}),
        &json!([]),
        &Value::Null,
        &json!([]),
        42,
    );
    let m = &answer["missions"][0];
    assert_eq!(m["mapping"]["kind"], "file");
    assert_eq!(m["mapping"]["error"], Value::Null);
    assert_eq!(m["graph"]["relations_total"], 4);
    assert_eq!(m["graph"]["files_indexed"], 5);
    assert_eq!(
        m["graph"]["shared_files"],
        json!({"web/src/shared.ts": ["feature-api", "feature-mindmap", "ui-domain"]})
    );
    assert_eq!(
        m["graph"]["hierarchy_roots"],
        json!(["ui-domain", "feature-api"])
    );

    let mindmap_row = m["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "feature-mindmap")
        .expect("feature-mindmap row");
    assert_eq!(mindmap_row["parent"], "ui-domain");
    assert_eq!(mindmap_row["kind"], "initiative");
    assert_eq!(mindmap_row["tags"], json!(["web", "graph"]));
    assert_eq!(
        mindmap_row["files"],
        json!(["web/src/shared.ts", "web/src/featuresGraph.ts"])
    );
    assert_eq!(mindmap_row["relations"].as_array().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Strict graph validation refuses self-links, dangling references,
/// parent cycles, depends_on cycles, contains cycles, bad paths, and
/// unknown fields, while allowing associative `relates_to` pairs.
#[test]
fn graph_validation_rejects_self_links_dangling_targets_cycles_and_bad_paths() {
    // Associative mutual `relates_to` is valid (not a hierarchy/dependency cycle).
    let mutual = json!({"features": [
        {"id": "a", "title": "A", "relations": [{"kind": "relates_to", "target": "b"}]},
        {"id": "b", "title": "B", "relations": [{"kind": "relates_to", "target": "a"}]}
    ]});
    assert!(parse_mapping(&mutual, 4).is_ok());

    for (label, bad) in [
        (
            "parent self-link",
            json!({"features": [{"id": "a", "title": "A", "parent": "a"}]}),
        ),
        (
            "relation self-link",
            json!({"features": [{"id": "a", "title": "A",
                "relations": [{"kind": "depends_on", "target": "a"}]}]}),
        ),
        (
            "dangling parent",
            json!({"features": [{"id": "a", "title": "A", "parent": "ghost"}]}),
        ),
        (
            "dangling relation target",
            json!({"features": [{"id": "a", "title": "A",
                "relations": [{"kind": "blocks", "target": "ghost"}]}]}),
        ),
        (
            "2-node parent cycle",
            json!({"features": [
                {"id": "a", "title": "A", "parent": "b"},
                {"id": "b", "title": "B", "parent": "a"}
            ]}),
        ),
        (
            "3-node parent cycle",
            json!({"features": [
                {"id": "a", "title": "A", "parent": "b"},
                {"id": "b", "title": "B", "parent": "c"},
                {"id": "c", "title": "C", "parent": "a"}
            ]}),
        ),
        (
            "depends_on cycle",
            json!({"features": [
                {"id": "a", "title": "A", "relations": [{"kind": "depends_on", "target": "b"}]},
                {"id": "b", "title": "B", "relations": [{"kind": "depends_on", "target": "c"}]},
                {"id": "c", "title": "C", "relations": [{"kind": "depends_on", "target": "a"}]}
            ]}),
        ),
        (
            "contains cycle",
            json!({"features": [
                {"id": "a", "title": "A", "relations": [{"kind": "contains", "target": "b"}]},
                {"id": "b", "title": "B", "relations": [{"kind": "contains", "target": "a"}]}
            ]}),
        ),
        (
            "unknown feature kind",
            json!({"features": [{"id": "a", "title": "A", "kind": "epic"}]}),
        ),
        (
            "unknown relation kind",
            json!({"features": [
                {"id": "a", "title": "A", "relations": [{"kind": "owns", "target": "b"}]},
                {"id": "b", "title": "B"}
            ]}),
        ),
        (
            "unknown relation field",
            json!({"features": [
                {"id": "a", "title": "A", "relations": [{"kind": "blocks", "target": "b", "weight": 2}]},
                {"id": "b", "title": "B"}
            ]}),
        ),
        (
            "file path traversal",
            json!({"features": [{"id": "a", "title": "A", "files": ["src/../secret.rs"]}]}),
        ),
        (
            "absolute file path",
            json!({"features": [{"id": "a", "title": "A", "files": ["/etc/passwd"]}]}),
        ),
        (
            "file path with NUL",
            json!({"features": [{"id": "a", "title": "A", "files": ["src/a\0b.rs"]}]}),
        ),
        (
            "file path with backslash",
            json!({"features": [{"id": "a", "title": "A", "files": ["src\\lib.rs"]}]}),
        ),
        (
            "uppercase tag",
            json!({"features": [{"id": "a", "title": "A", "tags": ["Web"]}]}),
        ),
    ] {
        assert!(
            parse_mapping(&bad, 4).is_err(),
            "{label} should be rejected: {bad}"
        );
    }
}
