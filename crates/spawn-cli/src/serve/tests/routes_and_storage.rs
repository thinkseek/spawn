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
        line.split('`').skip(1).step_by(2).map(str::to_string).collect()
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
    let table: Vec<_> = super::ROUTES.iter().map(|(m, p)| (m.to_string(), p.to_string())).collect();
    assert_eq!(doc_routes, table);
    let gets = super::ROUTES.iter().filter(|(m, _)| *m == "GET").count();
    let posts = super::ROUTES.iter().filter(|(m, _)| *m == "POST").count();
    assert_eq!((gets, posts), (41, 20));
    assert!(api_doc.contains(&format!("serves {gets} GET route patterns and {posts} POST routes")));
    let legacy: Vec<_> = super::ALIASES.iter().map(|(o, n)| (o.to_string(), n.to_string())).collect();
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
        assert!(manual_doc.contains(&format!("| `{m}` |")), "missing crate {m}");
    }
    assert!(manual_doc.contains(&format!("用 {} 个 Rust crate", members.len())));
    assert_eq!(
        manual_doc.matches(&format!("{gets} 个 GET 路由模式和 {posts} 个 POST 路由")).count(),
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
        assert_eq!(super::canonical(&filled(old, "7")), Some((filled(new, "7"), *old)));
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
            ipc_routes.iter().any(|e| e["method"] == method && e["pattern"] == pattern),
            "missing IPC route {method} {pattern}"
        );
    }
}

#[test]
fn episodes_storage_classification_shell_escape_and_unconfigured_db() {
    assert_eq!(super::parse_episodes_limit_query("").unwrap(), super::EPISODES_DEFAULT_LIMIT);
    assert_eq!(super::parse_episodes_limit_query("limit=999999").unwrap(), super::EPISODES_MAX_LIMIT);
    assert!(super::parse_episodes_limit_query("limit=abc").is_err());

    assert_eq!(super::classify_ref_kind("main", spawn_postgres::RefKind::Branch), super::StorageRefKind::Main);
    assert_eq!(super::classify_ref_kind("wip/w1", spawn_postgres::RefKind::Wip), super::StorageRefKind::Wip);
    assert_eq!(super::classify_ref_kind("v1", spawn_postgres::RefKind::Tag), super::StorageRefKind::Tag);
    assert_eq!(super::classify_ref_log_action(None, "bootstrap"), super::RefLogAction::Created);
    assert_eq!(super::classify_ref_log_action(Some("a"), "land task merge"), super::RefLogAction::Merged);
    assert_eq!(super::classify_ref_log_action(Some("a"), "rollback"), super::RefLogAction::RolledBack);

    assert_eq!(super::short_snapshot_id("sha256:αβγδ1234567890"), "αβγδ12345678");
    let snap = spawn_postgres::SnapshotRow {
        id: "sha256:αβ'$(id);abcd".into(),
        git_oid: "abc';$(id)".into(),
        tree: "sha256:00".into(),
        parents: vec![],
        project: "proj'; rm -rf / #".into(),
        state: spawn_postgres::SnapshotState::Live,
        created_at_ms: 1000,
    };
    let cmds = super::recovery_commands_for_snapshot(&snap);
    assert_eq!(cmds.len(), 4);
    assert!(cmds[0]["command"].as_str().unwrap().contains("'proj'\"'\"'; rm -rf / #'"));

    super::with_reader_url("", || {
        let tree = super::storage_tree_answer("");
        assert_eq!(tree.status, 200);
        assert!(tree.body.contains("SPAWN_DATABASE_URL is not configured"));
        let digest = format!("sha256:{}", "aa".repeat(32));
        assert_eq!(super::storage_snapshot_answer(&digest).status, 404);
    });
    super::with_reader_url("postgres://invalid:invalid@127.0.0.1:1/nonexistent", || {
        assert_eq!(super::storage_tree_answer("").status, 500);
    });
}
