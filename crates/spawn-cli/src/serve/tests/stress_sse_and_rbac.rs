fn read_tcp_until(client: &mut std::net::TcpStream, needle: &str) -> String {
    use std::io::Read;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    let mut buf = [0u8; 4096];
    while !seen.contains(needle) {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for {needle:?}: {seen}");
        client.set_read_timeout(Some(rem)).expect("timeout");
        let n = client.read(&mut buf).expect("read stream");
        assert!(n > 0, "EOF before {needle:?}: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    seen
}

pub(super) fn raw_method(
    port: u16,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> Answer {
    let len_hdr = if body.is_empty() {
        String::new()
    } else {
        format!("Content-Length: {}\r\n", body.len())
    };
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}{len_hdr}Connection: close\r\n\r\n{body}"
    );
    parse_http_answer(&send_raw_http_text(port, &raw, Some(Duration::from_secs(10))))
}

pub(super) fn with_live_viewer_server_with_agent_socket(
    owner: &str,
    master: &str,
    agent_socket: Option<PathBuf>,
    body: impl FnOnce(u16, &Arc<super::ipc::ServePools>),
) {
    let config = super::ipc::PoolConfig {
        reads: 2,
        writes: 1,
        node: 1,
        events: 2,
        wait_timeout: Duration::from_millis(500),
    };
    let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
        .expect("pools")
        .expect("configured");
    let live = LiveQueuedServer::start(|shared| {
        shared.token = Some(master.to_string());
        shared.pools = Ok(Some(Arc::clone(&pools)));
        shared.agent_socket = agent_socket;
    });
    body(live.port, &pools);
}

#[test]
fn viewer_token_rbac_and_sse_concurrency_under_reads_one() {
    let master = "rbac-test-master-secret";
    let (viewer, expired) = mint_test_viewer_pair(master);
    let viewer_hdr = format!("Authorization: Bearer {viewer}\r\nContent-Type: application/json\r\n");

    // Viewer blocked with 403 on mutations; expired token rejected with 401.
    let mut_ans = post(Some(master), "", None, "/api/master/message", &format!("Host: 127.0.0.1:PORT\r\n{viewer_hdr}"), r#"{"text":"hi","key":"k1"}"#);
    assert_eq!(mut_ans.status, 403);
    assert_eq!(mut_ans.body["error"], super::auth_token::READONLY_MUTATION_ERROR);
    let exp_ans = exchange(
        Some(master),
        "",
        None,
        &format!("GET /api/overview HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer {expired}\r\nConnection: close\r\n\r\n"),
    );
    assert_eq!(exp_ans.status, 401);

    // Live DB-backed SSE + HTTP reads succeed concurrently under reads=1 and viewer token.
    in_test_schema(|owner, store| {
        execution_starts(store);
        let config = super::ipc::PoolConfig {
            reads: 1,
            writes: 1,
            node: 1,
            events: 2,
            wait_timeout: Duration::from_millis(400),
        };
        let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
            .unwrap()
            .unwrap();
        let live = LiveQueuedServer::start(|shared| {
            shared.token = Some(master.into());
            shared.pools = Ok(Some(Arc::clone(&pools)));
        });
        let v_auth = format!("Authorization: Bearer {viewer}\r\n");
        let mut sse = open_sse(live.port, "/api/stream", &v_auth);
        assert_eq!(raw_method(live.port, "GET", "/api/overview", &v_auth, "").status, 200);
        assert_eq!(raw_method(live.port, "HEAD", "/api/overview", &v_auth, "").status, 200);
        assert_eq!(
            raw_method(live.port, "POST", "/api/master/message", &viewer_hdr, r#"{"text":"no","key":"k"}"#).status,
            403
        );
        let id = append_message_event(
            store,
            "agent_sse_test",
            "session_sse_test",
            spawn_core::event::Source::Bridge,
            "sse-live-1",
        );
        let frame = read_tcp_until(&mut sse, &format!("id: {id}\n"));
        assert!(frame.contains("session_sse_test"));
        drop(sse);
        assert!(wait_until(Duration::from_secs(5), Duration::from_millis(25), || {
            pools.events.stats().0 == 0
        }));
    });
}
