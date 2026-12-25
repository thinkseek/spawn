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
    header[5..9].copy_from_slice(&(u32::try_from(payload.len()).unwrap()).to_le_bytes());
    let _ = stream.write_all(&header);
    let _ = stream.write_all(payload);
}

pub(super) struct MockAgentServerState {
    selected: std::sync::atomic::AtomicUsize,
    turn: std::sync::atomic::AtomicU64,
    pub(super) mutations: std::sync::atomic::AtomicUsize,
}

fn handle_mock_framed_attach(
    mut stream: std::os::unix::net::UnixStream,
    state: &MockAgentServerState,
) {
    use std::io::{Read as _, Write as _};
    if stream
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n")
        .is_err()
    {
        return;
    }
    let mut hdr = [0_u8; 9];
    if stream.read_exact(&mut hdr).is_err() {
        return;
    }
    let len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    let mut payload = vec![0_u8; len.min(64 * 1024)];
    if stream.read_exact(&mut payload).is_err() {
        return;
    }
    write_mock_herdr_frame(&mut stream, 0, 0, br#"{"jsonrpc":"2.0","id":1,"result":{"channel":1}}"#);
    let paint = if state.selected.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        "\x18\x1b[!p\x1b[?1049l\x1b[H\x1b[2JSelect action:\r\n  \x1b[0;7m1. Allow\x1b[0m\r\n  2. Deny\x1b(B\x1b[0m\x1b[2;3H\x1b[?25l\x1b[?9001l"
    } else {
        "\x18\x1b[!p\x1b[?1049l\x1b[H\x1b[2JSelect action:\r\n  1. Allow\r\n  \x1b[0;7m2. Deny\x1b[0m\x1b(B\x1b[0m\x1b[3;3H\x1b[?25l\x1b[?9001l"
    };
    write_mock_herdr_frame(&mut stream, 1, 0, paint.as_bytes());
    write_mock_herdr_frame(&mut stream, 1, 2, b"");
}

fn mock_agent_rpc_reply(req: &serde_json::Value, state: &MockAgentServerState) -> serde_json::Value {
    use std::sync::atomic::Ordering::SeqCst;
    let (method, params) = (req["method"].as_str().unwrap_or_default(), &req["params"]);
    let turn_now = state.turn.load(SeqCst);
    let ok = |result: serde_json::Value| json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
    match method {
        "terminal.list" => ok(json!({
            "terminals": [
                {"address": "t1", "name": "managed-worker",
                 "labels": {"spawn_owner": "loop-a", "spawn_terminal": "spawn-exec_1"},
                 "argv": ["claude"], "cwd": "/repo", "state": "live", "pid": 101,
                 "cols": 120, "rows": 40, "title": "claude", "turn": turn_now, "keep": false},
                {"address": "t2", "name": "human-pty", "labels": {},
                 "argv": ["python3", "menu.py"], "cwd": "/tmp", "state": "live", "pid": 202,
                 "cols": 120, "rows": 40, "title": "menu",
                 "status": {"state": "idle"}, "turn": turn_now, "keep": false}
            ],
            "hidden_finished": 0, "machines": []
        })),
        "terminal.get" => {
            let term = params["terminal"].as_str().unwrap_or_default();
            if term != "t1" && term != "t2" {
                return json!({"jsonrpc":"2.0","id":req["id"],"error":{"code":-32000,"message":format!("{term} not found"),"data":{"kind":"not_found"}}});
            }
            let labels = if term == "t1" { json!({"spawn_owner":"loop-a","spawn_terminal":"spawn-exec_1"}) } else { json!({}) };
            ok(json!({"address":term,"labels":labels,"state":"live","pid":101,"cols":120,"rows":40,"title":"menu","status":{"state":"idle"},"turn":turn_now}))
        }
        "terminal.read" => ok(json!({"text":"Select action:\n  1. Allow\n  2. Deny\n","complete":true,"how":"screen"})),
        "terminal.keys" => {
            state.mutations.fetch_add(1, SeqCst);
            if params["keys"].as_array().is_some_and(|ks| ks.iter().any(|k| k.as_str() == Some("down"))) {
                state.selected.store(1, SeqCst);
            }
            ok(json!({"status": "idle", "turn": state.turn.fetch_add(1, SeqCst) + 1}))
        }
        "terminal.send" => {
            state.mutations.fetch_add(1, SeqCst);
            ok(json!({"status": "working", "turn": state.turn.fetch_add(1, SeqCst) + 1, "started": true}))
        }
        "terminal.interrupt" => {
            state.mutations.fetch_add(1, SeqCst);
            ok(json!({"outcome": "stopped", "key": "esc"}))
        }
        "terminal.wait" => ok(json!({"terminal":params["terminal"],"ended":true,"reason":"status","status":"idle","turn":turn_now})),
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
    });
    let srv_state = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.is_empty() {
                continue;
            }
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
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
    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(sock) {
        let _ = s.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"__stop\",\"params\":{}}\n");
    }
}

#[test]
fn agent_http_rbac_snapshot_action_and_error_status_matrix() {
    use spawn_host::herdr_global::GlobalErrorKind;
    assert_eq!(super::agent_queue::agent_error_status(GlobalErrorKind::NotFound), 404);
    assert_eq!(super::agent_queue::agent_error_status(GlobalErrorKind::ForbiddenExternal), 403);
    assert_eq!(super::agent_queue::agent_error_status(GlobalErrorKind::InvalidParams), 400);

    let dir = short_uds_sock_dir("agent-http");
    let sock = dir.join("hc.sock");
    let (mock_h, state) = spawn_mock_agent_uds(&sock);
    let master = "agent-http-master";
    let (viewer, _) = mint_test_viewer_pair(master);
    let live = LiveQueuedServer::start(|shared| {
        shared.token = Some(master.into());
        shared.agent_socket = Some(sock.clone());
    });
    let admin_hdr = format!("Authorization: Bearer {master}\r\nContent-Type: application/json\r\n");
    let viewer_hdr = format!("Authorization: Bearer {viewer}\r\nContent-Type: application/json\r\n");

    let list_a = raw_method(live.port, "GET", "/api/agents", &admin_hdr, "");
    assert_eq!(list_a.status, 200);
    let snap = raw_method(live.port, "GET", "/api/agents/t1/snapshot", &admin_hdr, "");
    assert_eq!(snap.status, 200);
    assert_eq!(raw_method(live.port, "GET", "/api/agents/t2/snapshot", &viewer_hdr, "").status, 403);
    assert_eq!(
        raw_method(live.port, "POST", "/api/agents/t1/action", &viewer_hdr, r#"{"action":"interrupt"}"#).status,
        403
    );
    let act = raw_method(live.port, "POST", "/api/agents/t1/action", &admin_hdr, r#"{"action":"interrupt"}"#);
    assert_eq!(act.status, 200);
    assert_eq!(state.mutations.load(std::sync::atomic::Ordering::SeqCst), 1);

    drop(live);
    stop_mock_agent_uds(&sock);
    let _ = mock_h.join();
}

/// Minimal loopback mock of the node-gateway admin bridge: records the raw
/// request and answers every connection with a fixed HTTP status/body.
fn spawn_mock_gateway_admin_bridge(
    status: u16,
    reason: &'static str,
    body: &'static str,
) -> (u16, Arc<std::sync::Mutex<String>>, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write as _};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock gateway admin bridge");
    let port = listener.local_addr().expect("addr").port();
    let request_seen = Arc::new(std::sync::Mutex::new(String::new()));
    let seen = Arc::clone(&request_seen);
    let handle = std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let mut raw = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match sock.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    raw.extend_from_slice(&chunk[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        *seen.lock().expect("lock") = String::from_utf8_lossy(&raw).into_owned();
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = sock.write_all(head.as_bytes());
        let _ = sock.write_all(body.as_bytes());
        let _ = sock.flush();
    });
    (port, request_seen, handle)
}

/// Uninstalls the test server_error spool sink when the test ends, including
/// on an assertion panic.
struct BridgeSnapshotSinkGuard;

impl Drop for BridgeSnapshotSinkGuard {
    fn drop(&mut self) {
        spawn_core::server_error::uninstall();
    }
}

struct BridgePhase {
    answer: Answer,
    request: String,
    server: LiveQueuedServer,
    bridge: std::thread::JoinHandle<()>,
}

impl BridgePhase {
    fn finish(self) {
        drop(self.server);
        let _ = self.bridge.join();
    }
}

fn run_bridge_snapshot_phase(
    master: &str,
    sock: &std::path::Path,
    status: u16,
    reason: &'static str,
    body: &'static str,
) -> BridgePhase {
    let (bridge_port, seen, bridge) =
        spawn_mock_gateway_admin_bridge(status, reason, body);
    let client = super::attach::GatewayBridgeClient::from_config(
        crate::config::GatewayAdminBridgeConfig {
            url: format!("http://127.0.0.1:{bridge_port}"),
            token: crate::config::SecretString::new("serve-bridge-test-token"),
        },
    )
    .expect("bridge client");
    let server = LiveQueuedServer::start(|shared| {
        shared.token = Some(master.to_owned());
        shared.agent_socket = Some(sock.to_path_buf());
        shared.gateway_bridge = Some(client);
    });
    let headers = format!("Authorization: Bearer {master}\r\n");
    let answer = raw_method(
        server.port,
        "GET",
        "/api/agents/None/None/snapshot",
        &headers,
        "",
    );
    let request = seen.lock().expect("lock").clone();
    BridgePhase {
        answer,
        request,
        server,
        bridge,
    }
}

fn read_server_error_records(
    spool: &spawn_core::server_error::Spool,
) -> Vec<spawn_core::server_error::ServerErrorRecord> {
    match spool.read_records() {
        Ok(records) => records,
        // The spool file is created lazily on the first captured record;
        // its absence after a 404 is the expected no-record outcome.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("read server_error spool: {e}"),
    }
}

#[test]
fn unknown_node_snapshot_bridge_404_propagates_as_client_error() {
    let dir = short_uds_sock_dir("agent-bridge-unknown");
    let sock = dir.join("hc.sock");
    let (mock_h, _state) = spawn_mock_agent_uds(&sock);

    let spool = spawn_core::server_error::Spool::new(dir.join("server-errors.jsonl"));
    spawn_core::server_error::install(spool.clone());
    let _sink_guard = BridgeSnapshotSinkGuard;

    // Phase 1: gateway reports a node the gateway has never admitted -> 404.
    let not_found_body =
        r#"{"error":"node None is not a known node","kind":"not_found"}"#;
    let phase1 = run_bridge_snapshot_phase(
        "agent-bridge-unknown-master",
        &sock,
        404,
        "Not Found",
        not_found_body,
    );
    assert_eq!(
        phase1.answer.status, 404,
        "unknown node must surface as 404, not 503/500"
    );
    assert_eq!(phase1.answer.body["error"], "node None is not a known node");
    assert!(
        phase1
            .request
            .starts_with("GET /internal/v1/terminals/None/None/snapshot?"),
        "unexpected bridge request: {}",
        phase1.request
    );
    assert!(
        phase1
            .request
            .contains("Authorization: Bearer serve-bridge-test-token"),
        "bridge token missing: {}",
        phase1.request
    );
    spawn_core::server_error::flush_sink();
    let records = read_server_error_records(&spool);
    assert!(
        records.iter().all(|record| record.status >= 500),
        "404 snapshot must not create a server_error record: {records:?}"
    );
    assert!(
        !records
            .iter()
            .any(|record| record.summary.contains("not a known node")),
        "client-error summary leaked into the server_error spool: {records:?}"
    );
    phase1.finish();

    // Phase 2: a known but disconnected node keeps the existing 503 behavior,
    // and 5xx responses are still captured (positive control for the sink).
    let unavailable_body =
        r#"{"error":"node None is not connected to terminal bridge","kind":"unavailable"}"#;
    let phase2 = run_bridge_snapshot_phase(
        "agent-bridge-unknown-master",
        &sock,
        503,
        "Service Unavailable",
        unavailable_body,
    );
    assert_eq!(
        phase2.answer.status, 503,
        "known-disconnected must remain 503"
    );
    assert_eq!(
        phase2.answer.body["error"],
        "node None is not connected to terminal bridge"
    );
    assert!(phase2.request.contains("/snapshot?"));
    spawn_core::server_error::flush_sink();
    let records = read_server_error_records(&spool);
    assert!(
        records.iter().any(|record| {
            record.status == 503
                && record.route == "/api/agents/None/None/snapshot"
                && record
                    .summary
                    .contains("not connected to terminal bridge")
        }),
        "503 snapshot must still be recorded as a server_error: {records:?}"
    );
    phase2.finish();

    stop_mock_agent_uds(&sock);
    let _ = mock_h.join();
}
