fn write_mock_herdr_frame(
    stream: &mut std::os::unix::net::UnixStream,
    channel: u32,
    kind: u8,
    payload: &[u8],
) {
    use std::io::Write as _;
    let mut header = [0_u8; 9];
    header[0..4].copy_from_slice(&channel.to_le_bytes());
    header[4] = kind;
    let len = u32::try_from(payload.len()).expect("frame fits u32");
    header[5..9].copy_from_slice(&len.to_le_bytes());
    let _ = stream.write_all(&header);
    let _ = stream.write_all(payload);
}

pub(super) struct MockAgentServerState {
    selected: std::sync::atomic::AtomicUsize,
    turn: std::sync::atomic::AtomicU64,
    pub(super) mutations: std::sync::atomic::AtomicUsize,
    external_screen_reads: std::sync::atomic::AtomicUsize,
}

impl MockAgentServerState {
    fn mutation_count(&self) -> usize {
        self.mutations.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn external_reads(&self) -> usize {
        self.external_screen_reads
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn handle_mock_framed_attach(
    mut stream: std::os::unix::net::UnixStream,
    state: &MockAgentServerState,
) {
    use std::io::{Read as _, Write as _};
    let hello_ack = "{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n";
    if stream.write_all(hello_ack.as_bytes()).is_err() {
        return;
    }
    let mut hdr = [0_u8; 9];
    if stream.read_exact(&mut hdr).is_err() {
        return;
    }
    let payload_len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    let mut payload = vec![0_u8; payload_len.min(64 * 1024)];
    if stream.read_exact(&mut payload).is_err() {
        return;
    }
    let req: serde_json::Value = serde_json::from_slice(&payload).unwrap_or(serde_json::Value::Null);
    if req["params"]["terminal"].as_str() == Some("t2") {
        state
            .external_screen_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    write_mock_herdr_frame(&mut stream, 0, 0, br#"{"jsonrpc":"2.0","id":1,"result":{"channel":1}}"#);
    let paint = if state.selected.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        concat!(
            "\x18\x1b[!p\x1b[?1049l\x1b[H\x1b[2JSelect action:\r\n",
            "  \x1b[0;7m1. Allow\x1b[0m\r\n  2. Deny\x1b(B\x1b[0m\x1b[2;3H\x1b[?25l\x1b[?9001l",
        )
    } else {
        concat!(
            "\x18\x1b[!p\x1b[?1049l\x1b[H\x1b[2JSelect action:\r\n",
            "  1. Allow\r\n  \x1b[0;7m2. Deny\x1b[0m\x1b(B\x1b[0m\x1b[3;3H\x1b[?25l\x1b[?9001l",
        )
    };
    write_mock_herdr_frame(&mut stream, 1, 0, paint.as_bytes());
    write_mock_herdr_frame(&mut stream, 1, 2, b"");
}

fn mock_agent_list_result(turn_now: u64) -> serde_json::Value {
    json!({
        "terminals": [
            {
                "address": "t1", "name": "managed-worker",
                "labels": { "spawn_owner": "loop-a", "spawn_terminal": "spawn-exec_1" },
                "argv": ["claude"], "cwd": "/repo", "state": "live", "pid": 101,
                "cols": 120, "rows": 40, "title": "claude", "turn": turn_now, "keep": false
            },
            {
                "address": "t2", "name": "human-pty", "labels": {},
                "argv": ["python3", "menu.py"], "cwd": "/tmp", "state": "live", "pid": 202,
                "cols": 120, "rows": 40, "title": "menu",
                "status": { "state": "idle" }, "turn": turn_now, "keep": false
            }
        ],
        "hidden_finished": 0,
        "machines": []
    })
}

fn mock_agent_get_reply(id: &serde_json::Value, term: &str, turn_now: u64) -> serde_json::Value {
    if term != "t1" && term != "t2" {
        return json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": -32000, "message": format!("{term} not found"), "data": { "kind": "not_found" } }
        });
    }
    let labels = if term == "t1" {
        json!({ "spawn_owner": "loop-a", "spawn_terminal": "spawn-exec_1" })
    } else {
        json!({})
    };
    json!({
        "jsonrpc": "2.0", "id": id,
        "result": {
            "address": term, "labels": labels, "state": "live",
            "pid": if term == "t1" { 101 } else { 202 },
            "cols": 120, "rows": 40, "title": "menu",
            "status": { "state": "idle" }, "turn": turn_now
        }
    })
}

fn mock_agent_rpc_reply(req: &serde_json::Value, state: &MockAgentServerState) -> serde_json::Value {
    use std::sync::atomic::Ordering::SeqCst;
    let (method, params) = (req["method"].as_str().unwrap_or_default(), &req["params"]);
    let turn_now = state.turn.load(SeqCst);
    let ok = |result: serde_json::Value| json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
    match method {
        "terminal.list" => ok(mock_agent_list_result(turn_now)),
        "terminal.get" => mock_agent_get_reply(&req["id"], params["terminal"].as_str().unwrap_or_default(), turn_now),
        "terminal.read" => {
            if params["terminal"].as_str() == Some("t2") {
                state.external_screen_reads.fetch_add(1, SeqCst);
            }
            ok(json!({ "text": "Select action:\n  1. Allow\n  2. Deny\n", "complete": true, "how": "screen" }))
        }
        "terminal.keys" => {
            state.mutations.fetch_add(1, SeqCst);
            if params["keys"].as_array().is_some_and(|ks| ks.iter().any(|k| k.as_str() == Some("down"))) {
                state.selected.store(1, SeqCst);
            }
            let next_turn = state.turn.fetch_add(1, SeqCst) + 1;
            ok(json!({ "status": "idle", "turn": next_turn }))
        }
        "terminal.send" => {
            state.mutations.fetch_add(1, SeqCst);
            let next_turn = state.turn.fetch_add(1, SeqCst) + 1;
            ok(json!({ "status": "working", "turn": next_turn, "started": true }))
        }
        "terminal.interrupt" => {
            state.mutations.fetch_add(1, SeqCst);
            ok(json!({ "outcome": "stopped", "key": "esc" }))
        }
        "terminal.wait" => ok(json!({
            "terminal": params["terminal"], "ended": true, "reason": "status",
            "status": "idle", "turn": turn_now
        })),
        other => panic!("unexpected mock agent rpc method: {other}"),
    }
}

pub(super) fn spawn_mock_agent_uds(
    sock: &std::path::Path,
) -> (std::thread::JoinHandle<()>, Arc<MockAgentServerState>) {
    use std::io::{BufRead as _, Write as _};
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    let listener = std::os::unix::net::UnixListener::bind(sock).expect("bind mock agent uds");
    let state = Arc::new(MockAgentServerState {
        selected: AtomicUsize::new(0),
        turn: AtomicU64::new(1),
        mutations: AtomicUsize::new(0),
        external_screen_reads: AtomicUsize::new(0),
    });
    let srv_state = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.is_empty() {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).expect("valid mock rpc");
            let method = req["method"].as_str().unwrap_or_default();
            if method == "__stop" {
                let _ = (&stream).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
                break;
            }
            if method == "hello" && req["params"]["framed"] == true {
                drop(reader);
                handle_mock_framed_attach(stream, &srv_state);
                continue;
            }
            let resp = mock_agent_rpc_reply(&req, &srv_state);
            let _ = (&stream).write_all(format!("{resp}\n").as_bytes());
        }
    });
    (handle, state)
}

pub(super) fn stop_mock_agent_uds(sock: &std::path::Path) {
    use std::io::Write as _;
    if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(sock) {
        let _ = stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"__stop\",\"params\":{}}\n");
    }
}

/// Compact HTTP client wrapper for bearer-authenticated agent/queue API tests.
struct AgentApiClient {
    port: u16,
    hdr: String,
    json_hdr: String,
}

impl AgentApiClient {
    fn new(port: u16, token: &str) -> Self {
        let hdr = format!("Authorization: Bearer {token}\r\n");
        let json_hdr = format!("{hdr}Content-Type: application/json\r\n");
        Self { port, hdr, json_hdr }
    }
    fn get(&self, path: &str) -> Answer { raw_method(self.port, "GET", path, &self.hdr, "") }
    fn head(&self, path: &str) -> Answer { raw_method(self.port, "HEAD", path, &self.hdr, "") }
    fn post(&self, path: &str, body: &str) -> Answer {
        let h = if body.is_empty() { &self.hdr } else { &self.json_hdr };
        raw_method(self.port, "POST", path, h, body)
    }
    fn patch(&self, path: &str, body: &str) -> Answer {
        raw_method(self.port, "PATCH", path, &self.json_hdr, body)
    }
    fn delete(&self, path: &str) -> Answer { raw_method(self.port, "DELETE", path, &self.hdr, "") }
    fn post_action(&self, path: &str, action: &spawn_core::tui::TuiAction) -> Answer {
        self.post(path, &serde_json::to_string(action).expect("serialize action"))
    }
}

fn assert_agent_http_auth_and_viewer(
    port: u16,
    viewer: &str,
    expired: &str,
    srv_state: &MockAgentServerState,
) {
    use spawn_core::tui::{KeyChord, KeyChordSequence, TerminalOrigin, TuiAction, TuiSnapshot};

    let exp_hdr = format!("Authorization: Bearer {expired}\r\nContent-Type: application/json\r\n");
    for (method, path, body) in [
        ("GET", "/api/agents", ""),
        ("GET", "/api/agents/t2/snapshot", ""),
        ("GET", "/api/agents/t2/events", ""),
        ("POST", "/api/agents/t2/action", "{}"),
    ] {
        assert_eq!(raw_method(port, method, path, "", body).status, 401, "anon {method} {path}");
        assert_eq!(raw_method(port, method, path, &exp_hdr, body).status, 401, "expired {method} {path}");
    }

    let vc = AgentApiClient::new(port, viewer);
    for path in ["/api/agents", "/api/agents?all=true"] {
        let list_ans = vc.get(path);
        assert_eq!(list_ans.status, 200, "{path}: {list_ans:?}");
        assert_eq!(list_ans.body["count"], 1, "viewer only sees SpawnManaged: {list_ans:?}");
        let row = &list_ans.body["agents"][0];
        assert_eq!(row["address"], "t1");
        let origin: TerminalOrigin = serde_json::from_value(row["origin"].clone()).expect("origin");
        assert!(matches!(origin, TerminalOrigin::SpawnManaged { .. }));
    }
    assert_eq!(vc.head("/api/agents").status, 200);

    let managed_snap = vc.get("/api/agents/t1/snapshot");
    assert_eq!(managed_snap.status, 200, "{managed_snap:?}");
    let t1_snap: TuiSnapshot = serde_json::from_value(managed_snap.body).expect("t1 snapshot");
    assert_eq!(t1_snap.address(), "t1");
    assert_eq!(vc.head("/api/agents/t1/snapshot").status, 200);

    let managed_events = vc.get("/api/agents/t1/events");
    assert_eq!(managed_events.status, 200, "{managed_events:?}");
    assert_eq!(managed_events.body["address"], "t1");
    assert!(managed_events.body["events"].is_array());
    assert_eq!(vc.head("/api/agents/t1/events").status, 200);

    for method in ["GET", "HEAD"] {
        for ext_path in ["/api/agents/t2/snapshot", "/api/agents/t2/events"] {
            assert_eq!(raw_method(port, method, ext_path, &vc.hdr, "").status, 403);
        }
    }
    assert_eq!(srv_state.external_reads(), 0);

    let down_action = TuiAction::SendKeys {
        keys: KeyChordSequence::single(KeyChord::parse("down").expect("down")),
        expected_guard: Some(t1_snap.guard()),
    };
    for path in ["/api/agents/t1/action", "/api/agents/t2/action"] {
        let deny = vc.post_action(path, &down_action);
        assert_eq!(deny.status, 403, "{path}: {deny:?}");
        assert_eq!(deny.body["error"].as_str(), Some(super::auth_token::READONLY_MUTATION_ERROR));
    }
    assert_eq!(srv_state.mutation_count(), 0);
}

fn assert_agent_http_admin_validation(admin: &AgentApiClient) {
    use spawn_core::tui::TerminalOrigin;
    let list_ans = admin.get("/api/agents");
    assert_eq!(list_ans.status, 200, "{list_ans:?}");
    assert_eq!(list_ans.body["count"], 2);
    let origins: Vec<TerminalOrigin> = list_ans.body["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .map(|item| serde_json::from_value(item["origin"].clone()).expect("origin"))
        .collect();
    assert!(origins.contains(&TerminalOrigin::External {}));

    for (path, status) in [
        ("/api/agents?all=maybe", 400),
        ("/api/agents/bad%20addr/snapshot", 400),
        ("/api/agents/a%2Fb%2Fc/snapshot", 400),
        ("/api/agents/missing/snapshot", 404),
        ("/api/agents/missing/events", 404),
        ("/api/agents/t1/events?limit=0", 400),
        ("/api/agents/t1/events?limit=1001", 400),
        ("/api/agents/t1/events?limit=abc", 400),
        ("/api/agents/t1/events?after_key=", 400),
        (&format!("/api/agents/t1/events?after_key={}", "k".repeat(300)), 400),
    ] {
        assert_eq!(admin.get(path).status, status, "{path}");
    }
    assert_eq!(admin.post("/api/agents/t1/events", "{}").status, 405);
    assert_eq!(admin.post("/api/agents", "{}").status, 405);
    assert_eq!(admin.get("/api/agents/t2/action").status, 405);

    let admin_events = admin.get("/api/agents/t2/events?limit=10");
    assert_eq!(admin_events.status, 200, "{admin_events:?}");
    assert_eq!(admin_events.body["address"], "t2");
    assert!(admin_events.body["count"].as_u64().is_some());
    assert!(admin_events.body["summary"]["health"]["health"].is_string());
    if let Some(cursor) = admin_events.body["latest_key"].as_str() {
        let delta = admin.get(&format!("/api/agents/t2/events?after_key={cursor}"));
        assert_eq!(delta.status, 200, "{delta:?}");
        assert_eq!(delta.body["count"], 0);
        assert_eq!(delta.body["cursor_reset"], false);
    }

    for bad_body in [
        "{}",
        r#"{"action":"send_text","text":"","policy":{"kind":"when_unblocked"}}"#,
        r#"{"action":"send_text","text":"x","policy":{"kind":"force_even_if_blocked","expected_guard":"0x1"}}"#,
        r#"{"action":"wait_settled","timeout_ms":0}"#,
    ] {
        assert_eq!(admin.post("/api/agents/t2/action", bad_body).status, 400, "{bad_body}");
    }
}

fn assert_agent_http_admin_actions(admin: &AgentApiClient) {
    use spawn_core::tui::{
        KeyChord, KeyChordSequence, SendPolicy, SnapshotFidelity, TerminalLiveState, TuiAction,
        TuiActionOutcome, TuiSnapshot, WaitReason,
    };

    let snap_ans = admin.get("/api/agents/t2/snapshot");
    assert_eq!(snap_ans.status, 200, "{snap_ans:?}");
    let snap1: TuiSnapshot = serde_json::from_value(snap_ans.body).expect("TuiSnapshot JSON");
    assert!(matches!(snap1.fidelity(), SnapshotFidelity::StyledVt { .. }));
    assert!(matches!(snap1.live_state(), TerminalLiveState::Live { pid: Some(202) }));
    let guard1 = snap1.guard();

    let exec_down = admin.post_action(
        "/api/agents/t2/action",
        &TuiAction::SendKeys {
            keys: KeyChordSequence::single(KeyChord::parse("down").expect("down")),
            expected_guard: Some(guard1),
        },
    );
    assert_eq!(exec_down.status, 200, "{exec_down:?}");
    assert!(matches!(
        serde_json::from_value::<TuiActionOutcome>(exec_down.body).expect("KeysSent"),
        TuiActionOutcome::KeysSent { .. }
    ));

    let stale_res = admin.post_action(
        "/api/agents/t2/action",
        &TuiAction::SendKeys {
            keys: KeyChordSequence::single(KeyChord::parse("enter").expect("enter")),
            expected_guard: Some(guard1),
        },
    );
    assert_eq!(stale_res.status, 409, "{stale_res:?}");

    let fresh_snap: TuiSnapshot =
        serde_json::from_value(admin.get("/api/agents/t2/snapshot").body).expect("fresh snapshot");
    let guard2 = fresh_snap.guard();
    assert_ne!(guard2, guard1);

    let send_res = admin.post_action(
        "/api/agents/t2/action",
        &TuiAction::SendText {
            text: "proceed".to_string(),
            policy: SendPolicy::OnlyIf { expected_guard: guard2, status: None },
            wait_timeout_ms: Some(1_000),
        },
    );
    assert_eq!(send_res.status, 200, "{send_res:?}");
    assert!(matches!(
        serde_json::from_value::<TuiActionOutcome>(send_res.body).expect("TextSent"),
        TuiActionOutcome::TextSent { .. }
    ));

    let int_res = admin.post_action(
        "/api/agents/t2/action",
        &TuiAction::Interrupt { timeout_ms: Some(1_000) },
    );
    assert_eq!(int_res.status, 200, "{int_res:?}");
    assert!(matches!(
        serde_json::from_value::<TuiActionOutcome>(int_res.body).expect("Interrupted"),
        TuiActionOutcome::Interrupted(_)
    ));

    let wait_res = admin.post_action(
        "/api/agents/t2/action",
        &TuiAction::WaitSettled {
            after_turn: None,
            output_contains: None,
            timeout_ms: 1_000,
        },
    );
    assert_eq!(wait_res.status, 200, "{wait_res:?}");
    assert!(matches!(
        serde_json::from_value::<TuiActionOutcome>(wait_res.body).expect("Waited"),
        TuiActionOutcome::Waited(ref w) if w.ended() && w.reason == WaitReason::Status {}
    ));
}

#[test]
fn agent_error_status_maps_closed_kinds_without_substring_guessing() {
    use spawn_host::herdr_global::GlobalErrorKind;
    for (kind, status) in [
        (GlobalErrorKind::InvalidParams, 400),
        (GlobalErrorKind::ForbiddenExternal, 403),
        (GlobalErrorKind::NotFound, 404),
        (GlobalErrorKind::GuardMismatch, 409),
        (GlobalErrorKind::UnobservableSelection, 409),
        (GlobalErrorKind::StateConflict, 409),
        (GlobalErrorKind::AmbiguousAddress, 409),
        (GlobalErrorKind::Unavailable, 503),
        (GlobalErrorKind::Internal, 500),
    ] {
        assert_eq!(super::agent_queue::agent_error_status(kind), status);
    }
}

#[test]
fn agent_http_endpoints_enforce_rbac_snapshot_and_action_validation() {
    let sock_dir = short_uds_sock_dir("agent-http");
    let mock_sock = sock_dir.join("hc.sock");
    let (srv_handle, srv_state) = spawn_mock_agent_uds(&mock_sock);

    in_test_schema(|owner, store| {
        execution_starts(store);
        let master = "agent-http-master-secret";
        let (viewer, expired) = mint_test_viewer_pair(master);
        with_live_viewer_server_with_agent_socket(owner, master, Some(mock_sock.clone()), |port, _| {
            assert_agent_http_auth_and_viewer(port, &viewer, &expired, &srv_state);
            let admin = AgentApiClient::new(port, master);
            assert_agent_http_admin_validation(&admin);
            assert_agent_http_admin_actions(&admin);
        });
    });

    stop_mock_agent_uds(&mock_sock);
    srv_handle.join().expect("mock agent srv join");
}

fn assert_agent_queue_http_viewer_rbac_and_errors(
    viewer: &AgentApiClient,
    admin: &AgentApiClient,
    srv_state: &MockAgentServerState,
) {
    assert_eq!(viewer.get("/api/agents/t1/queue").status, 200);
    for ext_get in ["/api/agents/t2/queue", "/api/agents/t2/queue/1"] {
        assert_eq!(viewer.get(ext_get).status, 403, "viewer GET {ext_get}");
    }
    for (method, path, body) in [
        ("POST", "/api/agents/t1/queue", r#"{"mode":"queue","text":"hi","key":"vk-1"}"#),
        ("POST", "/api/agents/t1/queue/drain", "{}"),
        ("PATCH", "/api/agents/t1/queue/1", r#"{"text":"x"}"#),
        ("POST", "/api/agents/t1/queue/1/reorder", r#"{"before_id":null}"#),
        ("POST", "/api/agents/t1/queue/1/promote", "{}"),
        ("POST", "/api/agents/t1/queue/1/requeue", ""),
        ("DELETE", "/api/agents/t1/queue/1", ""),
        ("POST", "/api/agents/t1/events/sync", "{}"),
    ] {
        let hdr = if body.is_empty() { &viewer.hdr } else { &viewer.json_hdr };
        let deny = raw_method(viewer.port, method, path, hdr, body);
        assert_eq!(deny.status, 403, "viewer {method} {path}: {deny:?}");
        assert_eq!(deny.body["error"].as_str(), Some(super::auth_token::READONLY_MUTATION_ERROR));
    }
    assert_eq!(srv_state.mutation_count(), 0);
    assert_eq!(srv_state.external_reads(), 0);

    for (method, path, status) in [
        ("GET", "/api/agents/t1/queue/0", 400),
        ("GET", "/api/agents/t1/queue/abc", 400),
        ("GET", "/api/agents/t1/queue/", 404),
        ("POST", "/api/agents/t1/queue/1/cancel", 404),
    ] {
        assert_eq!(raw_method(admin.port, method, path, &admin.hdr, "").status, status);
    }
    for (method, path, hdr) in [
        ("DELETE", "/api/agents/t1/queue", &admin.hdr),
        ("POST", "/api/agents/t1/queue/1", &admin.json_hdr),
        ("GET", "/api/agents/t1/events/sync", &admin.hdr),
    ] {
        let mna = raw_method(admin.port, method, path, hdr, "");
        assert_eq!(mna.status, 405, "{method} {path}: {mna:?}");
        assert!(mna.head.to_ascii_lowercase().contains("\r\nallow:"), "{mna:?}");
    }
}

fn assert_agent_queue_http_crud_and_drain(
    admin: &AgentApiClient,
    srv_state: &MockAgentServerState,
) {
    let q1_body = r#"{"mode":"queue","text":"first step","key":"http-q-1"}"#;
    let q1 = admin.post("/api/agents/t2/queue", q1_body);
    assert_eq!(q1.status, 202, "{q1:?}");
    assert_eq!(q1.body["replayed"], false);
    assert_eq!(q1.body["dispatched"], false);
    let id1 = q1.body["item"]["id"].as_i64().expect("id1");
    assert_eq!(srv_state.mutation_count(), 0);

    let replay = admin.post("/api/agents/t2/queue", q1_body);
    assert_eq!(replay.status, 200, "{replay:?}");
    assert_eq!(replay.body["replayed"], true);
    assert_eq!(replay.body["item"]["id"], id1);
    assert_eq!(
        admin.post("/api/agents/t2/queue", r#"{"mode":"queue","text":"tampered","key":"http-q-1"}"#).status,
        409
    );

    let q2 = admin.post("/api/agents/t2/queue", r#"{"mode":"queue","text":"second step","key":"http-q-2"}"#);
    assert_eq!(q2.status, 202, "{q2:?}");
    let id2 = q2.body["item"]["id"].as_i64().expect("id2");

    let list = admin.get("/api/agents/t2/queue");
    assert_eq!(list.status, 200);
    assert_eq!(list.body["queued_count"], 2);
    let got1 = admin.get(&format!("/api/agents/t2/queue/{id1}"));
    assert_eq!(got1.status, 200);
    assert_eq!(got1.body["text"], "first step");

    let edited = admin.patch(&format!("/api/agents/t2/queue/{id1}"), r#"{"text":"first edited"}"#);
    assert_eq!(edited.status, 200);
    assert_eq!(edited.body["item"]["text"], "first edited");

    let reordered = admin.post(&format!("/api/agents/t2/queue/{id2}/reorder"), &format!(r#"{{"before_id":{id1}}}"#));
    assert_eq!(reordered.status, 200);
    assert_eq!(reordered.body["items"][0]["id"], id2);

    let cancelled = admin.delete(&format!("/api/agents/t2/queue/{id1}"));
    assert_eq!(cancelled.status, 200);
    assert_eq!(cancelled.body["item"]["status"], "cancelled");

    let drained = admin.post("/api/agents/t2/queue/drain", "");
    assert_eq!(drained.status, 200);
    assert_eq!(drained.body["drained"], true);
    assert_eq!(drained.body["item"]["id"], id2);
    assert_eq!(srv_state.mutation_count(), 1);

    let sync1 = admin.post("/api/agents/t2/events/sync", "");
    assert_eq!(sync1.status, 200, "{sync1:?}");
    let rec = sync1.body["received"].as_u64().expect("received");
    assert!(rec >= 1);
    assert_eq!(sync1.body["inserted"], rec);
    assert_eq!(sync1.body["deduplicated"], 0);
    let sync2 = admin.post("/api/agents/t2/events/sync", "{}");
    assert_eq!(sync2.status, 200);
    assert_eq!(sync2.body["inserted"], 0);
    assert_eq!(sync2.body["deduplicated"], rec);
}

fn assert_agent_queue_http_auto_replay_and_promote(
    admin: &AgentApiClient,
    srv_state: &MockAgentServerState,
) {
    use spawn_core::tui::{KeyChord, KeyChordSequence, TuiAction, TuiSnapshot};

    let snap: TuiSnapshot =
        serde_json::from_value(admin.get("/api/agents/t2/snapshot").body).expect("t2 snapshot");
    let auto_body = json!({
        "mode": "auto", "text": "auto with guard", "key": "http-auto-1",
        "expected_guard": snap.guard().to_string(),
    })
    .to_string();
    let sent = admin.post("/api/agents/t2/queue", &auto_body);
    assert_eq!(sent.status, 200, "{sent:?}");
    assert_eq!(sent.body["dispatched"], true);
    assert_eq!(sent.body["replayed"], false);
    assert_eq!(srv_state.mutation_count(), 2);

    assert_eq!(
        admin
            .post_action(
                "/api/agents/t2/action",
                &TuiAction::SendKeys {
                    keys: KeyChordSequence::single(KeyChord::parse("down").expect("down")),
                    expected_guard: Some(snap.guard()),
                },
            )
            .status,
        200
    );
    assert_eq!(srv_state.mutation_count(), 3);

    let stale_retry = admin.post("/api/agents/t2/queue", &auto_body);
    assert_eq!(stale_retry.status, 200, "replay bypasses stale guard: {stale_retry:?}");
    assert_eq!(stale_retry.body["replayed"], true);
    assert_eq!(srv_state.mutation_count(), 3);

    let q3 = admin.post("/api/agents/t2/queue", r#"{"mode":"queue","text":"promote me","key":"http-prom-1"}"#);
    assert_eq!(q3.status, 202);
    let id3 = q3.body["item"]["id"].as_i64().expect("id3");
    let promoted = admin.post(&format!("/api/agents/t2/queue/{id3}/promote"), "{}");
    assert_eq!(promoted.status, 200);
    assert_eq!(promoted.body["dispatched"], true);
    assert_eq!(srv_state.mutation_count(), 4);

    // Immutable replay after edit and promote.
    let q_orig = r#"{"mode":"queue","text":"orig http","key":"http-n1-1"}"#;
    let created = admin.post("/api/agents/t2/queue", q_orig);
    assert_eq!(created.status, 202);
    let id = created.body["item"]["id"].as_i64().expect("id");
    assert_eq!(admin.patch(&format!("/api/agents/t2/queue/{id}"), r#"{"text":"edited http"}"#).status, 200);
    let rep_edit = admin.post("/api/agents/t2/queue", q_orig);
    assert_eq!(rep_edit.status, 200);
    assert_eq!(rep_edit.body["replayed"], true);
    assert_eq!(rep_edit.body["item"]["text"], "edited http");
    assert_eq!(admin.post(&format!("/api/agents/t2/queue/{id}/promote"), "{}").status, 200);
    let rep_prom = admin.post("/api/agents/t2/queue", q_orig);
    assert_eq!(rep_prom.status, 200);
    assert_eq!(rep_prom.body["replayed"], true);
    assert_eq!(rep_prom.body["item"]["mode"], "steer");
    assert_eq!(rep_prom.body["item"]["status"], "delivered");
    assert_eq!(
        admin.post("/api/agents/t2/queue", r#"{"mode":"steer","text":"orig http","key":"http-n1-1"}"#).status,
        409
    );
}

fn assert_agent_queue_http_requeue(admin: &AgentApiClient, human: &Arc<super::ipc::RoleConnPool>) {
    use spawn_core::tui::TerminalAddress;

    let q_fail = admin.post("/api/agents/t2/queue", r#"{"mode":"queue","text":"recover me","key":"http-requeue-1"}"#);
    assert_eq!(q_fail.status, 202);
    let fail_id = q_fail.body["item"]["id"].as_i64().expect("fail id");
    let addr = TerminalAddress::parse("t2").expect("t2");
    super::agent_queue::with_pool(human, |s| {
        let claimed = s
            .agent_queue_claim_head(&addr)
            .map_err(super::agent_queue::queue_error_tuple)?
            .expect("claimed head");
        assert_eq!(claimed.id, fail_id);
        s.agent_queue_complete(&addr, fail_id, false, Some("failed"), Some("boom"))
            .map(|_| ())
            .map_err(super::agent_queue::queue_error_tuple)
    })
    .expect("mark item failed");

    let path = format!("/api/agents/t2/queue/{fail_id}/requeue");
    let req_res = admin.post(&path, "");
    assert_eq!(req_res.status, 200, "{req_res:?}");
    assert_eq!(req_res.body["item"]["status"], "queued");
    assert_eq!(req_res.body["item"]["error"], serde_json::Value::Null);
    assert_eq!(admin.post(&path, "").status, 409);
}

#[test]
fn agent_queue_http_lifecycle_replay_and_viewer_rbac() {
    let sock_dir = short_uds_sock_dir("agent-queue-http");
    let mock_sock = sock_dir.join("hc.sock");
    let (srv_handle, srv_state) = spawn_mock_agent_uds(&mock_sock);

    in_test_schema(|owner, store| {
        execution_starts(store);
        let master = "agent-queue-http-master";
        let (viewer_tok, _) = mint_test_viewer_pair(master);
        with_live_viewer_server_with_agent_socket(owner, master, Some(mock_sock.clone()), |port, pools| {
            let viewer = AgentApiClient::new(port, &viewer_tok);
            let admin = AgentApiClient::new(port, master);
            assert_agent_queue_http_viewer_rbac_and_errors(&viewer, &admin, &srv_state);
            assert_agent_queue_http_crud_and_drain(&admin, &srv_state);
            assert_agent_queue_http_auto_replay_and_promote(&admin, &srv_state);
            assert_agent_queue_http_requeue(&admin, pools.human.as_ref().expect("human pool"));
        });
    });

    stop_mock_agent_uds(&mock_sock);
    srv_handle.join().expect("mock agent srv join");
}
