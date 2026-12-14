#![cfg(test)]

use serde_json::{Value, json};

use super::{build, graph_summary, mission, parse_mapping};

#[test]
fn feature_graph_hierarchy_relations_and_shared_files_summary() {
    let map_json = json!({
        "features": [
            {
                "id": "ui-domain", "title": "UI", "kind": "domain",
                "tags": ["web", "ui", "web"],
                "files": ["./web/src//shared.ts", "web/src/App.tsx"],
                "relations": [{"kind": "contains", "target": "mindmap"}]
            },
            {
                "id": "mindmap", "title": "Mind Map", "parent": "ui-domain",
                "kind": "initiative", "tags": ["web"],
                "files": ["web/src/shared.ts"],
                "relations": [{"kind": "depends_on", "target": "ui-domain"}]
            }
        ]
    });
    let specs = parse_mapping(&map_json, 4).unwrap();
    let summary = graph_summary(&specs);
    assert_eq!(summary["shared_files"].as_object().unwrap().len(), 1);
    assert!(summary["relations_total"].as_u64().unwrap() >= 2);

    let built = build(&[mission()], &json!([]), &Value::Null, &json!([]), 0);
    assert!(built["missions"][0]["graph"].is_object());
}
