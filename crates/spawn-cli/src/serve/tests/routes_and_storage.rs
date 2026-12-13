/// Pairs of strings: (method, path) or (legacy, canonical).
type Pairs = Vec<(String, String)>;

/// The canonical routes and legacy aliases of docs/api.md: each table
/// row `| GET | `<path>` |` or `| POST | `<path>` |`, and each alias row
/// `| `<legacy>` | `<canonical>` |`.
fn documented_routes(doc: &str) -> (Pairs, Pairs) {
    let quoted = |line: &str| -> Vec<String> {
        line.split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    };
    let mut routes = Vec::new();
    let mut aliases = Vec::new();
    for line in doc.lines() {
        for method in ["GET", "POST"] {
            if line.starts_with(&format!("| {method} | `")) {
                routes.push((method.to_string(), quoted(line)[0].clone()));
            }
        }
        if line.starts_with("| `/api/") {
            let paths = quoted(line);
            aliases.push((paths[0].clone(), paths[1].clone()));
        }
    }
    (routes, aliases)
}

#[test]
fn routes_match_docs_api_md() {
    let doc = include_str!("../../../../../docs/api.md");
    let (routes, aliases) = documented_routes(doc);
    let table: Vec<(String, String)> = super::ROUTES
        .iter()
        .map(|(method, path)| (method.to_string(), path.to_string()))
        .collect();
    assert_eq!(
        routes, table,
        "docs/api.md's route tables and serve.rs's ROUTES, in the same order"
    );
    let gets = super::ROUTES.iter().filter(|(m, _)| *m == "GET").count();
    let posts = super::ROUTES.iter().filter(|(m, _)| *m == "POST").count();
    assert_eq!((gets, posts), (37, 14));
    assert!(
        doc.contains(&format!(
            "serves {gets} GET route patterns and {posts} POST routes"
        )),
        "docs/api.md states the counts"
    );
    let legacy: Vec<(String, String)> = super::ALIASES
        .iter()
        .map(|(old, new)| (old.to_string(), new.to_string()))
        .collect();
    assert_eq!(
        aliases, legacy,
        "docs/api.md's alias table and serve.rs's ALIASES, in the same order"
    );
}

/// Task #574: docs/architecture.md tells the workspace as it is. Every
/// member of the workspace's Cargo.toml is named there (as `` `name` ``),
/// the crate count it states is the members' count, `spawn serve` is
/// said to be a control plane with `docs/api.md`'s POST count, and the
/// stale claims (five crates, no `LISTEN/NOTIFY`, a read-only serve with
/// one write, blake3/zstd) never come back.
#[test]
fn docs_architecture_md_names_every_workspace_crate_and_no_stale_claim() {
    let doc = include_str!("../../../../../docs/architecture.md");
    let manifest = include_str!("../../../../../Cargo.toml");
    let members: Vec<&str> = manifest
        .split_once("members = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(list, _)| list)
        .expect("the workspace's members list")
        .split(',')
        .filter_map(|entry| entry.trim().strip_prefix("\"crates/"))
        .filter_map(|entry| entry.strip_suffix('"'))
        .collect();
    assert!(!members.is_empty(), "the workspace's members");
    for member in &members {
        assert!(
            doc.contains(&format!("| `{member}` |")),
            "docs/architecture.md's crate table has no row for {member}"
        );
    }
    assert!(
        doc.contains(&format!("用 {} 个 Rust crate", members.len())),
        "docs/architecture.md states the crate count"
    );
    let posts = super::ROUTES.iter().filter(|(m, _)| *m == "POST").count();
    let gets = super::ROUTES.iter().filter(|(m, _)| *m == "GET").count();
    assert!(
        doc.contains("Thin Web + PWA 控制面"),
        "serve is a control plane"
    );
    // Both places that give serve's route counts (§1 and §7's `serve`
    // row) give ROUTES' counts, and no other count is given.
    let counts = format!("{gets} 个 GET 路由模式和 {posts} 个 POST 路由");
    assert_eq!(
        doc.matches(&counts).count(),
        2,
        "docs/architecture.md states serve's route counts twice as {counts:?}"
    );
    assert_eq!(doc.matches("个 GET 路由模式").count(), 2);
    assert_eq!(doc.matches("个 POST 路由").count(), 2);
    // spawn-host stores no blocks with blake3 or zstd (the backups'
    // zstd is spawn-cli's, and may be said elsewhere).
    let host_row = doc
        .lines()
        .find(|line| line.starts_with("| `spawn-host` |"))
        .expect("spawn-host's row");
    for stale in ["blake3", "zstd"] {
        assert!(!host_row.contains(stale), "spawn-host's row says {stale}");
    }
    assert!(doc.contains("pg_notify('spawn_events'"));
    assert!(doc.contains("deploy/gate-runner.sh"));
    assert!(doc.contains("轻通信多保活 · 事件同步 · 数据库隔离"));
    for stale in [
        "5 个 Rust crate",
        "没有 `LISTEN/NOTIFY`",
        "不是控制面",
        "唯一的写入",
        "只读看板",
        "blake3",
        "全部代码同步阻塞",
    ] {
        // The bare crate-count needle is a digit run: the current count
        // `用 15 个 Rust crate` contains `5 个 Rust crate` as a suffix.
        // Flag it only when the matched digit is not the tail of a larger
        // count, so a real regression to five crates still fails.
        let stale_present = if stale.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            doc.match_indices(stale).any(|(idx, _)| {
                doc[..idx]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_ascii_digit())
            })
        } else {
            doc.contains(stale)
        };
        assert!(!stale_present, "docs/architecture.md says {stale:?} again");
    }
}

/// A path that fits `pattern`, each `<name>` filled with `value`.
fn filled(pattern: &str, value: &str) -> String {
    pattern
        .split('/')
        .map(|segment| {
            if segment.starts_with('<') {
                value
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn every_route_and_alias_names_one_route_only() {
    for (method, pattern) in super::ROUTES {
        assert!(["GET", "POST"].contains(method), "{pattern}");
        assert!(pattern.starts_with("/api/"), "{pattern}");
        for value in ["7", "session_a", "pane", "task"] {
            let path = filled(pattern, value);
            let matching: Vec<&str> = super::ROUTES
                .iter()
                .filter(|(_, other)| super::fit(other, &path).is_some())
                .map(|(_, other)| *other)
                .collect();
            assert_eq!(matching, vec![*pattern], "{path}");
            // The one overlap: `/api/missions/task/{resume,pause}` is the
            // legacy `/api/missions/task/<n>` (as it always was), never
            // mission "task" (a mission id is a number).
            let shadowed = matches!(
                *pattern,
                "/api/missions/<id>/resume" | "/api/missions/<id>/pause"
            ) && value == "task";
            assert_eq!(
                super::canonical(&path).is_some(),
                shadowed,
                "a canonical path is no alias: {path}"
            );
        }
    }
    for (legacy, successor) in super::ALIASES {
        assert!(
            super::ROUTES.iter().any(|(_, route)| route == successor),
            "{legacy} answers as a route: {successor}"
        );
        assert!(
            super::route(legacy).is_none(),
            "a legacy pattern is no canonical route: {legacy}"
        );
        let path = filled(legacy, "7");
        assert_eq!(
            super::canonical(&path),
            Some((filled(successor, "7"), *legacy)),
            "{path}"
        );
    }
}

#[test]
fn a_legacy_path_is_rewritten_to_its_canonical_path() {
    let rewritten = |path: &str| super::canonical(path).map(|(path, _)| path);
    for (legacy, successor) in [
        ("/api/session/session_a", "/api/sessions/session_a"),
        (
            "/api/session/not%20a%20session",
            "/api/sessions/not%20a%20session",
        ),
        (
            "/api/fleet/session_a/commands",
            "/api/sessions/session_a/commands",
        ),
        (
            "/api/fleet/session_a/judgements",
            "/api/sessions/session_a/judgements",
        ),
        ("/api/pane/session_a", "/api/sessions/session_a/pane"),
        (
            "/api/session/session_a/input",
            "/api/sessions/session_a/input",
        ),
        ("/api/session/session_a/key", "/api/sessions/session_a/key"),
        (
            "/api/session/session_a/restart",
            "/api/sessions/session_a/restart",
        ),
        (
            "/api/session/session_a/reassign",
            "/api/sessions/session_a/reassign",
        ),
        ("/api/mission/6/resume", "/api/missions/6/resume"),
        ("/api/missions/task/12", "/api/tasks/12"),
        ("/api/rsi/task/12", "/api/tasks/12/gate"),
        ("/api/rsi", "/api/objectives"),
        ("/api/rsi/objective/3/41", "/api/objectives/3/41"),
        ("/api/rsi/pane", "/api/objectives/pane"),
    ] {
        assert_eq!(rewritten(legacy).as_deref(), Some(successor), "{legacy}");
    }
    for path in [
        "/api/overview",
        "/api/sessions/session_a",
        "/api/session/",
        "/api/fleet/session_a",
        "/api/fleet/session_a/pane",
        "/api/rsi/objective/pane",
        "/api/rsi/",
        "/api/missions",
        "/index.html",
    ] {
        assert_eq!(rewritten(path), None, "{path}");
    }
}

/// The successor `Link` header in a response head, if any.
fn link_of(head: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("link")
            .then(|| value.trim().to_string())
    })
}

#[test]
fn a_legacy_path_answers_as_its_canonical_path_and_links_to_it() {
    let send = |token: Option<&'static str>, method: &str, path: &str| {
        exchange(
            token,
            "",
            None,
            &format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
    };
    let reads = [
        (
            "/api/session/not%20a%20session",
            "/api/sessions/not%20a%20session",
        ),
        (
            "/api/fleet/bad%20id/commands",
            "/api/sessions/bad%20id/commands",
        ),
        (
            "/api/fleet/bad%20id/judgements",
            "/api/sessions/bad%20id/judgements",
        ),
        ("/api/pane/bad%20id", "/api/sessions/bad%20id/pane"),
        ("/api/missions/task/x", "/api/tasks/x"),
        ("/api/rsi/task/x", "/api/tasks/x/gate"),
        ("/api/rsi", "/api/objectives"),
        ("/api/rsi/objective/x/4", "/api/objectives/x/4"),
        ("/api/rsi/pane?mission=x", "/api/objectives/pane?mission=x"),
    ];
    let writes = [
        (
            "/api/session/session_a/input",
            "/api/sessions/session_a/input",
        ),
        ("/api/session/session_a/key", "/api/sessions/session_a/key"),
        (
            "/api/session/session_a/restart",
            "/api/sessions/session_a/restart",
        ),
        (
            "/api/session/session_a/reassign",
            "/api/sessions/session_a/reassign",
        ),
        ("/api/mission/6/resume", "/api/missions/6/resume"),
    ];
    let mut cases = Vec::new();
    for (legacy, successor) in reads {
        // The read itself, a write method (405 GET) and a refusal (401).
        cases.push((None, "GET", legacy, successor));
        cases.push((None, "PUT", legacy, successor));
        cases.push((Some("secret"), "GET", legacy, successor));
    }
    for (legacy, successor) in writes {
        // A write without JSON or Origin, a read method (405 POST) and a
        // refusal (401).
        cases.push((None, "POST", legacy, successor));
        cases.push((None, "GET", legacy, successor));
        cases.push((Some("secret"), "POST", legacy, successor));
    }
    for (token, method, legacy, successor) in cases {
        let old = send(token, method, legacy);
        let new = send(token, method, successor);
        assert_eq!(old.status, new.status, "{method} {legacy}");
        assert_ne!(old.status, 404, "{method} {legacy} is routed");
        if old.status != 200 {
            assert_eq!(old.body, new.body, "{method} {legacy}");
        }
        let path = successor.split('?').next().unwrap_or(successor);
        assert_eq!(
            link_of(&old.head),
            Some(format!("<{path}>; rel=\"successor-version\"")),
            "{method} {legacy}: {}",
            old.head
        );
        assert_eq!(link_of(&new.head), None, "{method} {successor}");
    }
    // The read reached its own handler, not another's.
    let read = |path: &str| send(None, "GET", path);
    let task = read("/api/missions/task/x");
    assert_eq!(task.status, 400);
    assert_eq!(task.body["error"], format!("{BAD_REQUEST}bad task x"));
    let objective = read("/api/rsi/objective/x/4");
    assert_eq!(
        objective.body["error"],
        format!("{BAD_REQUEST}bad objective x/4")
    );
    let pane = read("/api/rsi/pane?mission=x");
    assert_eq!(pane.body["error"], format!("{BAD_REQUEST}bad mission x"));
    // A canonical path under no route is a 404, as before.
    assert_eq!(read("/api/sessions/a/b/c").status, 404);
    assert_eq!(read("/api/session/").status, 404);
}

#[test]
fn the_time_parameters_take_their_aliases() {
    assert_eq!(
        log_window("since=1700000000000"),
        Ok((LogStart::Since(1_700_000_000_000), DEFAULT_LIMIT)),
        "since= is since_ms="
    );
    for bad in ["since=1&since_ms=1", "since=x", "since=1&after=2"] {
        let error = log_window(bad).expect_err(bad);
        assert!(error.starts_with(BAD_REQUEST), "{bad}: {error}");
    }
    // `/api/alerts`: window= is since=; both at once is a 400.
    let since = super::alerts_since;
    assert_eq!(since(""), Ok(None));
    assert_eq!(since("since=1h"), Ok(Some("1h".to_string())));
    assert_eq!(since("window=7d"), Ok(Some("7d".to_string())));
    for bad in ["since=1h&window=1h", "window=7d&since="] {
        let error = since(bad).expect_err(bad);
        assert!(error.starts_with(BAD_REQUEST), "{bad}: {error}");
    }
}

#[test]
fn a_path_unsafe_in_a_header_gets_no_link_and_is_never_logged() {
    for path in [
        "/api/sessions/session_a",
        "/api/objectives/3/41",
        "/api/sessions/a%0Ab",
    ] {
        assert!(super::linkable(path), "{path}");
    }
    for path in [
        "",
        "/api/sessions/x\nX-Injected:1",
        "/api/sessions/x\rX-Injected:1",
        "/api/sessions/x\r\nX-Injected:1",
        "/api/sessions/a\u{1}b",
        "/api/sessions/a\u{7f}b",
        "/api/sessions/a\tb",
        "/api/sessions/a b",
        "/api/sessions/a>;rel=x",
        "/api/sessions/<a",
        "/api/sessions/a\"b",
        "/api/sessions/é",
    ] {
        assert!(!super::linkable(path), "{path:?}");
        let _successor = super::Successor::new(path.to_string());
        assert!(super::successor_link().is_none(), "{path:?}");
    }
    {
        let _successor = super::Successor::new("/api/sessions/session_a".to_string());
        let link = super::successor_link().expect("a safe path links");
        assert_eq!(
            link.value.as_str(),
            "</api/sessions/session_a>; rel=\"successor-version\""
        );
    }
    assert!(super::successor_link().is_none(), "the guard clears it");
    // The log line holds the two patterns and nothing of a request.
    for (legacy, successor) in super::ALIASES {
        assert_eq!(
            super::alias_log_line(legacy),
            format!(
                "serve: legacy path {legacy} answered as {successor} (logged once; \
                 docs/api.md lists the canonical routes)"
            )
        );
    }
}

#[test]
fn a_hostile_legacy_path_cannot_write_a_header_or_a_log_line() {
    let raw = |token: Option<&'static str>, path: &str| {
        exchange(
            token,
            "",
            None,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
    };
    for (legacy, successor) in [
        (
            "/api/session/x\nX-Injected:1",
            "/api/sessions/x\nX-Injected:1",
        ),
        (
            "/api/session/x\rX-Injected:1",
            "/api/sessions/x\rX-Injected:1",
        ),
        ("/api/session/a\u{1}b", "/api/sessions/a\u{1}b"),
        ("/api/session/a>;rel=x", "/api/sessions/a>;rel=x"),
        ("/api/session/<a", "/api/sessions/<a"),
        ("/api/session/a\"b", "/api/sessions/a\"b"),
        (
            "/api/pane/x\nX-Injected:1",
            "/api/sessions/x\nX-Injected:1/pane",
        ),
    ] {
        assert!(super::canonical(legacy).is_some(), "{legacy:?} is an alias");
        // Unauthenticated to a token-guarded server, and token-less.
        for token in [Some("secret"), None] {
            let old = raw(token, legacy);
            let new = raw(token, successor);
            assert_eq!(old.status, new.status, "{legacy:?} answers as canonical");
            assert_eq!(old.body, new.body, "{legacy:?}");
            if token.is_some() {
                assert_eq!(old.status, 401, "{legacy:?}");
            }
            assert_eq!(link_of(&old.head), None, "{legacy:?}: {}", old.head);
            assert!(
                !old.head.to_ascii_lowercase().contains("x-injected")
                    && !old.head.contains("rel=x"),
                "{legacy:?}: {}",
                old.head
            );
            let lines: Vec<&str> = old.head.split("\r\n").collect();
            assert!(
                lines
                    .iter()
                    .all(|line| !line.contains(['\n', '\r', '\u{1}'])),
                "{legacy:?}: every header line is whole: {lines:?}"
            );
        }
    }
    // A safe legacy path still links.
    let fine = raw(Some("secret"), "/api/session/session_a");
    assert_eq!(fine.status, 401);
    assert_eq!(
        link_of(&fine.head),
        Some("</api/sessions/session_a>; rel=\"successor-version\"".to_string())
    );
}

#[test]
fn every_post_route_reaches_its_own_handler() {
    let posts: Vec<&str> = super::ROUTES
        .iter()
        .filter(|(method, _)| *method == "POST")
        .map(|(_, pattern)| *pattern)
        .collect();
    assert_eq!(posts.len(), 14);
    for pattern in posts {
        let path = filled(pattern, "7");
        // A read method: the write's own 405, naming POST (a route
        // left to the reads would answer 405 naming GET, or 404).
        let read = exchange(
            None,
            "",
            None,
            &format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(read.status, 405, "{path}");
        assert!(
            read.head
                .lines()
                .any(|line| line.eq_ignore_ascii_case("allow: post")),
            "{path}: {}",
            read.head
        );
        // A POST is taken by it: refused by a write guard, never 404 or
        // the reads' 405.
        let write = post(None, "", None, &path, "Host: 127.0.0.1:PORT\r\n", "{}");
        assert!(
            ![404, 405].contains(&write.status),
            "{path}: {}",
            write.status
        );
    }
}

#[test]
fn ipc_route_table_covers_every_canonical_route() {
    let table: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../spawn-core/testdata/spawn-ipc-v1/routes.json"
    ))
    .expect("valid spawn-ipc-v1 routes.json");
    let routes = table["routes"].as_array().expect("routes array");
    let mut by_key = std::collections::BTreeMap::new();
    for entry in routes {
        let method = entry["method"].as_str().expect("method");
        let pattern = entry["pattern"].as_str().expect("pattern");
        assert!(
            by_key.insert((method, pattern), entry).is_none(),
            "duplicate route in routes.json: {method} {pattern}"
        );
    }
    assert_eq!(super::ROUTES.len(), 51);
    for &(method, pattern) in super::ROUTES {
        let entry = by_key.get(&(method, pattern)).unwrap_or_else(|| {
            panic!("missing canonical route in routes.json: {method} {pattern}")
        });
        if method == "GET" {
            assert_eq!(entry["pool"], "reads", "{pattern}");
            assert_eq!(entry["pg_role"], "spawn_reader", "{pattern}");
            assert_eq!(entry["idempotency_key"], false, "{pattern}");
        } else {
            assert_eq!(method, "POST", "{pattern}");
            assert_eq!(entry["pool"], "writes", "{pattern}");
            assert_eq!(entry["idempotency_key"], true, "{pattern}");
            let expected_role = if matches!(
                pattern,
                "/api/features/scan"
                    | "/api/features/associate"
                    | "/api/sessions/<id>/side-chat"
            ) {
                "none"
            } else {
                "spawn_human"
            };
            assert_eq!(entry["pg_role"], expected_role, "{pattern}");
        }
    }
    let api_count = routes
        .iter()
        .filter(|entry| {
            entry["pattern"]
                .as_str()
                .is_some_and(|p| p.starts_with("/api/"))
        })
        .count();
    assert_eq!(
        api_count,
        super::ROUTES.len(),
        "routes.json /api/* count must match serve::ROUTES exactly"
    );
}

fn sample_episode(
    task_id: i64,
    mission_id: i64,
    updated_at_ms: i64,
    assigned_seq: i64,
    brief: &str,
) -> spawn_core::control::TaskEpisode {
    use spawn_core::control::{EpisodeOutcome, GradeWire, TaskEpisode, TaskKind};
    use spawn_core::mission::TaskState;
    TaskEpisode {
        task_id,
        mission_id,
        kind: TaskKind::Ephemeral,
        agent_id: format!("agent_worker_{task_id}"),
        session_id: format!("session_{task_id}"),
        brief: brief.to_string(),
        created_by: Some("supervisor".to_string()),
        objective: None,
        scenario: None,
        model: "default".to_string(),
        difficulty: GradeWire::L2,
        preset_id: None,
        first_preset_id: None,
        engine: None,
        model_label: None,
        pinned: false,
        reissue_of: None,
        continues: None,
        reassign_of: None,
        state: TaskState::Landed,
        outcome: EpisodeOutcome::Landed,
        rework: 0,
        quality_rejections: 0,
        reroutes: 0,
        restarts: 0,
        steals: 0,
        deliveries: 1,
        reports: 1,
        last_command_id: Some(task_id),
        last_remote_job: None,
        last_report: Some("done".to_string()),
        last_report_commit: None,
        review_note: None,
        base: None,
        candidate: None,
        metric: None,
        last_gate_verdict: None,
        review_sync_points: Vec::new(),
        gate_verdicts: Vec::new(),
        terminal_by: None,
        terminal_reason: None,
        assigned_seq,
        assigned_at_ms: updated_at_ms - 10,
        delivered_at_ms: Some(updated_at_ms - 5),
        closed_seq: Some(assigned_seq + 1),
        closed_at_ms: Some(updated_at_ms),
        updated_at_ms,
        stages: Vec::new(),
    }
}

fn sample_episodes_summary(total: usize) -> serde_json::Value {
    json!({
        "total": total,
        "landed": total,
        "accepted": 0,
        "rejected": 0,
        "cancelled": 0,
        "aborted": 0,
        "over_budget": 0,
        "in_flight": 0,
        "total_rework": 0,
        "total_reroutes": 0,
        "review_sync_points": 0,
        "gate_verdicts": 0,
        "warnings": 0,
    })
}

#[test]
fn episodes_limit_query_parses_defaults_caps_and_rejects_bad_values() {
    assert_eq!(
        super::parse_episodes_limit_query(""),
        Ok(super::EPISODES_DEFAULT_LIMIT)
    );
    assert_eq!(
        super::parse_episodes_limit_query("mission=7"),
        Ok(super::EPISODES_DEFAULT_LIMIT)
    );
    assert_eq!(super::parse_episodes_limit_query("limit=5"), Ok(5));
    assert_eq!(
        super::parse_episodes_limit_query("mission=4&limit=5"),
        Ok(5)
    );
    assert_eq!(super::parse_episodes_limit_query("limit=0"), Ok(0));
    assert_eq!(super::parse_episodes_limit_query("limit=200"), Ok(200));
    assert_eq!(
        super::parse_episodes_limit_query("limit=500"),
        Ok(super::EPISODES_MAX_LIMIT)
    );
    assert_eq!(
        super::parse_episodes_limit_query("limit=99999999999999999999999"),
        Ok(super::EPISODES_MAX_LIMIT)
    );
    for bad in [
        "limit=",
        "limit",
        "limit=-1",
        "limit=abc",
        "limit=+5",
        "mission=4&limit=ten",
    ] {
        let err = super::parse_episodes_limit_query(bad).expect_err(bad);
        assert!(err.starts_with(BAD_REQUEST), "{bad}: {err}");
    }
}

#[test]
fn bounded_episodes_payload_limits_sorts_newest_first_and_preserves_keys() {
    let episodes = vec![
        sample_episode(1, 4, 100, 10, "t1"),
        sample_episode(5, 4, 300, 11, "t5"),
        sample_episode(2, 4, 200, 15, "t2"),
        sample_episode(4, 4, 200, 20, "t4"),
        sample_episode(3, 4, 200, 20, "t3"),
        sample_episode(6, 4, 50, 1, "t6"),
        sample_episode(7, 4, 400, 1, "t7"),
        sample_episode(8, 4, 350, 2, "t8"),
    ];
    let summary = sample_episodes_summary(episodes.len());
    let payload = super::bounded_episodes_payload(Some(4), episodes, 5, &summary, true, &[]);
    let keys: Vec<&str> = payload
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "drift_count",
            "episodes",
            "mission",
            "parity_ok",
            "summary",
            "warnings",
        ]
    );
    assert_eq!(payload["mission"], 4);
    assert_eq!(payload["summary"]["total"], 8);
    assert_eq!(payload["parity_ok"], true);
    assert_eq!(payload["warnings"], 0);
    assert_eq!(payload["drift_count"], 0);
    let ids: Vec<i64> = payload["episodes"]
        .as_array()
        .expect("episodes array")
        .iter()
        .filter_map(|ep| ep["task_id"].as_i64())
        .collect();
    assert_eq!(ids, [7, 8, 5, 4, 3]);

    // Default limit (50) and hard upper cap (200).
    let many: Vec<_> = (1..=250)
        .map(|i| sample_episode(i, 9, i * 10, i, "brief"))
        .collect();
    let many_summary = sample_episodes_summary(many.len());
    let default_limit = super::parse_episodes_limit_query("").unwrap();
    let default_payload = super::bounded_episodes_payload(
        Some(9),
        many.clone(),
        default_limit,
        &many_summary,
        true,
        &[],
    );
    let default_ids: Vec<i64> = default_payload["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|ep| ep["task_id"].as_i64())
        .collect();
    assert_eq!(default_ids.len(), 50);
    assert_eq!(default_ids.first(), Some(&250));
    assert_eq!(default_ids.last(), Some(&201));

    let capped_limit = super::parse_episodes_limit_query("limit=500").unwrap();
    let capped_payload =
        super::bounded_episodes_payload(Some(9), many, capped_limit, &many_summary, true, &[]);
    let capped_ids: Vec<i64> = capped_payload["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|ep| ep["task_id"].as_i64())
        .collect();
    assert_eq!(capped_ids.len(), 200);
    assert_eq!(capped_ids.first(), Some(&250));
    assert_eq!(capped_ids.last(), Some(&51));
}

#[test]
fn bounded_episodes_payload_respects_byte_budget() {
    const { assert!(super::EPISODES_MAX_BODY_BYTES < 4_194_304) };

    let large_brief = "x".repeat(10_000);
    let episodes: Vec<_> = (1..=10)
        .map(|i| sample_episode(i, 1, i * 100, i, &large_brief))
        .collect();
    let summary = sample_episodes_summary(episodes.len());
    let payload = super::bounded_episodes_payload_with_cap(
        Some(1),
        episodes,
        10,
        &summary,
        true,
        &[],
        35_000,
    );
    let encoded_len = payload.to_string().len();
    assert!(encoded_len <= 35_000, "encoded_len={encoded_len}");
    let kept = payload["episodes"].as_array().unwrap();
    assert!(!kept.is_empty() && kept.len() < 10, "kept={}", kept.len());
    assert_eq!(kept[0]["task_id"], 10);

    let huge_utf8 = "€".repeat(40_000);
    let mut single = sample_episode(99, 2, 500, 99, &huge_utf8);
    single.last_report = Some(huge_utf8.clone());
    let single_summary = sample_episodes_summary(1);
    let trimmed = super::bounded_episodes_payload_with_cap(
        Some(2),
        vec![single],
        5,
        &single_summary,
        true,
        &[],
        20_000,
    );
    assert!(trimmed.to_string().len() <= 20_000);
    assert_eq!(trimmed["episodes"].as_array().unwrap().len(), 1);
    assert!(trimmed["episodes"][0]["brief"].as_str().unwrap().len() <= 4096);
    assert!(super::truncate_utf8(&huge_utf8, 4096).len() <= 4096);
}

fn sample_v1_node(name: &str) -> spawn_postgres::NodeV1 {
    spawn_postgres::NodeV1 {
        name: name.to_string(),
        node_id: Some("a".repeat(64)),
        cell_id: "c0".to_string(),
        status: spawn_postgres::NodeStatus::Active,
        drained: false,
        degraded: false,
        lost_recorded: false,
        host_fault_strikes: 0,
        boot_id: Some("0".repeat(32)),
        beat_seq: 1,
        last_beat_ms: Some(1_000_000),
        spec_sha256: Some("b".repeat(64)),
        spec: None,
        warm_bases: Vec::new(),
        power: None,
        build_sha: None,
        node_version: None,
        load1_milli: None,
        mem_available_mb: None,
        mem_total_bytes: None,
        mem_avail_bytes: None,
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        capacities: None,
        spec_matched: true,
        beat_state: Some("idle".to_string()),
        unready_reasons: Vec::new(),
        root_disk_misuse: false,
        scratch_free_mb: None,
        scratch_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        disks: Vec::new(),
        upgrade: None,
    }
}

/// Through the real store: `/api/fleet` carries `/api/nodes`' list (a
/// P1 join and a `spawn-node` v1 enrolment alike), and `/api/home`
/// counts the cluster from that same list: single host before any node,
/// a cluster of the control plane and every enrolled worker after.
#[test]
fn the_fleet_and_home_carry_the_enrolled_nodes() {
    in_test_schema(|owner, store| {
        super::with_reader_url(owner, || {
            let home =
                super::home::home(super::Freshness::Now).expect("/api/home before any node");
            assert_eq!(home["cluster"]["topology"], json!({"kind": "single_host"}));
            assert_eq!(
                super::fleet(super::Freshness::Now).expect("/api/fleet")["nodes"],
                json!([])
            );
        });
        store
            .node_record(&json!({"type": "node.joined", "name": "p1-runner",
                "ssh": "owner@runner.example", "arch": "x86_64", "os": "linux",
                "kernel": "6", "cores": 4, "mem_total": 1, "disk_free": 1,
                "cpu_max": null, "mem_max": null, "gpu": null, "exit_country": null}))
            .expect("a P1 join");
        store
            .node_enroll_token("v1-runner", None, &[7; 32], 600_000)
            .expect("a v1 enrolment");
        super::with_reader_url(owner, || {
            let listed = super::nodes().expect("/api/nodes")["nodes"].clone();
            let names: Vec<&str> = listed
                .as_array()
                .expect("a list")
                .iter()
                .filter_map(|node| node["name"].as_str())
                .collect();
            assert!(names.contains(&"p1-runner"), "{listed}");
            assert_eq!(
                super::fleet(super::Freshness::Now).expect("/api/fleet")["nodes"],
                listed,
                "the fleet's nodes are /api/nodes' list"
            );
            let home = super::home::home(super::Freshness::Now).expect("/api/home with nodes");
            let topology = &home["cluster"]["topology"];
            assert_eq!(topology["kind"], "cluster", "{home:#}");
            assert_eq!(
                topology["total_nodes"].as_u64(),
                Some(1 + names.len() as u64),
                "the control plane and every enrolled worker: {home:#}"
            );
            let workers: Vec<&str> = home["cluster"]["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .filter(|node| node["kind"] == "worker")
                .filter_map(|node| node["name"].as_str())
                .collect();
            assert!(workers.contains(&"p1-runner"), "{home:#}");
            assert_eq!(home["cluster"]["nodes"][0]["kind"], "control_plane");
            let agents = &home["agents"];
            assert_eq!(
                agents["running"].as_u64().unwrap()
                    + agents["idle"].as_u64().unwrap()
                    + agents["waiting_human"].as_u64().unwrap()
                    + agents["unreachable"].as_u64().unwrap(),
                agents["total"].as_u64().unwrap()
            );
            assert!(home["supervisor"]["state"]["kind"].is_string(), "{home:#}");
        });
    });
}

/// R2-1 (PR #313 Part-1 CR P1): with a reader pool of size 1 a cold
/// `/api/home` must succeed. `home::read` used to take the request's own
/// store first and then call `label_context`, whose cold label-facts load
/// opens a SECOND lease on the same size-1 pool; the nested acquire waits
/// out the busy timeout and the whole home read fails (HTTP 503 under
/// `SPAWN_SERVE_READS_POOL=1`). The label facts are now loaded (and their
/// lease released/parked) before the request store is taken.
#[test]
fn cold_home_succeeds_under_a_size_one_reader_pool() {
    use std::time::Duration;
    in_test_schema(|owner, _store| {
        // A unique pool target per schema URL, so no ambient cache slot or
        // other test's pool can mask the nested-lease ordering.
        let pool = super::ipc::RoleConnPool::new(
            "reads-r2-home",
            zeroize::Zeroizing::new(owner.to_string()),
            1,
            Duration::from_millis(750),
        );
        let home = super::run_with_reader_pool_status(
            &pool,
            false,
            || super::home::home(super::Freshness::Now),
            |result: &Result<serde_json::Value, String>| result.is_err(),
            |error: super::ipc::PoolError| -> Result<serde_json::Value, String> {
                Err(error.to_string())
            },
        );
        let home = home.expect(
            "cold /api/home read succeeds with a size-1 reader pool (R2-1: \
             label facts must load before the request store)",
        );
        assert!(home["system_status"].is_object(), "{home:#}");
        assert_eq!(
            home["cluster"]["topology"]["kind"], "single_host",
            "{home:#}"
        );
        assert!(home["supervisor"]["state"]["kind"].is_string(), "{home:#}");
        // The single slot must be back in the pool with no leaked lease.
        assert_eq!(pool.stats().0, 0, "no reader connection left in use");
    });
}

#[test]
fn merge_nodes_with_v1_surfaces_enrolled_v1_nodes_with_telemetry_and_no_secrets() {
    let now = 1_000_000;
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let p1 = json!([
        {
            "name": "legacy-ssh",
            "ssh": "owner@legacy.local",
            "endpoint": null,
            "note": "keep private",
            "pubkey": "secret-pubkey",
            "transport": "ssh",
            "mode": "direct",
            "via": [],
            "state": "live",
            "power": null
        }
    ]);

    let mut n252 = sample_v1_node("n252");
    n252.build_sha = Some(sha.to_string());
    n252.node_version = Some("0.1.0".to_string());
    n252.power = Some(json!({
        "on_ac": true,
        "battery_pct": 100,
        "charging": false,
        "remaining_mins": null
    }));

    let mut nlost = sample_v1_node("nlost");
    nlost.last_beat_ms = Some(now - 200_000);

    let mut nbatt = sample_v1_node("nbatt");
    nbatt.power = Some(json!({
        "on_ac": false,
        "battery_pct": 15,
        "charging": false,
        "remaining_mins": 30
    }));

    let mut ndrained = sample_v1_node("ndrained");
    ndrained.drained = true;

    let mut ndegraded = sample_v1_node("ndegraded");
    ndegraded.degraded = true;
    ndegraded.host_fault_strikes = 3;

    let merged = super::merge_nodes_with_v1(
        p1,
        &[n252, nlost, nbatt, ndrained, ndegraded],
        now,
        20,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    let rows = merged.as_array().expect("merged array");
    assert_eq!(rows.len(), 6);

    let p1_row = &rows[0];
    assert_eq!(p1_row["name"], "legacy-ssh");
    assert_eq!(p1_row["transport"], "ssh");
    for hidden in ["ssh", "endpoint", "note", "pubkey"] {
        assert!(p1_row.get(hidden).is_none(), "{hidden}");
    }

    let r_n252 = &rows[1];
    assert_eq!(r_n252["name"], "n252");
    assert_eq!(r_n252["proto"], "node-v1");
    assert_eq!(r_n252["status"], "active");
    assert_eq!(r_n252["build_sha"], sha);
    assert_eq!(r_n252["node_version"], "0.1.0");
    assert_eq!(r_n252["state"], "active");
    assert_eq!(r_n252["lost"], false);
    assert_eq!(r_n252["schedulable"], true);
    assert_eq!(r_n252["low_battery_drain"], false);
    assert_eq!(r_n252["effective_drained"], false);
    assert_eq!(r_n252["host_fault_strikes"], 0);
    assert_eq!(r_n252["last_beat_ms"], now);
    assert_eq!(r_n252["power"]["on_ac"], true);
    for hidden in ["ssh", "endpoint", "note", "pubkey"] {
        assert!(r_n252.get(hidden).is_none(), "{hidden}");
    }

    let r_lost = &rows[2];
    assert_eq!(r_lost["state"], "lost");
    assert_eq!(r_lost["lost"], true);
    assert_eq!(r_lost["schedulable"], false);

    let r_batt = &rows[3];
    assert_eq!(r_batt["state"], "active");
    assert_eq!(r_batt["low_battery_drain"], true);
    assert_eq!(r_batt["effective_drained"], true);
    assert_eq!(r_batt["schedulable"], false);

    let r_drained = &rows[4];
    assert_eq!(r_drained["state"], "active,drained");
    assert_eq!(r_drained["effective_drained"], true);
    assert_eq!(r_drained["schedulable"], false);

    let r_degraded = &rows[5];
    assert_eq!(r_degraded["state"], "active,degraded");
    assert_eq!(r_degraded["host_fault_strikes"], 3);
    assert_eq!(r_degraded["schedulable"], false);
}

#[test]
fn merge_nodes_with_v1_projects_hardware_specs_and_beat_telemetry() {
    let now = 1_000_000;
    let mut n252 = sample_v1_node("n252");
    n252.spec = Some(json!({
        "v": 1,
        "name": "n252",
        "cell_id": "c0",
        "labels": ["linux", "x86_64"],
        "resources_total": { "cores": 192, "mem_mb": 2_000_000, "disk_mb": 3_460_000 },
        "tmpfs_budget_mb": 262_144
    }));
    n252.load1_milli = Some(19_200);
    n252.mem_available_mb = Some(1_000_000);
    n252.tmpfs_free_mb = Some(250_000);
    n252.tmpfs_total_mb = Some(262_144);

    let merged = super::merge_nodes_with_v1(
        json!([]),
        &[n252],
        now,
        20,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    let row = &merged.as_array().expect("merged array")[0];
    assert_eq!(row["arch"], "x86_64");
    assert_eq!(row["os"], "linux");
    assert_eq!(row["cores"], 192);
    assert_eq!(row["mem_total"], 2_000_000_u64 * 1024 * 1024);
    assert_eq!(row["disk_total"], 3_460_000_u64 * 1024 * 1024);
    assert_eq!(row["heartbeat"]["load1"], 19.2);
    assert_eq!(
        row["heartbeat"]["mem_available"],
        1_000_000_u64 * 1024 * 1024
    );
    assert_eq!(row["cpu_pct"], 10.0);
    assert_eq!(row["mem_used_pct"], 50.0);
    assert_eq!(row["heartbeat"]["tmpfs_free_mb"], 250_000);
    assert_eq!(row["heartbeat"]["tmpfs_total_mb"], 262_144);
}

#[test]
fn merge_nodes_with_v1_tracks_failover_policy_lost_ms_default_and_tuned() {
    let schema = spawn_postgres::testing::TestSchema::new("serve_v1_policy_lost");
    let owner = spawn_postgres::PostgresStore::connect_in_schema_with_options(
        schema.url(),
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("owner connect");
    let base_url = schema.url();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let reader_url =
        spawn_postgres::role_url_with_passfile(&owner_in_schema, "spawn_reader", None)
            .expect("reader url");
    let reader = spawn_postgres::PostgresStore::connect_with_options(
        &reader_url,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("reader connect");

    let mut silent_20s = sample_v1_node("n252");
    silent_20s.last_beat_ms = Some(1_000_000);
    let batch = [silent_20s];

    // Default 30s: 20s silent stays active, 35s silent becomes lost.
    let default_ms = super::node_v1_lost_after_ms(&reader).expect("default policy via reader");
    assert_eq!(default_ms, 30_000);
    let at_20s = super::merge_nodes_with_v1(json!([]), &batch, 1_020_000, 0, default_ms, None);
    assert_eq!(at_20s[0]["state"], "active");
    assert_eq!(at_20s[0]["lost"], false);
    let at_35s = super::merge_nodes_with_v1(json!([]), &batch, 1_035_000, 0, default_ms, None);
    assert_eq!(at_35s[0]["state"], "lost");
    assert_eq!(at_35s[0]["lost"], true);

    // Tuned to 15s: 20s silent now displays lost via reader lookup.
    owner
        .set_node_failover_policy(15_000, 30_000, 30_000)
        .unwrap();
    let tuned_15s = super::node_v1_lost_after_ms(&reader).expect("15s policy via reader");
    assert_eq!(tuned_15s, 15_000);
    let at_20s_short =
        super::merge_nodes_with_v1(json!([]), &batch, 1_020_000, 0, tuned_15s, None);
    assert_eq!(at_20s_short[0]["state"], "lost");
    assert_eq!(at_20s_short[0]["lost"], true);

    // Tuned to 120s: 50s silent stays active via reader lookup.
    owner
        .set_node_failover_policy(120_000, 30_000, 30_000)
        .unwrap();
    let tuned_120s = super::node_v1_lost_after_ms(&reader).expect("120s policy via reader");
    assert_eq!(tuned_120s, 120_000);
    let at_50s_long =
        super::merge_nodes_with_v1(json!([]), &batch, 1_050_000, 0, tuned_120s, None);
    assert_eq!(at_50s_long[0]["state"], "active");
    assert_eq!(at_50s_long[0]["lost"], false);
}

#[test]
fn storage_tree_and_snapshot_validate_queries_and_ids_before_db() {
    let long_proj = format!("project={}", "a".repeat(257));
    for bad_query in [
        "limit=0",
        "limit=501",
        "limit=abc",
        "limit=",
        "project=%ff",
        long_proj.as_str(),
        "project=bad%00proj",
        "project=bad%0aproj",
        "project=bad%7fproj",
    ] {
        let ans = super::storage_tree_answer(bad_query);
        assert_eq!(ans.status, 400, "{bad_query}: {}", ans.body);
        let err = super::parse_storage_tree_query(bad_query).expect_err(bad_query);
        assert!(err.starts_with(super::BAD_REQUEST), "{bad_query}: {err}");
    }
    assert_eq!(
        super::parse_storage_tree_query("project=my%2Dproj&limit=40").expect("valid query"),
        (Some("my-proj".to_string()), 40)
    );
    for bad_id in ["bad", "sha256:1234", "g".repeat(40).as_str(), "%zz"] {
        let ans = super::storage_snapshot_answer(bad_id);
        assert_eq!(ans.status, 400, "{bad_id}: {}", ans.body);
    }
}

#[test]
fn storage_classify_ref_kind_and_ref_log_action() {
    assert_eq!(
        super::classify_ref_kind("main", spawn_postgres::RefKind::Main),
        super::StorageRefKind::Main
    );
    assert_eq!(
        super::classify_ref_kind("refs/spawn/tasks/42/head", spawn_postgres::RefKind::Branch),
        super::StorageRefKind::Task
    );
    assert_eq!(
        super::classify_ref_kind(
            "refs/spawn/tasks/42/accepted",
            spawn_postgres::RefKind::Branch
        ),
        super::StorageRefKind::Task
    );
    assert_eq!(
        super::classify_ref_kind("task/42", spawn_postgres::RefKind::Branch),
        super::StorageRefKind::Task
    );
    assert_eq!(
        super::classify_ref_kind(
            "refs/spawn/workers/w1/head",
            spawn_postgres::RefKind::Branch
        ),
        super::StorageRefKind::Worker
    );
    assert_eq!(
        super::classify_ref_kind("refs/heads/spawn/w1", spawn_postgres::RefKind::Branch),
        super::StorageRefKind::Worker
    );
    assert_eq!(
        super::classify_ref_kind("worker/agent-1", spawn_postgres::RefKind::Branch),
        super::StorageRefKind::Worker
    );
    assert_eq!(
        super::classify_ref_kind("feature/misc", spawn_postgres::RefKind::Branch),
        super::StorageRefKind::Worker
    );
    assert_eq!(
        super::classify_ref_kind("wip/w1", spawn_postgres::RefKind::Wip),
        super::StorageRefKind::Wip
    );
    assert_eq!(
        super::classify_ref_kind("v0.1.0", spawn_postgres::RefKind::Tag),
        super::StorageRefKind::Tag
    );

    assert_eq!(
        super::classify_ref_log_action(None, "bootstrap main"),
        super::RefLogAction::Created
    );
    assert_eq!(
        super::classify_ref_log_action(Some("sha256:a"), "land task 42 merge"),
        super::RefLogAction::Merged
    );
    assert_eq!(
        super::classify_ref_log_action(Some("sha256:a"), "checkpoint fast-forward"),
        super::RefLogAction::FastForwarded
    );
    assert_eq!(
        super::classify_ref_log_action(Some("sha256:a"), "rollback to prior snapshot"),
        super::RefLogAction::RolledBack
    );
    assert_eq!(
        super::classify_ref_log_action(Some("sha256:a"), "retire d6 project refs"),
        super::RefLogAction::Retired
    );
    assert_eq!(
        super::classify_ref_log_action(Some("sha256:a"), "retarget branch"),
        super::RefLogAction::Moved
    );
}

#[test]
fn storage_recovery_commands_escape_shell_tokens_and_utf8_ids() {
    assert_eq!(
        super::short_snapshot_id("sha256:αβγδ1234567890"),
        "αβγδ12345678"
    );
    let injected_snap = spawn_postgres::SnapshotRow {
        id: "sha256:αβ'$(id);abcd".to_string(),
        git_oid: "abc';$(id)".to_string(),
        tree: "sha256:00".to_string(),
        parents: vec![],
        project: "proj'; rm -rf / #".to_string(),
        state: spawn_postgres::SnapshotState::Live,
        created_at_ms: 1000,
    };
    let cmds = super::recovery_commands_for_snapshot(&injected_snap);
    assert_eq!(cmds.len(), 4);
    assert!(
        cmds[0]["command"]
            .as_str()
            .unwrap()
            .contains("'proj'\"'\"'; rm -rf / #'")
    );
    assert!(
        cmds[1]["command"]
            .as_str()
            .unwrap()
            .contains("spawn storage verify-bundle --bundle '/tmp/spawn-verify-αβ'\"'\"'$(id);abc.bundle' --project 'proj'\"'\"'; rm -rf / #' --json"),
        "{:?}",
        cmds[1]
    );
    assert!(
        cmds[3]["command"]
            .as_str()
            .unwrap()
            .contains("'recover/αβ'\"'\"'$(id);abc'")
    );
}

#[test]
fn storage_tree_and_snapshot_graceful_when_database_url_unset() {
    let verify_unconfigured = || {
        let tree_ans = super::storage_tree_answer("");
        assert_eq!(tree_ans.status, 200, "{}", tree_ans.body);
        assert!(tree_ans.etag.is_some());
        let tree_body: serde_json::Value =
            serde_json::from_str(&tree_ans.body).expect("json tree");
        assert_eq!(tree_body["nodes"], json!([]));
        assert_eq!(tree_body["refs"], json!([]));
        assert_eq!(tree_body["history"], json!([]));
        assert_eq!(tree_body["summary"]["total_snapshots"], 0);
        assert!(
            tree_body["summary"]["mode_note"]
                .as_str()
                .unwrap_or_default()
                .contains("SPAWN_DATABASE_URL is not configured"),
            "{}",
            tree_ans.body
        );

        let digest = format!("sha256:{}", "aa".repeat(32));
        let snap_ans = super::storage_snapshot_answer(&digest);
        assert_eq!(snap_ans.status, 404, "{}", snap_ans.body);
        let snap_body: serde_json::Value =
            serde_json::from_str(&snap_ans.body).expect("json snap");
        assert_eq!(snap_body["code"], "snapshot_not_found");
    };

    // Explicit unconfigured URL path (covers environments where SPAWN_DATABASE_URL may be exported).
    super::with_reader_url("", verify_unconfigured);
    // Real unset SPAWN_DATABASE_URL path when running cleanly without DB env vars.
    if crate::env_value("SPAWN_DATABASE_URL").is_none()
        && crate::env_value("SPAWN_SERVE_DATABASE_URL").is_none()
    {
        verify_unconfigured();
    }

    // Genuine connection/SQL errors must still report HTTP 500 rather than silently returning 200.
    super::with_reader_url("postgres://invalid:invalid@127.0.0.1:1/nonexistent", || {
        let err_ans = super::storage_tree_answer("");
        assert_eq!(err_ans.status, 500, "{}", err_ans.body);
    });
}

struct SeededD6Dag {
    s0: String,
    s1: String,
    s3: String,
    o0: String,
    o3: String,
}

fn seed_d6_test_dag(store: &spawn_postgres::PostgresStore) -> SeededD6Dag {
    let hex64 = |b: &str| format!("sha256:{}", b.repeat(32));
    let oid40 = |b: &str| b.repeat(20);
    let tree = hex64("aa");
    let (s0, o0) = (hex64("10"), oid40("10"));
    let (s1, o1) = (hex64("20"), oid40("20"));
    let (s2, o2) = (hex64("30"), oid40("30"));
    let (s3, o3) = (hex64("40"), oid40("40"));
    let (sb, ob) = (hex64("50"), oid40("50"));

    let s0_ref = std::slice::from_ref(&s0);
    let merge_parents = [s0.clone(), s1.clone()];
    let specs: [(&str, &str, &[String], &str, i64); 5] = [
        (&s0, &o0, &[], "proj-alpha", 1_700_000_000_000),
        (&s1, &o1, s0_ref, "proj-alpha", 1_700_000_010_000),
        (&s2, &o2, s0_ref, "proj-alpha", 1_700_000_020_000),
        (&s3, &o3, &merge_parents, "proj-alpha", 1_700_000_030_000),
        (&sb, &ob, &[], "proj-beta", 1_700_000_040_000),
    ];
    for (id, oid, parents, proj, ts) in specs {
        store
            .record_snapshot(id, oid, &tree, parents, proj, ts)
            .expect(id);
    }

    store
        .land_main_ref("proj-alpha", "main", None, &s0, None, "bootstrap main")
        .expect("bootstrap main");
    let mission = store
        .mission_add("D6 serve test", &json!(["/tmp/proj-alpha.git"]), "human")
        .expect("add mission");
    store
        .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
        .expect("configure mission");
    let task = store
        .task_assign(mission, "ephemeral", "w_serve", "land d6", "default")
        .expect("assign");
    store.task_delivered(task, 1).expect("delivered");
    assert!(store.task_reported(task, "done").expect("reported"));
    store
        .integrator_record(&json!({
            "type": "task.gated",
            "id": task,
            "revision": 0,
            "verdict": "accepted",
            "base": o0,
            "candidate": o3,
            "project": "proj-alpha",
        }))
        .expect("task.gated");
    store
        .land_main_ref(
            "proj-alpha",
            "main",
            Some(&s0),
            &s3,
            Some(task),
            "land merge s3",
        )
        .expect("advance main");

    for (name, target, msg) in [
        ("worker/agent-1", &s1, "fork worker"),
        ("task/42", &s2, "fork task"),
        ("refs/spawn/tasks/99/head", &s1, "checkpoint fast-forward"),
    ] {
        store
            .cas_ref(
                "proj-alpha",
                name,
                spawn_postgres::RefKind::Branch,
                None,
                target,
                msg,
            )
            .expect(name);
    }
    store
        .land_main_ref("proj-beta", "main", None, &sb, None, "bootstrap beta")
        .expect("beta main");
    SeededD6Dag { s0, s1, s3, o0, o3 }
}

fn send_storage_test_http(reader_url: &str, raw_req: &str) -> Answer {
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let port = server.address().port();
    let shared = test_shared(&server);
    let url_for_worker = reader_url.to_string();
    let worker = std::thread::spawn(move || {
        let request = server.recv().expect("request");
        super::with_reader_url(&url_for_worker, || {
            handle(request, &shared).expect("answered");
        });
    });
    let answer = send_raw_http_text(port, raw_req, None);
    worker.join().expect("handler");
    parse_http_answer(&answer)
}

fn assert_storage_store_queries(
    reader_store: &spawn_postgres::PostgresStore,
    dag: &SeededD6Dag,
) {
    let tree_json = super::storage_tree_for_store(reader_store, Some("proj-alpha"), 120)
        .expect("proj-alpha tree");
    assert_eq!(tree_json["projects"], json!(["proj-alpha", "proj-beta"]));
    assert_eq!(tree_json["active_project"], "proj-alpha");
    assert_eq!(tree_json["summary"]["backend"], "d6");
    assert_eq!(tree_json["summary"]["total_snapshots"], 4);
    assert_eq!(tree_json["summary"]["active_refs"], 4);
    assert_eq!(tree_json["summary"]["history_entries"], 5);
    assert_eq!(tree_json["summary"]["truncated"], false);
    assert_eq!(tree_json["nodes"][0]["snapshot_id"], dag.s3);
    assert!(tree_json["nodes"][0].get("is_merge").is_none());
    assert_eq!(tree_json["nodes"][0]["parent_ids"], json!([dag.s0, dag.s1]));
    assert_eq!(tree_json["nodes"][0]["refs"][0]["name"], "main");
    assert!(tree_json["nodes"][0]["refs"][0].get("ref_kind").is_none());
    assert_eq!(tree_json["refs"][0].get("ref_kind"), None);
    assert_eq!(tree_json["history"][0]["name"], "refs/spawn/tasks/99/head");
    assert_eq!(tree_json["history"][0]["kind"], "task");
    assert!(tree_json["history"][0].get("ref_kind").is_none());
    assert_eq!(tree_json["history"][3]["action"], "merged");

    let s3_lookup = super::parse_snapshot_lookup(&dag.s3).expect("parse s3");
    let snap_s3 = super::storage_snapshot_for_store(reader_store, &s3_lookup)
        .expect("query s3")
        .expect("s3 exists");
    assert_eq!(snap_s3["snapshot"]["snapshot_id"], dag.s3);
    assert!(snap_s3["snapshot"].get("is_merge").is_none());
    assert_eq!(snap_s3["ancestors"].as_array().unwrap().len(), 2);
    assert_eq!(snap_s3["refs"][0]["name"], "main");
    assert_eq!(snap_s3["recovery_commands"].as_array().unwrap().len(), 4);

    let o0_lookup = super::parse_snapshot_lookup(&dag.o0).expect("parse o0");
    let snap_s0_by_oid = super::storage_snapshot_for_store(reader_store, &o0_lookup)
        .expect("query o0")
        .expect("o0 exists");
    assert_eq!(snap_s0_by_oid["snapshot"]["snapshot_id"], dag.s0);
    assert_eq!(snap_s0_by_oid["children"].as_array().unwrap().len(), 3);
}

fn assert_storage_http_roundtrips(reader_url: &str, dag: &SeededD6Dag) {
    let tree_res = send_storage_test_http(
        reader_url,
        "GET /api/storage/tree?project=proj-alpha HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(tree_res.status, 200, "{}", tree_res.head);
    assert_eq!(tree_res.body["summary"]["total_snapshots"], 4);
    let etag = tree_res
        .head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("etag").then(|| v.trim().to_string())
        })
        .expect("ETag header");
    let cached = send_storage_test_http(
        reader_url,
        &format!(
            "GET /api/storage/tree?project=proj-alpha HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(cached.status, 304, "{}", cached.head);

    let snap_res = send_storage_test_http(
        reader_url,
        &format!(
            "GET /api/storage/snapshot/{} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n",
            dag.s3
        ),
    );
    assert_eq!(snap_res.status, 200, "{}", snap_res.head);
    assert_eq!(snap_res.body["snapshot"]["git_oid"], dag.o3);

    let missing_id = format!("sha256:{}", "ff".repeat(32));
    let not_found = send_storage_test_http(
        reader_url,
        &format!(
            "GET /api/storage/snapshot/{missing_id} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(not_found.status, 404, "{}", not_found.head);

    let bad_res = send_storage_test_http(
        reader_url,
        "GET /api/storage/snapshot/not-valid HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(bad_res.status, 400, "{}", bad_res.head);

    let method_res = send_storage_test_http(
        reader_url,
        "POST /api/storage/tree HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(method_res.status, 405, "{}", method_res.head);
}

#[test]
fn storage_tree_and_snapshot_endpoints_work_empty_and_with_d6_dag() {
    in_test_schema(|owner, store| {
        let reader_url = spawn_postgres::role_url_with_passfile(owner, "spawn_reader", None)
            .expect("reader role url");
        let reader_store = spawn_postgres::PostgresStore::connect_with_options(
            &reader_url,
            &spawn_postgres::ConnectOptions::default(),
        )
        .expect("connect reader store");

        let empty = super::storage_tree_for_store(&reader_store, None, 120)
            .expect("empty tree succeeds");
        assert_eq!(empty["nodes"].as_array().unwrap().len(), 0);
        assert_eq!(empty["refs"].as_array().unwrap().len(), 0);
        assert_eq!(empty["history"].as_array().unwrap().len(), 0);
        assert_eq!(empty["summary"]["total_snapshots"], 0);
        assert_eq!(empty["summary"]["backend"], "d6");
        assert!(
            !empty["summary"]["mode_note"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
        );

        let dag = seed_d6_test_dag(store);
        assert_storage_store_queries(&reader_store, &dag);
        assert_storage_http_roundtrips(&reader_url, &dag);
    });
}
