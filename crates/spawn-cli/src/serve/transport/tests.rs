//! Consolidated black-box contract matrix for the front-door HTTP/WS transport relay.

#![cfg(test)]

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use tiny_http::Response;

use super::{
    Ask, BoundServer, BridgeHandle, BridgeLink, Client, ClientDirection, ClientFraming, Clocks,
    Closing, Connection, DOWNSTREAM_STALL_TIMEOUT, Door, FrameError, Gate, HeaderBodyMode,
    IDLE_KEEPALIVE_TIMEOUT, MAX_ABORT_DEADLINES, MAX_RELAY_CONNECTIONS, MAX_RELAY_CONTENT_LENGTH,
    MAX_RELAY_HEADER_BYTES, MAX_RELAY_PER_PEER, NEXT_ABORT_TOKEN, Open, PeerTable, Pending, Relay,
    RequestLineInfo, RequestLineProtocol, ResponseState, SCRATCH, SentinelFilter, Step,
    StreamDeadline, TransportAbort, UPGRADE_PREP_TIMEOUT, UpgradeGrantFilter, UpgradeRefused,
    admit_within_caps, closing_deadline_passed, mint_close_sentinel, parse_header_routing,
    tiny_http_connection_closes,
};

fn door() -> BoundServer {
    BoundServer::bind("127.0.0.1:0").expect("listen")
}

fn connect(server: &BoundServer) -> TcpStream {
    let client = TcpStream::connect(server.address()).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    client
}

fn eventually(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "not within 5 s: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn clients(server: &BoundServer) -> usize {
    server.peers.clients.lock().expect("lock").len()
}

fn read_out(client: &mut TcpStream) -> (Vec<u8>, bool) {
    let mut seen = Vec::new();
    let clean = client.read_to_end(&mut seen).is_ok();
    (seen, clean)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn tcp_pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (b, _) = l.accept().unwrap();
    (a, b)
}

fn relayed(deadline: StreamDeadline, queued: &[u8]) -> (Open, TcpStream, TcpStream) {
    let (client, page) = tcp_pair();
    let (bridge_end, backend) = tcp_pair();
    for s in [&client, &bridge_end] {
        s.set_nonblocking(true).unwrap();
    }
    page.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let bridge_eof = Arc::new(AtomicBool::new(false));
    let bridge = Arc::new(BridgeHandle::new(bridge_end, Arc::clone(&bridge_eof)));
    let key = bridge.stream().local_addr().unwrap();
    let gate = Arc::new(Gate::with_bridge(Arc::downgrade(&bridge), bridge_eof));
    let mut down = Pending::default();
    down.keep(queued);
    let open = Open {
        client,
        key,
        bridge,
        gate,
        bridge_link: BridgeLink::Connected,
        up: Pending::default(),
        down,
        client_dir: ClientDirection::Open,
        deadline,
        request_read_deadline: None,
        request_read_timeout: super::REQUEST_READ_TIMEOUT,
        response_probe: Some(Vec::new()),
        abort_deadlines: Vec::new(),
        framing: ClientFraming::Passthrough,
        bridge_used: false,
        pending_reject: None,
        bridge_will_close: false,
        down_stall_deadline: None,
        response_state: ResponseState::Pending,
        idle_deadline: None,
    };
    (open, page, backend)
}

fn relay_of(open: Open) -> Relay {
    let (wake, woken) = UnixStream::pair().unwrap();
    for end in [&wake, &woken] {
        end.set_nonblocking(true).unwrap();
    }
    Relay {
        listener: None,
        backend: open.key,
        sources: None,
        woken,
        door: Arc::new(Door {
            wake,
            asks: Mutex::new(Vec::new()),
            halt: OnceLock::new(),
            until: OnceLock::new(),
        }),
        peers: Arc::new(PeerTable::new()),
        connections: HashMap::from([(0, Connection::Open(open))]),
        next: 1,
        scratch: vec![0; SCRATCH].into_boxed_slice(),
        accept_after: None,
        said_paused: false,
        stopping: None,
    }
}

fn drain_asks(relay: &mut Relay) {
    while matches!((&relay.woken).read(&mut relay.scratch), Ok(read) if read > 0) {}
    let asks = std::mem::take(&mut *relay.door.asks.lock().unwrap());
    for (id, ask) in asks {
        relay.asked(id, ask, Instant::now());
    }
}

fn upgrade_wire_block(nonce: &str, with_protocol: bool) -> Vec<u8> {
    let mut block = Vec::new();
    block.extend_from_slice(
        b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\
          Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n",
    );
    if with_protocol {
        block.extend_from_slice(b"Sec-WebSocket-Protocol: spawn-terminal.v1\r\n");
    }
    block.extend_from_slice(b"X-Spawn-Upgrade-Grant: ");
    block.extend_from_slice(nonce.as_bytes());
    block.extend_from_slice(b"\r\n\r\n");
    block
}

#[test]
fn door_peer_identity_passthrough_concurrency_and_drop() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"GET /who HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let request = server.recv().unwrap();
    let bridge = *request.remote_addr().unwrap();
    let known = server.peers().client(&request).unwrap();
    assert_eq!(known.peer, client.local_addr().unwrap());
    assert_ne!(bridge, known.peer);
    assert!(bridge.ip().is_loopback());
    if cfg!(target_os = "linux") {
        assert_ne!(bridge.ip(), std::net::IpAddr::from([127, 0, 0, 1]));
    }
    request.respond(Response::from_string("it is you")).unwrap();
    let (answer, clean) = read_out(&mut client);
    assert!(clean);
    let text = String::from_utf8_lossy(&answer);
    assert!(text.starts_with("HTTP/1.1 200") && text.ends_with("it is you"));
    assert!(known.abort.severed());
    eventually("entry removed", || clients(&server) == 0);

    assert!(
        server
            .recv_timeout(Duration::from_millis(1))
            .unwrap()
            .is_none()
    );
    let mut direct = TcpStream::connect(server.past_the_door().unwrap()).unwrap();
    direct
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let direct_req = server.recv().unwrap();
    assert!(server.peers().client(&direct_req).is_none());
    let _ = direct_req.respond(Response::from_string("direct"));

    let body: Vec<u8> = (0usize..128 * 1024)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let mut echo_cli = connect(&server);
    let body_tx = body.clone();
    let sender = std::thread::spawn(move || {
        write!(
            echo_cli,
            "POST /echo HTTP/1.0\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            body_tx.len()
        )
        .unwrap();
        echo_cli.write_all(&body_tx).unwrap();
        read_out(&mut echo_cli)
    });
    let mut req = server.recv().unwrap();
    let mut got = Vec::new();
    req.as_reader().read_to_end(&mut got).unwrap();
    req.respond(Response::from_data(got)).unwrap();
    let (resp, ok) = sender.join().unwrap();
    assert!(ok);
    let sep = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert_eq!(&resp[sep..], body.as_slice());

    let addr = server.address();
    drop(server);
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match TcpListener::bind(addr) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("rebind failed: {e}"),
        }
    }
}

#[test]
fn upgrade_grant_and_sentinel_filters_and_refusals() {
    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    for with_proto in [false, true] {
        let block = upgrade_wire_block(NONCE, with_proto);
        for chunk in [1usize, 3, 7, block.len()] {
            let mut filter = UpgradeGrantFilter::new(NONCE);
            let mut out = Vec::new();
            for part in block.chunks(chunk) {
                out.extend_from_slice(&filter.feed(part));
            }
            assert!(filter.complete());
            assert!(contains_bytes(&out, b"Sec-WebSocket-Accept: "));
            assert!(!contains_bytes(&out, b"X-Spawn-Upgrade-Grant"));
            assert!(!contains_bytes(&out, NONCE.as_bytes()));
            assert!(out.ends_with(b"\r\n\r\n"));
            assert_eq!(filter.feed(b"tail"), b"tail");
        }
    }

    let mut combined = upgrade_wire_block("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", false);
    combined.extend_from_slice(format!("X-Spawn-Upgrade-Grant: {NONCE}\r\n\r\n").as_bytes());
    let mut filter = UpgradeGrantFilter::new(NONCE);
    let mut out = Vec::new();
    for c in combined.chunks(3) {
        out.extend_from_slice(&filter.feed(c));
    }
    assert!(filter.complete());
    assert!(contains_bytes(&out, b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert!(!contains_bytes(&out, NONCE.as_bytes()));

    let sentinel = mint_close_sentinel();
    let mut sf = SentinelFilter::new(&sentinel);
    let mut stream = b"HTTP/1.1 200 OK\r\n\r\nhello".to_vec();
    stream.extend_from_slice(sentinel.as_bytes());
    let mut emitted = Vec::new();
    for c in stream.chunks(5) {
        emitted.extend_from_slice(&sf.feed(c));
    }
    assert!(sf.complete());
    assert_eq!(emitted, b"HTTP/1.1 200 OK\r\n\r\nhello");

    for kind in [UpgradeRefused::Severed, UpgradeRefused::Draining] {
        assert_eq!(
            Client::test_refusing_upgrade(kind)
                .abort
                .begin_upgrade()
                .unwrap_err(),
            kind
        );
    }
}

#[test]
fn abort_deadlines_cap_and_closing_verdict_matrix() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let abort = TransportAbort {
        connection: 0,
        gate: Arc::clone(&gate),
        door: Arc::clone(&relay.door),
    };
    let d1 = Instant::now() + Duration::from_secs(30);
    let d2 = Instant::now() + Duration::from_mins(1);
    let g1 = abort.arm_abort_at(d1);
    let g2 = abort.arm_abort_at(d2);
    assert!(g2.token > g1.token && NEXT_ABORT_TOKEN.load(Ordering::Relaxed) > g2.token);
    drain_asks(&mut relay);
    if let Some(Connection::Open(o)) = relay.connections.get(&0) {
        assert_eq!(o.earliest_abort_at(), Some(d1));
    } else {
        panic!("expected Open");
    }
    drop(g1);
    drain_asks(&mut relay);
    if let Some(Connection::Open(o)) = relay.connections.get(&0) {
        assert_eq!(o.abort_deadlines, vec![(g2.token, d2)]);
    }
    drop(g2);
    drain_asks(&mut relay);

    let base = Instant::now();
    for token in 1000..(1000 + MAX_ABORT_DEADLINES as u64 + 2) {
        let until = base + Duration::from_secs((token - 1000) + 1);
        relay.asked(0, Ask::AbortAt { token, until }, base);
    }
    if let Some(Connection::Open(o)) = relay.connections.get(&0) {
        assert_eq!(o.abort_deadlines.len(), MAX_ABORT_DEADLINES);
        assert_eq!(o.earliest_abort_at(), Some(base + Duration::from_secs(1)));
    }

    let now = Instant::now();
    let past = now.checked_sub(Duration::from_secs(1)).unwrap();
    for (sd, dl, expected) in [
        (
            StreamDeadline::Unbounded,
            now + Duration::from_secs(30),
            false,
        ),
        (StreamDeadline::Unbounded, past, true),
        (
            StreamDeadline::Monotonic { closes_at: past },
            now + Duration::from_secs(30),
            true,
        ),
    ] {
        let (open, _, _) = relayed(sd, b"");
        let closing = Closing {
            open,
            filter: SentinelFilter::new(&mint_close_sentinel()),
            deadline: dl,
        };
        assert_eq!(closing_deadline_passed(&closing), expected);
    }

    let server = door();
    let mut cli = connect(&server);
    cli.write_all(b"GET /x HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let req = server.recv().unwrap();
    let real_abort = server.peers().client(&req).unwrap().abort;
    // `test_unresponsive_with_bridge` uses an inert `Door`/`Gate` whose
    // severity wait is expected to time out. Bound the wait to 500 ms so this
    // exercises the same timeout path without spending ASK_WAIT (5 s).
    real_abort
        .test_unresponsive_with_bridge(42)
        .abort_within(Duration::from_millis(500));
    let _gated = TransportAbort::test_with_gate(43, Arc::new(Gate::new()));
    let _ = req.respond(Response::from_string("ok"));
}

#[test]
fn framing_state_machine_and_request_line_contract_matrix() {
    assert!(
        FrameError::HeaderTooLarge
            .raw_response()
            .starts_with(b"HTTP/1.1 431")
    );
    let big = vec![b'X'; MAX_RELAY_HEADER_BYTES + 1];
    let (mut f, mut out, mut tripped) = (ClientFraming::new(), Vec::new(), false);
    for c in big.chunks(17) {
        if matches!(f.feed(c, &mut out), Err(FrameError::HeaderTooLarge)) {
            tripped = true;
            break;
        }
    }
    assert!(tripped && out.is_empty());

    assert!(
        FrameError::BadRequest
            .raw_response()
            .starts_with(b"HTTP/1.1 400")
    );
    for bad in [
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n".as_slice(),
        b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-Trailer: 1\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost : x\r\n\r\n",
        b"GET / HTTP/1.1\r\nX-Bad: a\x00b\r\n\r\n",
    ] {
        let mut f = ClientFraming::new();
        assert!(
            matches!(f.feed(bad, &mut Vec::new()), Err(FrameError::BadRequest)),
            "expected 400 for {bad:?}"
        );
    }

    let equal_cl =
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
    let (mut f, mut out) = (ClientFraming::new(), Vec::new());
    f.feed(equal_cl, &mut out).unwrap();
    assert_eq!(out, equal_cl);

    let post413 = FrameError::ContentTooLarge { is_head: false }.raw_response();
    let head413 = FrameError::ContentTooLarge { is_head: true }.raw_response();
    assert!(
        post413.starts_with(b"HTTP/1.1 413")
            && post413.ends_with(b"{\"error\":\"request content length too large\"}")
    );
    assert!(head413.starts_with(b"HTTP/1.1 413") && head413.ends_with(b"\r\n\r\n"));
    let over_cl = format!(
        "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
        MAX_RELAY_CONTENT_LENGTH + 1
    );
    assert!(matches!(
        ClientFraming::new().feed(over_cl.as_bytes(), &mut Vec::new()),
        Err(FrameError::ContentTooLarge { is_head: false })
    ));

    for (is_10, hdr, expected) in [
        (false, None, false),
        (false, Some(&b"close"[..]), true),
        (false, Some(b"upgrade"), true),
        (true, None, true),
        (true, Some(b"keep-alive"), false),
    ] {
        assert_eq!(tiny_http_connection_closes(is_10, hdr), expected);
    }

    let routed = parse_header_routing(b"GET / HTTP/1.1\r\nConnection: Upgrade").unwrap();
    assert_eq!(
        (routed.body, routed.connection_close),
        (HeaderBodyMode::Upgrade, true)
    );
}

#[test]
fn chunked_dechunking_and_request_line_version_contract() {
    let chunked = b"POST /a HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\nGET /b HTTP/1.1\r\nHost: x\r\n\r\n";
    let (mut f, mut out) = (ClientFraming::new(), Vec::new());
    for c in chunked.chunks(7) {
        f.feed(c, &mut out).unwrap();
    }
    assert_eq!(
        out,
        b"POST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhelloGET /b HTTP/1.1\r\nHost: x\r\n\r\n"
    );

    for (line, is_head, is_10, protocol) in [
        (
            &b"GET / HTTP/1.1"[..],
            false,
            false,
            RequestLineProtocol::OtherSupported,
        ),
        (
            b"HEAD /x HTTP/1.1",
            true,
            false,
            RequestLineProtocol::OtherSupported,
        ),
        (
            b"\tHEAD /x HTTP/1.0",
            true,
            true,
            RequestLineProtocol::Http10,
        ),
        (
            b"GET / HTTP/1.9",
            false,
            false,
            RequestLineProtocol::VersionUnsupported,
        ),
        (
            b"GET / HTTP/2.0",
            false,
            false,
            RequestLineProtocol::VersionUnsupported,
        ),
        (
            b"GET / HTTP/3.0",
            false,
            false,
            RequestLineProtocol::VersionUnsupported,
        ),
        (b"GET /", false, false, RequestLineProtocol::Rejected),
    ] {
        let info = RequestLineInfo::parse(line);
        assert_eq!(
            (
                info.is_head,
                info.protocol == RequestLineProtocol::Http10,
                info.protocol,
            ),
            (is_head, is_10, protocol)
        );
    }
    for version in [b"HTTP/2.0".as_slice(), b"HTTP/3.0", b"HTTP/1.9"] {
        let mut wire = b"GET / ".to_vec();
        wire.extend_from_slice(version);
        wire.extend_from_slice(b"\r\nHost: x");
        assert!(matches!(
            parse_header_routing(&wire),
            Err(FrameError::VersionNotSupported)
        ));
    }
    assert!(matches!(
        parse_header_routing(b"GET / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip"),
        Err(FrameError::BadRequest)
    ));
}

#[test]
fn framing_real_socket_refusals_leave_door_healthy() {
    let server = door();
    for (wire, expected_prefix) in [
        (
            format!(
                "POST /big HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
                MAX_RELAY_CONTENT_LENGTH + 1
            )
            .into_bytes(),
            "HTTP/1.1 413",
        ),
        (
            b"POST /dup HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n"
                .to_vec(),
            "HTTP/1.1 400",
        ),
        (
            b"GET / HTTP/2.0\r\nHost: x\r\n\r\n".to_vec(),
            "HTTP/1.1 505",
        ),
        (vec![b'X'; MAX_RELAY_HEADER_BYTES + 64], "HTTP/1.1 431"),
    ] {
        let mut c = connect(&server);
        let _ = c.write_all(&wire);
        let (resp, clean) = read_out(&mut c);
        let text = String::from_utf8_lossy(&resp);
        assert!(clean && text.starts_with(expected_prefix), "got: {text:?}");
    }
    assert!(
        server
            .recv_timeout(Duration::from_millis(50))
            .unwrap()
            .is_none(),
        "rejected HTTP/2.0 request must never reach tiny_http"
    );

    let mut ok_cli = connect(&server);
    ok_cli
        .write_all(b"GET /ok HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let req = server.recv().unwrap();
    assert_eq!(req.url(), "/ok");
    req.respond(Response::from_string("healthy")).unwrap();
    let (resp, clean) = read_out(&mut ok_cli);
    assert!(clean && String::from_utf8_lossy(&resp).ends_with("healthy"));

    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (tx, _rx) = mpsc::channel::<Result<(), ()>>();
    relay.asked(
        0,
        Ask::BeginTerminalClose {
            sentinel: mint_close_sentinel(),
            deadline: Instant::now() + Duration::from_millis(20),
            ack: tx,
        },
        Instant::now(),
    );
    std::thread::sleep(Duration::from_millis(35));
    relay.expire(Instant::now());
    let (seen, _) = read_out(&mut page);
    assert!(seen.is_empty());
}

#[test]
fn chunked_request_cannot_smuggle_second_request() {
    let server = door();
    let mut client = connect(&server);
    let filler = b"012345678901234567890123456789";
    assert_eq!(filler.len(), 0x1e);
    let mut wire = b"GET / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    wire.extend_from_slice(b"1e;GET /index.html HTTP/1.1\r\n");
    wire.extend_from_slice(filler);
    wire.extend_from_slice(b"\r\n0\r\n\r\n");
    let mut sent = 0;
    while sent < wire.len() {
        match client.write(&wire[sent..]) {
            Ok(n) => sent += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => panic!("write: {e}"),
        }
    }
    let mut request = server.recv().unwrap();
    assert_eq!(request.url(), "/");
    assert_eq!(request.method().as_str(), "GET");
    let mut body = Vec::new();
    request.as_reader().read_to_end(&mut body).unwrap();
    assert_eq!(body, filler.as_slice());
    request.respond(Response::from_string("only-one")).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut response = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match client.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => panic!("read: {e}"),
        }
    }
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.starts_with("HTTP/1.1 200") && text.ends_with("only-one"),
        "got: {text:?}"
    );
    assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "got: {text:?}");
    assert!(
        !text.contains("/index.html"),
        "smuggled path leaked: {text:?}"
    );
    assert!(
        server
            .recv_timeout(Duration::from_millis(100))
            .unwrap()
            .is_none(),
        "smuggled second request reached tiny_http"
    );
}

#[test]
fn chunked_oversized_or_malformed_body_is_rejected_locally() {
    let server = door();
    for (wire, expected_prefix) in [
        (
            format!(
                "POST /big HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\nx",
                MAX_RELAY_CONTENT_LENGTH + 1
            )
            .into_bytes(),
            "HTTP/1.1 413",
        ),
        (
            b"POST /bad HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n".to_vec(),
            "HTTP/1.1 400",
        ),
    ] {
        let mut c = connect(&server);
        let _ = c.write_all(&wire);
        let (resp, _) = read_out(&mut c);
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with(expected_prefix), "got: {text:?}");
    }
    assert!(
        server
            .recv_timeout(Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
}

#[test]
fn request_read_deadline_arms_for_partial_requests_and_closes_both_sockets() {
    let base = Instant::now();
    let mut scratch = vec![0u8; SCRATCH];
    let mut clock = || Clocks {
        monotonic: base,
        wall_ms: None,
    };

    let (mut partial, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    partial.framing = ClientFraming::new();
    partial.request_read_timeout = Duration::from_millis(50);
    page.write_all(b"GET / HTTP/1.1\r\nHost:").unwrap();
    assert!(matches!(
        partial.turn(true, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert!(matches!(
        partial.framing,
        ClientFraming::Headers { ref buf } if !buf.is_empty()
    ));
    assert_eq!(
        partial.request_read_deadline,
        Some(base + Duration::from_millis(50))
    );

    for (wire, expected_deadline) in [
        (&b"GET /ok HTTP/1.1\r\nHost: x\r\n\r\n"[..], None),
        (
            &b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"[..],
            Some(base + UPGRADE_PREP_TIMEOUT),
        ),
    ] {
        let (mut open, mut peer, _backend) = relayed(StreamDeadline::Unbounded, b"");
        open.framing = ClientFraming::new();
        open.request_read_timeout = Duration::from_millis(50);
        peer.write_all(wire).unwrap();
        assert!(matches!(
            open.turn(true, false, &mut scratch, &mut clock),
            Step::Keep
        ));
        assert_eq!(open.request_read_deadline, expected_deadline);
    }

    let (mut open, mut page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::new();
    open.request_read_timeout = Duration::from_millis(50);
    let gate = Arc::clone(&open.gate);
    page.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n")
        .unwrap();
    assert!(matches!(
        open.turn(true, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert!(matches!(
        open.framing,
        ClientFraming::FixedBody { remaining: 100 }
    ));
    let deadline = open
        .request_read_deadline
        .expect("body read deadline armed");
    assert_eq!(deadline, base + Duration::from_millis(50));
    let mut relay = relay_of(open);
    relay.expire(base + Duration::from_millis(49));
    assert!(relay.connections.contains_key(&0));
    relay.expire(base + Duration::from_millis(51));
    assert!(!relay.connections.contains_key(&0));
    assert!(gate.severed());
    assert!(relay.peers.clients.lock().unwrap().is_empty());
    page.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut buf = [0u8; 16];
    assert!(matches!(page.read(&mut buf), Ok(0) | Err(_)));
    backend
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut drained = Vec::new();
    loop {
        match backend.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => drained.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    assert!(drained.starts_with(b"GET /slow HTTP/1.1\r\n"));
}

#[test]
fn upgrade_passthrough_keeps_request_read_deadline_until_grant() {
    let base = Instant::now();
    let mut scratch = vec![0u8; SCRATCH];
    let mut clock = || Clocks {
        monotonic: base,
        wall_ms: None,
    };
    let (mut open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::new();
    open.request_read_timeout = Duration::from_millis(50);
    page.write_all(b"POST /api/auth/logout HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\n\r\n")
        .unwrap();
    assert!(matches!(
        open.turn(true, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert!(matches!(open.framing, ClientFraming::Passthrough));
    assert_eq!(
        open.request_read_deadline,
        Some(base + UPGRADE_PREP_TIMEOUT)
    );
    let deadline = base + UPGRADE_PREP_TIMEOUT;
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    relay.expire(deadline.checked_sub(Duration::from_millis(1)).unwrap());
    assert!(relay.connections.contains_key(&0));
    relay.expire(deadline + Duration::from_millis(1));
    assert!(!relay.connections.contains_key(&0));
    assert!(gate.severed());
}

#[test]
fn upgrade_prep_deadline_survives_bridge_budget_then_expires() {
    let base = Instant::now();
    let at_three = base + Duration::from_secs(3);
    let now = std::cell::Cell::new(base);
    let mut clock = || Clocks {
        monotonic: now.get(),
        wall_ms: None,
    };
    let mut scratch = vec![0u8; SCRATCH];
    let (mut open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::new();
    open.request_read_deadline = Some(base + super::REQUEST_READ_TIMEOUT);
    now.set(at_three);
    page.write_all(
        b"GET /api/agents/n1/t1/attach HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
    )
    .unwrap();
    assert!(matches!(
        open.turn(true, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert!(matches!(open.framing, ClientFraming::Passthrough));
    let deadline = at_three + UPGRADE_PREP_TIMEOUT;
    assert_eq!(open.request_read_deadline, Some(deadline));
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    relay.expire(base + Duration::from_secs(11));
    assert!(relay.connections.contains_key(&0));
    relay.expire(deadline.checked_sub(Duration::from_millis(1)).unwrap());
    assert!(relay.connections.contains_key(&0));
    relay.expire(deadline + Duration::from_millis(1));
    assert!(!relay.connections.contains_key(&0));
    assert!(gate.severed());
}

#[test]
fn non_101_upgrade_response_clears_prep_deadline() {
    let base = Instant::now();
    let mut scratch = vec![0u8; SCRATCH];
    let mut clock = || Clocks {
        monotonic: base,
        wall_ms: None,
    };
    let (mut open, _page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::Passthrough;
    open.request_read_deadline = Some(base + UPGRADE_PREP_TIMEOUT);
    backend
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
        .unwrap();
    assert!(matches!(
        open.turn(false, true, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(open.request_read_deadline, None);
    let mut relay = relay_of(open);
    relay.expire(base + UPGRADE_PREP_TIMEOUT + Duration::from_mins(1));
    assert!(relay.connections.contains_key(&0));

    let (mut fragmented, _page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    fragmented.framing = ClientFraming::Passthrough;
    fragmented.request_read_deadline = Some(base + UPGRADE_PREP_TIMEOUT);
    backend.write_all(b"HTTP/1.1 20").unwrap();
    assert!(matches!(
        fragmented.turn(false, true, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(
        fragmented.request_read_deadline,
        Some(base + UPGRADE_PREP_TIMEOUT)
    );
    backend.write_all(b"0 OK\r\n\r\n").unwrap();
    assert!(matches!(
        fragmented.turn(false, true, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(fragmented.request_read_deadline, None);

    let (mut switching, _page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    switching.framing = ClientFraming::Passthrough;
    switching.request_read_deadline = Some(base + UPGRADE_PREP_TIMEOUT);
    backend
        .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\r\n")
        .unwrap();
    assert!(matches!(
        switching.turn(false, true, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(
        switching.request_read_deadline,
        Some(base + UPGRADE_PREP_TIMEOUT)
    );
}

#[test]
fn pipelined_request_head_after_prior_body_resets_response_state() {
    let base = Instant::now();
    let mut scratch = vec![0u8; SCRATCH];
    let mut clock = || Clocks {
        monotonic: base,
        wall_ms: None,
    };
    let (mut open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::FixedBody { remaining: 2 };
    open.response_state = ResponseState::Received;
    open.idle_deadline = Some(base);
    page.write_all(b"okGET /next HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert!(matches!(
        open.turn(true, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(open.response_state, ResponseState::Pending);
    assert_eq!(open.idle_deadline, None);
    assert!(matches!(
        open.framing,
        ClientFraming::Headers { ref buf } if buf.is_empty()
    ));
}

#[test]
fn downstream_write_stall_and_idle_keepalive_deadlines_are_bounded() {
    let base = Instant::now();
    let mut scratch = vec![0u8; SCRATCH];
    let mut clock = || Clocks {
        monotonic: base,
        wall_ms: None,
    };
    let (mut open, mut page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::new();
    page.write_all(b"GET /ok HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert!(matches!(
        open.turn(true, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(open.request_read_deadline, None);
    assert_eq!(open.idle_deadline, None);
    backend
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
        .unwrap();
    assert!(matches!(
        open.turn(false, true, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(open.response_state, ResponseState::Received);
    assert_eq!(open.idle_deadline, Some(base + IDLE_KEEPALIVE_TIMEOUT));
    page.write_all(b"GET /next").unwrap();
    assert!(matches!(
        open.turn(true, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert_eq!(open.response_state, ResponseState::Pending);
    assert_eq!(open.idle_deadline, None);
    open.idle_deadline = Some(base);
    let mut relay = relay_of(open);
    relay.expire(base + Duration::from_millis(1));
    assert!(!matches!(
        relay.connections.get(&0),
        Some(Connection::Open(_))
    ));

    let (mut open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    rustix::net::sockopt::set_socket_send_buffer_size(&open.client, 4096).unwrap();
    open.down.keep(&vec![b'x'; 64 * 1024]);
    assert!(matches!(
        open.turn(false, false, &mut scratch, &mut clock),
        Step::Keep
    ));
    assert!(!open.down.is_empty());
    assert_eq!(
        open.down_stall_deadline,
        Some(base + DOWNSTREAM_STALL_TIMEOUT)
    );
    let mut expired = || Clocks {
        monotonic: base + DOWNSTREAM_STALL_TIMEOUT + Duration::from_millis(1),
        wall_ms: None,
    };
    assert!(matches!(
        open.turn(false, false, &mut scratch, &mut expired),
        Step::ClientGone
    ));
}

#[test]
fn relay_admit_enforces_total_and_per_peer_connection_caps() {
    assert!(admit_within_caps(0, 0));
    assert!(!admit_within_caps(MAX_RELAY_CONNECTIONS, 0));
    assert!(admit_within_caps(
        MAX_RELAY_CONNECTIONS - 1,
        MAX_RELAY_PER_PEER - 1
    ));
    assert!(!admit_within_caps(0, MAX_RELAY_PER_PEER));

    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let shared_peer = SocketAddr::from(([127, 9, 9, 9], 40000));
    {
        let mut clients = relay.peers.clients.lock().unwrap();
        for i in 0..MAX_RELAY_PER_PEER {
            clients.insert(
                SocketAddr::from(([127, 0, 0, 1], 10000 + u16::try_from(i).unwrap())),
                Client {
                    peer: SocketAddr::from(([127, 9, 9, 9], 40000 + u16::try_from(i).unwrap())),
                    abort: TransportAbort {
                        connection: 0,
                        gate: Arc::new(Gate::new()),
                        door: Arc::clone(&relay.door),
                    },
                },
            );
        }
    }
    let (client, _peer) = tcp_pair();
    let err = relay
        .admit(client, shared_peer, Instant::now())
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
}
