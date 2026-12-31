fn filled(pattern: &str, value: &str) -> String {
    pattern
        .split('/')
        .map(|s| if s.starts_with('<') { value } else { s })
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn routes_match_docs_api_and_architecture_and_ipc_table() {
    let api_doc = include_str!("../../../../../docs/api.md");
    let quoted = |line: &str| -> Vec<String> {
        line.split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    };
    let (mut doc_routes, mut doc_aliases) = (Vec::new(), Vec::new());
    for line in api_doc.lines() {
        for m in ["GET", "POST"] {
            if line.starts_with(&format!("| {m} | `")) {
                doc_routes.push((m.to_string(), quoted(line)[0].clone()));
            }
        }
        if line.starts_with("| `/api/") {
            let p = quoted(line);
            doc_aliases.push((p[0].clone(), p[1].clone()));
        }
    }
    let table: Vec<_> = super::ROUTES
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(doc_routes, table);
    let gets = super::ROUTES.iter().filter(|(m, _)| *m == "GET").count();
    let posts = super::ROUTES.iter().filter(|(m, _)| *m == "POST").count();
    assert_eq!((gets, posts), (39, 20));
    assert!(api_doc.contains(&format!(
        "serves {gets} GET route patterns and {posts} POST routes"
    )));
    let legacy: Vec<_> = super::ALIASES
        .iter()
        .map(|(o, n)| (o.to_string(), n.to_string()))
        .collect();
    assert_eq!(doc_aliases, legacy);

    let manual_doc = include_str!("../../../../../docs/SPAWN-MANUAL.tree.md");
    let manifest = include_str!("../../../../../Cargo.toml");
    let members: Vec<&str> = manifest
        .split_once("members = [")
        .and_then(|(_, r)| r.split_once(']'))
        .map(|(l, _)| l)
        .unwrap()
        .split(',')
        .filter_map(|e| e.trim().strip_prefix("\"crates/")?.strip_suffix('"'))
        .collect();
    for m in &members {
        assert!(
            manual_doc.contains(&format!("| `{m}` |")),
            "missing crate {m}"
        );
    }
    assert!(manual_doc.contains(&format!("用 {} 个 Rust crate", members.len())));
    assert_eq!(
        manual_doc
            .matches(&format!("{gets} 个 GET 路由模式和 {posts} 个 POST 路由"))
            .count(),
        1
    );

    for (method, pattern) in super::ROUTES {
        assert!(["GET", "POST"].contains(method) && pattern.starts_with("/api/"));
        let path = filled(pattern, "7");
        let hits: Vec<&str> = super::ROUTES
            .iter()
            .filter(|(_, o)| super::fit(o, &path).is_some())
            .map(|(_, o)| *o)
            .collect();
        assert_eq!(hits, vec![*pattern], "{path}");
    }
    for (old, new) in super::ALIASES {
        assert!(super::ROUTES.iter().any(|(_, r)| r == new));
        assert!(super::route(old).is_none());
        assert_eq!(
            super::canonical(&filled(old, "7")),
            Some((filled(new, "7"), *old))
        );
    }
    assert!(!super::linkable("/api/sessions/a\r\nX:1"));
    assert!(super::alias_log_line("/api/rsi").contains("/api/objectives"));

    let ipc: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../spawn-core/testdata/spawn-ipc-v1/routes.json"
    ))
    .unwrap();
    let ipc_routes = ipc["routes"].as_array().unwrap();
    for &(method, pattern) in super::ROUTES {
        assert!(
            ipc_routes
                .iter()
                .any(|e| e["method"] == method && e["pattern"] == pattern),
            "missing IPC route {method} {pattern}"
        );
    }
}

#[test]
fn episodes_limit_query_parsing() {
    assert_eq!(
        super::parse_episodes_limit_query("").unwrap(),
        super::EPISODES_DEFAULT_LIMIT
    );
    assert_eq!(
        super::parse_episodes_limit_query("limit=999999").unwrap(),
        super::EPISODES_MAX_LIMIT
    );
    assert!(super::parse_episodes_limit_query("limit=abc").is_err());
}

#[test]
fn mission_by_id_route_and_validation() {
    let (method, pattern, values) = super::route("/api/missions/42").expect("mission route");
    assert_eq!((method, pattern), ("GET", "/api/missions/<id>"));
    assert_eq!(values, vec!["42"]);
    let err = super::mission_by_id("not-a-number").unwrap_err();
    assert!(err.starts_with(super::BAD_REQUEST), "{err}");
}

#[test]
fn storage_tree_endpoint_route_and_tree_payload() {
    let (method, pattern, values) = super::route("/api/storage/tree").expect("storage tree route");
    assert_eq!((method, pattern), ("GET", "/api/storage/tree"));
    assert!(values.is_empty());
    assert!(super::route("/api/storage/tree/extra").is_none());

    let read = super::reader("/api/storage/tree", "", super::Freshness::Shared)
        .expect("storage tree reader must be registered, not 404");
    let val = read().expect("storage tree read succeeds without database");
    assert_eq!(val["canonical"], "/api/storage/tree");
    assert_eq!(val["summary_endpoint"], "/api/fleet");
    assert!(val["roots"].is_array());

    let sc = crate::test_scratch::TestScratch::new("serve", "storage-tree");
    let art = sc.path().join("node-artifacts");
    std::fs::create_dir_all(art.join("sha256/ab")).unwrap();
    std::fs::write(art.join("sha256/ab/aa"), vec![1_u8; 4096]).unwrap();
    std::fs::write(art.join("sha256/bb"), vec![1_u8; 100]).unwrap();
    std::fs::create_dir_all(art.join("raw-sessions/v1")).unwrap();
    std::fs::write(art.join("raw-sessions/v1/seg"), vec![1_u8; 200]).unwrap();
    let tree = super::storage::storage_tree_for_roots(&art, sc.path(), None, 10, 123_456);
    let roots = tree["roots"].as_array().unwrap();
    let art_node = roots
        .iter()
        .find(|r| r["name"] == "node-artifacts")
        .unwrap();
    assert_eq!(art_node["exists"], true);
    assert_eq!(art_node["bytes"].as_u64().unwrap(), 4396);
    let kids = art_node["children"].as_array().unwrap();
    assert_eq!(kids[0]["name"], "sha256");
    assert_eq!(kids[0]["bytes"].as_u64().unwrap(), 4196);

    assert_eq!(super::storage::storage_tree_children_limit(""), 32);
    assert_eq!(
        super::storage::storage_tree_children_limit("limit=999"),
        128
    );
    assert_eq!(super::storage::storage_tree_children_limit("limit=abc"), 32);
}
