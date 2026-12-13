// --- PR #460 R4 required wire tests (work order WI-2/WI-3) -------------

/// A ticket-POST wire server backed by the mock herdr UDS: the real
/// front-door relay plus the real `serve_requests` worker pool, with the
/// static bearer token `secret` and `agent_socket` pointing at the mock.
fn ticket_mock_server() -> (
    u16,
    PathBuf,
    UdsScratch,
    std::thread::JoinHandle<()>,
    Arc<MockAgentServerState>,
) {
    let sock_dir = short_uds_sock_dir("r4-ticket");
    let mock_sock = sock_dir.join("hc.sock");
    let (mock_handle, mock_state) = spawn_mock_agent_uds(&mock_sock);
    let server = BoundServer::bind("127.0.0.1:0").expect("listen ticket server");
    let port = server.address().port();
    let mut shared = test_shared(&server);
    shared.token = Some("secret".to_string());
    shared.agent_socket = Some(mock_sock.clone());
    let shared = Arc::new(shared);
    let (slots, streams) = (Arc::new(Slots::new(4)), Arc::new(Slots::new(4)));
    std::thread::spawn(move || {
        let _ = serve_requests(&server, &shared, &slots, &streams);
    });
    (port, mock_sock, sock_dir, mock_handle, mock_state)
}

/// Read one complete HTTP/1.1 response (head + `Content-Length` body)
/// from a buffered stream.
fn read_one_http_response(
    reader: &mut std::io::BufReader<std::net::TcpStream>,
) -> (u16, String, Vec<u8>) {
    use std::io::{BufRead, Read};
    let mut head = Vec::new();
    let mut line = Vec::new();
    let mut status = 0u16;
    let mut content_length = None;
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .expect("read response head line");
        assert!(n > 0, "EOF while reading response head");
        head.extend_from_slice(&line);
        if line.as_slice() == b"\r\n" || line.as_slice() == b"\n" {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        if status == 0 {
            status = text
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
        }
        if let Some(rest) = text.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().ok();
        }
    }
    let body_len = content_length.expect("response carries Content-Length");
    let mut body = vec![0u8; body_len];
    reader.read_exact(&mut body).expect("read response body");
    (status, String::from_utf8_lossy(&head).into_owned(), body)
}

/// Read until the peer closes, with a 200 ms socket read timeout so a
/// stalled peer is retried until `timeout`.
fn read_to_eof_within(client: &mut std::net::TcpStream, timeout: Duration) -> Vec<u8> {
    use std::io::Read;
    client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set read timeout");
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        assert!(
            Instant::now() < deadline,
            "read_to_eof timed out after {timeout:?}; {} bytes: {}",
            out.len(),
            String::from_utf8_lossy(&out[..out.len().min(400)])
        );
        match client.read(&mut buf) {
            Ok(0) => return out,
            Ok(read) => out.extend_from_slice(&buf[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => panic!("read to eof failed: {error}; {} bytes", out.len()),
        }
    }
}

/// Send one Content-Length ticket POST on a keep-alive connection and verify
/// the 200 no-store keep-alive contract, returning the minted ticket string.
fn post_keepalive_ticket(
    client: &mut std::io::BufReader<std::net::TcpStream>,
    port: u16,
    body: &[u8],
    label: &str,
) -> String {
    use std::io::Write as _;
    let head = format!(
        "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Origin: http://127.0.0.1:{port}\r\n\
         Authorization: Bearer secret\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    client
        .get_mut()
        .write_all(head.as_bytes())
        .unwrap_or_else(|e| panic!("write {label} head: {e}"));
    if !body.is_empty() {
        client
            .get_mut()
            .write_all(body)
            .unwrap_or_else(|e| panic!("write {label} body: {e}"));
    }
    let (status, resp_head, resp_body) = read_one_http_response(client);
    assert_eq!(status, 200, "{label} head: {resp_head} body: {resp_body:?}");
    let json: serde_json::Value = serde_json::from_slice(&resp_body).expect("ticket json");
    let ticket = json["ticket"].as_str().expect("ticket").to_owned();
    assert!(ticket.len() >= 16, "{label}: ticket too short: {ticket}");
    assert_eq!(json["mode"], "observe");
    assert_eq!(json["protocol"], "spawn-attach-ticket");
    let lower = resp_head.to_ascii_lowercase();
    assert!(lower.contains("cache-control: no-store"), "{resp_head}");
    assert!(!lower.contains("connection: close"), "{resp_head}");
    ticket
}

/// Assert the terminal-close wire contract (status line, literal
/// `Connection: close`, optional exact JSON body or substring, no close
/// sentinel leak, single HTTP/1.1 response).
fn assert_terminal_wire_error(
    bytes: &[u8],
    status_line: &str,
    exact_message: Option<&str>,
    contains_needle: Option<&str>,
    ctx: &str,
) {
    let text = String::from_utf8_lossy(bytes);
    assert!(
        text.starts_with(status_line),
        "{ctx}: unexpected wire start: {}",
        text.chars().take(300).collect::<String>()
    );
    let sep = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("{ctx}: no head/body separator: {text}"));
    let head_lower = String::from_utf8_lossy(&bytes[..sep]).to_ascii_lowercase();
    assert!(
        head_lower.contains("connection: close"),
        "{ctx}: missing literal close header: {head_lower}"
    );
    if let Some(msg) = exact_message {
        assert!(
            head_lower.contains("content-type: application/json; charset=utf-8"),
            "{ctx}: missing JSON content type: {head_lower}"
        );
        let expected_body =
            serde_json::to_vec(&json!({ "error": msg })).expect("encode expected JSON body");
        let body = &bytes[sep + 4..];
        assert_eq!(
            body,
            expected_body.as_slice(),
            "{ctx}: body mismatch: {}",
            String::from_utf8_lossy(body)
        );
        let parsed: serde_json::Value = serde_json::from_slice(body).expect("error body is JSON");
        assert_eq!(parsed["error"].as_str(), Some(msg));
    }
    if let Some(needle) = contains_needle {
        assert!(text.contains(needle), "{ctx}: missing {needle:?} in {text}");
    }
    assert!(!bytes.contains(&0u8), "{ctx}: close sentinel NUL leaked");
    assert!(
        !text.contains("spawn-close:"),
        "{ctx}: close sentinel marker leaked"
    );
    assert_eq!(
        text.matches("HTTP/1.1 ").count(),
        1,
        "{ctx}: pipelined/extra response reached the wire: {text}"
    );
}

/// Assert a client stream is severed (RST/EOF) with zero response bytes.
fn assert_peer_severed(stream: &mut std::net::TcpStream, label: &str) {
    use std::io::Read as _;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = [0u8; 64];
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => panic!("{label} received {n} bytes instead of reset: {:?}", &buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => {
                assert!(
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionAborted
                    ),
                    "{label} shed error: {e}"
                );
                return;
            }
        }
    }
    panic!("{label} was never severed");
}

/// Connect to `port`, write one `Content-Length: 0` POST to `path`, and
/// receive the relayed request + its [`super::transport::TransportAbort`].
fn recv_relayed_cl0(
    server: &BoundServer,
    port: u16,
    path: &str,
) -> (std::net::TcpStream, super::Request, super::transport::TransportAbort) {
    use std::io::Write as _;
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("connect {path}: {e}"));
    client
        .write_all(
            format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .expect("write cl0 post");
    let request = server.recv().expect("recv cl0 post");
    let abort = server
        .peers()
        .client(&request)
        .unwrap_or_else(|| panic!("{path}: missing relay peer"))
        .abort
        .clone();
    (client, request, abort)
}

/// Assert one response on `reader` is a Queue-class 503 with exact error body.
fn assert_busy_queue_503(
    reader: &mut std::io::BufReader<std::net::TcpStream>,
    label: &str,
) {
    let (status, head, body) = read_one_http_response(reader);
    assert_eq!(status, 503, "{label} status: {head}");
    let json: serde_json::Value = serde_json::from_slice(&body).expect("busy 503 json");
    assert_eq!(
        json["error"], "busy: too many requests at once",
        "{label} body: {body:?}"
    );
    assert!(
        !head.to_ascii_lowercase().contains("too many streams"),
        "{label}: Queue class must not carry a stream message: {head}"
    );
}

/// R5 required test (P1-6 contract tightening): three ticket POSTs using
/// Content-Length bodies only reuse ONE keep-alive TCP connection through the
/// front-door relay; each gets a distinct 200 no-store ticket.
#[test]
fn ticket_cl_only_bodies_reuse_one_keep_alive_connection_with_distinct_tickets() {
    let (port, mock_sock, _sock_dir, mock_handle, _mock_state) = ticket_mock_server();
    let mut client = std::io::BufReader::new(
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect ticket client"),
    );
    client
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("timeout");

    // 1: tiny `{}` (CL=2); 2: padded to exact 4096 cap; 3: bodyless CL=0.
    let ticket1 = post_keepalive_ticket(&mut client, port, b"{}", "req1");
    let mut body2 = br#"{"mode":"observe"}"#.to_vec();
    body2.extend(std::iter::repeat_n(b' ', 4096 - body2.len()));
    assert_eq!(body2.len(), 4096);
    let ticket2 = post_keepalive_ticket(&mut client, port, &body2, "req2");
    let ticket3 = post_keepalive_ticket(&mut client, port, b"", "req3");
    assert_ne!(ticket2, ticket1);
    assert_ne!(ticket3, ticket1);
    assert_ne!(ticket3, ticket2);

    drop(client);
    stop_mock_agent_uds(&mock_sock);
    let _ = mock_handle.join();
}

/// R5 required test (P1-6): a ticket POST carrying ANY `Transfer-Encoding`
/// header (plus a pipelined second request) is rejected fail-closed with a
/// terminal 411 Length Required and clean close.
#[test]
fn ticket_transfer_encoding_gets_terminal_411_and_closes_wire() {
    use std::io::Write as _;
    const TE_MESSAGE: &str =
        "ticket request does not accept Transfer-Encoding; send Content-Length";
    let (port, _past) = serving_past(Some("secret"), Slots::new(4), Slots::new(4));
    for round in 0..10u32 {
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port))
            .unwrap_or_else(|e| panic!("round {round}: connect: {e}"));
        let mut buf = format!(
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\
             Authorization: Bearer secret\r\nTransfer-Encoding: chunked\r\n\r\n2000\r\n"
        )
        .into_bytes();
        buf.extend_from_slice(&[b'x'; 8192]);
        buf.extend_from_slice(b"\r\n0\r\n\r\n");
        buf.extend_from_slice(
            format!(
                "GET /api/overview HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
                 Authorization: Bearer secret\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        );
        let _ = client.write_all(&buf);
        let bytes = read_to_eof_within(&mut client, Duration::from_secs(15));
        assert_terminal_wire_error(
            &bytes,
            "HTTP/1.1 411 Length Required",
            Some(TE_MESSAGE),
            None,
            &format!("round {round}"),
        );
    }
}

/// R6 P1-2: a ticket POST carrying `Connection: upgrade` is refused with a
/// terminal raw 400 BEFORE any body read, suppressing any pipelined request.
#[test]
fn ticket_r6_connection_upgrade_gets_terminal_400_and_closes_wire() {
    use std::io::Write as _;
    const UPGRADE_MESSAGE: &str = "ticket request does not accept Connection: upgrade";
    let (port, _past) = serving_past(Some("secret"), Slots::new(4), Slots::new(4));
    for round in 0..8u32 {
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port))
            .unwrap_or_else(|e| panic!("round {round}: connect: {e}"));
        let buf = format!(
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\
             Authorization: Bearer secret\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Content-Length: 0\r\n\r\n\
             GET /api/overview HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Authorization: Bearer secret\r\nConnection: close\r\n\r\n"
        );
        let _ = client.write_all(buf.as_bytes());
        let bytes = read_to_eof_within(&mut client, Duration::from_secs(15));
        assert_terminal_wire_error(
            &bytes,
            "HTTP/1.1 400 Bad Request",
            Some(UPGRADE_MESSAGE),
            None,
            &format!("round {round}"),
        );
    }
}

/// R5 P1-5: [`super::request_has_lazy_body`] mirrors tiny_http 0.12's reader
/// selection (`Request::new_request`) through the real front-door relay.
#[test]
fn request_has_lazy_body_mirrors_tiny_http_reader_selection() {
    use std::io::Write as _;
    let cases: &[(&str, &[u8], usize, bool)] = &[
        (
            "GET without a body",
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            0,
            false,
        ),
        (
            "POST Content-Length: 0",
            b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            0,
            false,
        ),
        (
            "POST Content-Length: 1 buffered Cursor",
            b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx",
            0,
            false,
        ),
        (
            "POST Content-Length: 1024 at the Cursor boundary",
            b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n",
            1024,
            false,
        ),
        (
            "POST Content-Length: 1025 uses the bounded EqualReader",
            b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1025\r\nConnection: close\r\n\r\n",
            1025,
            true,
        ),
        (
            "small Content-Length with Expect: 100-continue stays lazy",
            b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nExpect: 100-continue\r\nConnection: close\r\n\r\nx",
            0,
            true,
        ),
        (
            "any Transfer-Encoding selects the chunked decoder",
            b"POST /t HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n1\r\nx\r\n0\r\n\r\n",
            0,
            true,
        ),
        (
            "R6 Connection: upgrade selects the raw reader before Content-Length: 0",
            b"GET /t HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: websocket\r\nContent-Length: 0\r\n\r\n",
            0,
            true,
        ),
        (
            "R6 first Connection carrying an upgrade token with a small CL stays lazy",
            b"POST /t HTTP/1.1\r\nHost: x\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nContent-Length: 1\r\n\r\nx",
            0,
            true,
        ),
        (
            "R6 a non-upgrade Connection with a small buffered CL is not lazy",
            b"POST /t HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\nContent-Length: 1\r\n\r\nx",
            0,
            false,
        ),
    ];
    for &(label, base, pad, lazy) in cases {
        let mut raw = base.to_vec();
        raw.extend(std::iter::repeat_n(b'a', pad));
        let server = BoundServer::bind("127.0.0.1:0").expect("bind predicate server");
        let mut client =
            std::net::TcpStream::connect(server.address()).expect("connect predicate client");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        client.write_all(&raw).expect("write predicate request");
        let request = server
            .recv_timeout(Duration::from_secs(10))
            .expect("recv predicate request")
            .unwrap_or_else(|| panic!("{label}: relay forwarded no request"));
        assert_eq!(
            super::request_has_lazy_body(&request),
            lazy,
            "request_has_lazy_body mismatch for {label}"
        );
        let _ = request.respond(tiny_http::Response::from_string("ok"));
    }
}

/// R4 required test 4: a headers-only ticket POST declaring `Content-Length: 65536`
/// gets an immediate terminal 413 with literal `Connection: close` and no sentinel leak.
#[test]
fn ticket_declared_oversize_headers_only_gets_immediate_terminal_413() {
    use std::io::Write as _;
    let (port, _past) = serving_past(Some("secret"), Slots::new(4), Slots::new(4));
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let request = format!(
        "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\
         Authorization: Bearer secret\r\nContent-Length: 65536\r\n\r\n"
    );
    client
        .write_all(request.as_bytes())
        .expect("write headers-only oversize request");
    let bytes = read_to_eof_within(&mut client, Duration::from_secs(15));
    assert_terminal_wire_error(
        &bytes,
        "HTTP/1.1 413 Payload Too Large",
        None,
        Some("ticket request body is too large"),
        "oversize 413",
    );
}

/// R4 required test 5: [`super::BusyRefusals`] caps at [`super::MAX_BUSY_QUEUE`],
/// severs the 65th client without spawning a worker, drains all 64 with Queue 503,
/// and stays isolated from the 403 [`super::Refusals`] pool.
#[test]
fn busy_refusals_cap_shed_severs_drains_and_refusals_pool_is_isolated() {
    use std::io::Write as _;
    let server = BoundServer::bind("127.0.0.1:0").expect("listen busy test server");
    let port = server.address().port();
    let past = server.past_the_door().expect("tiny_http own address");
    let peers = server.peers();
    let mut busy = super::BusyRefusals::default();

    let mut clients: Vec<std::io::BufReader<std::net::TcpStream>> =
        Vec::with_capacity(super::MAX_BUSY_QUEUE);
    for i in 0..super::MAX_BUSY_QUEUE {
        let (client, request, abort) = recv_relayed_cl0(&server, port, &format!("/api/busy-probe-{i}"));
        let in_flight_guard = busy.in_flight.enter(abort.connection_id());
        busy.queue
            .state
            .lock()
            .unwrap()
            .waiting
            .push_back(super::BusyItem {
                guarded: super::GuardedRequest {
                    request,
                    _in_flight: in_flight_guard,
                },
                reply: super::BusyReply::Queue,
                abort,
            });
        clients.push(std::io::BufReader::new(client));
    }
    assert_eq!(busy.queue.state.lock().unwrap().waiting.len(), super::MAX_BUSY_QUEUE);
    assert_eq!(busy.started, 0, "direct queue fill starts no drain worker");

    let (mut shed, shed_request, shed_abort) = recv_relayed_cl0(&server, port, "/api/busy-shed");
    shed.set_read_timeout(Some(Duration::from_millis(200)))
        .expect("shed read timeout");
    busy.refuse(super::BusyRequest {
        request: shed_request,
        reply: super::BusyReply::Queue,
        abort: shed_abort,
    });
    assert_eq!(busy.queue.state.lock().unwrap().waiting.len(), super::MAX_BUSY_QUEUE);
    assert_eq!(busy.started, 0, "cap shed spawns no drain worker");
    assert_peer_severed(&mut shed, "cap-shed client");

    let drain_queue = Arc::clone(&busy.queue);
    let drain = std::thread::spawn(move || drain_queue.answer_all());
    for (i, reader) in clients.iter_mut().enumerate() {
        reader
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("drain read timeout");
        assert_busy_queue_503(reader, &format!("queued item {i}"));
    }
    {
        let mut state = busy.queue.state.lock().unwrap();
        state.closed = true;
        busy.queue.cond.notify_all();
    }
    drain.join().expect("busy answer_all drain thread joined");
    assert!(busy.queue.state.lock().unwrap().waiting.is_empty());
    assert_eq!(busy.started, 0);

    let mut past_client = std::net::TcpStream::connect(past).expect("connect past-door client");
    past_client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("past client timeout");
    past_client
        .write_all(b"GET /api/overview HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("write past-door request");
    let past_request = server.recv().expect("recv past-door request");
    assert!(peers.client(&past_request).is_none());
    super::Refusals::default().refuse(past_request);
    let past_text =
        String::from_utf8_lossy(&read_to_eof_within(&mut past_client, Duration::from_secs(10)))
            .into_owned();
    assert!(past_text.starts_with("HTTP/1.1 403"), "{past_text}");
    assert!(past_text.contains(NOT_THROUGH), "{past_text}");
    assert!(!past_text.contains("busy"), "{past_text}");
    assert!(busy.queue.state.lock().unwrap().waiting.is_empty());
    drop((clients, shed, past_client));
}

/// R8 P2-4: a refusal pipelined behind an in-flight request on the SAME front
/// connection sheds O(1) in <200 ms, while a fresh idle connection gets 503
/// promptly and drains its tracker count to 0.
#[test]
fn r8_busy_refusal_pipelined_in_flight_connection_sheds_fast_other_conn_gets_503() {
    use std::io::Write as _;
    let server = BoundServer::bind("127.0.0.1:0").expect("listen pipelined busy test server");
    let port = server.address().port();
    let peers = server.peers();
    let mut busy = super::BusyRefusals::default();

    let mut held_conn =
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect pipelined conn A");
    held_conn
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("held conn read timeout");
    held_conn
        .write_all(
            format!(
                "POST /api/r8-pipe-a1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n\
                 POST /api/r8-pipe-a2 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n"
            )
            .as_bytes(),
        )
        .expect("write pipelined A1+A2");

    let held_request = server.recv().expect("recv A1");
    let held_relay_id = peers.client(&held_request).expect("A1 peer").abort.connection_id();
    let pipelined_request = server.recv().expect("recv A2");
    let pipelined_peer = peers.client(&pipelined_request).expect("A2 peer");
    assert_eq!(pipelined_peer.abort.connection_id(), held_relay_id);

    let held_guard = busy.in_flight.enter(held_relay_id);
    assert_eq!(busy.in_flight.count(held_relay_id), 1);
    std::thread::sleep(Duration::from_millis(2100));

    let shed_start = Instant::now();
    busy.refuse(super::BusyRequest {
        request: pipelined_request,
        reply: super::BusyReply::Queue,
        abort: pipelined_peer.abort.clone(),
    });
    assert!(
        shed_start.elapsed() < Duration::from_millis(200),
        "pipelined shed took {:?}",
        shed_start.elapsed()
    );
    assert_eq!(busy.queue.state.lock().unwrap().waiting.len(), 0);
    assert_eq!(busy.started, 0);
    assert_eq!(busy.in_flight.count(held_relay_id), 1);
    assert_peer_severed(&mut held_conn, "conn A");

    let (fresh_stream, fresh_request, fresh_abort) =
        recv_relayed_cl0(&server, port, "/api/r8-pipe-b1");
    fresh_stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("fresh conn timeout");
    let mut fresh_conn = std::io::BufReader::new(fresh_stream);
    let fresh_relay_id = fresh_abort.connection_id();
    assert_ne!(fresh_relay_id, held_relay_id);

    let answer_start = Instant::now();
    let b1_guarded = super::GuardedRequest {
        request: fresh_request,
        _in_flight: busy.in_flight.enter(fresh_relay_id),
    };
    assert_eq!(busy.in_flight.count(fresh_relay_id), 1);
    busy.refuse_guarded(b1_guarded, super::BusyReply::Queue, fresh_abort);
    assert_eq!(busy.started, 1);

    assert_busy_queue_503(&mut fresh_conn, "B1");
    assert!(answer_start.elapsed() < Duration::from_secs(5));
    assert!(r10_wait_count(&busy.in_flight, fresh_relay_id, 0, Duration::from_secs(5)));
    assert!(busy.queue.state.lock().unwrap().waiting.is_empty());

    drop(held_guard);
    assert!(r10_wait_count(&busy.in_flight, held_relay_id, 0, Duration::from_secs(5)));

    let (c_conn, c_request, c_abort) = recv_relayed_cl0(&server, port, "/api/r8-pipe-c1");
    let c_id = c_abort.connection_id();
    let c_guarded = super::GuardedRequest {
        request: c_request,
        _in_flight: busy.in_flight.enter(c_id),
    };
    assert_eq!(busy.in_flight.count(c_id), 1);
    c_guarded.handle(|request| drop(request.into_writer()));
    assert_eq!(busy.in_flight.count(c_id), 0);

    drop(held_request.into_writer());
    drop((c_conn, held_conn, fresh_conn));
}

/// R9 P1-2: a lazy `Content-Length: 4096` request whose body never arrives
/// hands off to `"serve-shed"` in <150 ms and drains to 0 once the live bridge
/// severs.
#[test]
fn r9_busy_refusal_lazy_body_shed_reaper_returns_fast_and_drains() {
    const FAKE_CONN_ID: u64 = 9_001_001;
    let server = BoundServer::bind("127.0.0.1:0").expect("listen lazy-shed test server");
    let port = server.address().port();
    let mut busy = super::BusyRefusals::default();

    let (lazy_client, lazy_request, live_abort) =
        r10_lazy_request(&server, port, "/api/r9-lazy-shed");
    let fake_abort = super::transport::TransportAbort::test_unresponsive(FAKE_CONN_ID);
    let guarded = super::GuardedRequest {
        request: lazy_request,
        _in_flight: busy.in_flight.enter(FAKE_CONN_ID),
    };
    assert_eq!(busy.in_flight.count(FAKE_CONN_ID), 1);

    let watchdog = SeverWatchdog::spawn(live_abort.clone(), Duration::from_millis(500));
    let shed_start = Instant::now();
    busy.shed(guarded, &fake_abort, "r9-lazy-test");
    let shed_elapsed = shed_start.elapsed();
    watchdog.finish();
    assert!(
        shed_elapsed < Duration::from_millis(150),
        "lazy shed took {shed_elapsed:?}"
    );
    assert_eq!(busy.in_flight.count(FAKE_CONN_ID), 1);
    assert!(!busy.shed_reaper.threads.is_empty());

    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(busy.in_flight.count(FAKE_CONN_ID), 1);

    assert!(live_abort.abort_within(Duration::from_secs(5)));
    assert!(r10_wait_count(
        &busy.in_flight,
        FAKE_CONN_ID,
        0,
        Duration::from_secs(10)
    ));
    drop((lazy_client, busy));
}

/// R9 P2-3: `GuardedRequest::handle` keeps the in-flight guard alive through
/// the closure and releases it after the Request on both normal and panic paths.
#[test]
fn r9_guarded_request_handle_releases_guard_after_request_even_on_panic() {
    const ID_OK: u64 = 9_002_001;
    const ID_PANIC: u64 = 9_002_002;
    let server = BoundServer::bind("127.0.0.1:0").expect("listen handle-order test server");
    let port = server.address().port();
    let tracker = Arc::new(super::ConnectionInFlight::new());

    let (client_ok, request_ok, _) = recv_relayed_cl0(&server, port, "/api/r9-handle-ok");
    let guarded_ok = super::GuardedRequest {
        request: request_ok,
        _in_flight: tracker.enter(ID_OK),
    };
    assert_eq!(tracker.count(ID_OK), 1);
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran_inside = Arc::clone(&ran);
    guarded_ok.handle(|request| {
        assert_eq!(tracker.count(ID_OK), 1);
        drop(request.into_writer());
        ran_inside.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(tracker.count(ID_OK), 0);
    drop(client_ok);

    let (client_panic, request_panic, _) = recv_relayed_cl0(&server, port, "/api/r9-handle-panic");
    let guarded_panic = super::GuardedRequest {
        request: request_panic,
        _in_flight: tracker.enter(ID_PANIC),
    };
    assert_eq!(tracker.count(ID_PANIC), 1);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        guarded_panic.handle(|_request| {
            assert_eq!(tracker.count(ID_PANIC), 1);
            panic!("r9 drop-order tooth");
        });
    }));
    assert!(caught.is_err());
    assert_eq!(tracker.count(ID_PANIC), 0);
    drop(client_panic);
}
