#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::*;
use crate::serve::transport::{BoundServer, PeerTable};
use serde_json::{Value, json};
use std::io::{self, BufRead as _, BufReader};
use std::net::TcpStream;
use std::os::unix::net::UnixListener;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn read_line_bytes(conn: &mut std::os::unix::net::UnixStream) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    while conn.read_exact(&mut byte).is_ok() {
        if byte[0] == b'\n' {
            return Some(out);
        }
        out.push(byte[0]);
    }
    None
}

fn write_wire_frame(
    conn: &mut std::os::unix::net::UnixStream,
    channel: u32,
    kind: u8,
    payload: &[u8],
) {
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(&(u32::try_from(payload.len()).unwrap()).to_le_bytes());
    frame.extend_from_slice(payload);
    conn.write_all(&frame).unwrap();
    conn.flush().unwrap();
}

fn serve_ticket_mock(conn: &mut std::os::unix::net::UnixStream, attach_count: &AtomicUsize) {
    let Some(line) = read_line_bytes(conn) else {
        return;
    };
    let Ok(req) = serde_json::from_slice::<Value>(&line) else {
        return;
    };
    let id = req["id"].clone();
    if req["method"].as_str() != Some("hello") {
        let reply =
            json!({"jsonrpc":"2.0","id":id,"result":{"address":"t1","labels":{},"state":"live"}});
        let _ = conn.write_all(format!("{reply}\n").as_bytes());
        let _ = conn.flush();
        return;
    }
    let reply = format!(
        "{}\n",
        json!({"jsonrpc":"2.0","id":id,"result":{"generation":1,"framed":true}})
    );
    if conn
        .write_all(reply.as_bytes())
        .and_then(|()| conn.flush())
        .is_err()
    {
        return;
    }
    let mut hdr = [0u8; 9];
    if conn.read_exact(&mut hdr).is_err() {
        return;
    }
    let len = u32::from_le_bytes(hdr[5..9].try_into().unwrap()) as usize;
    let mut payload = vec![0u8; len];
    if conn.read_exact(&mut payload).is_err() {
        return;
    }
    let Ok(attach) = serde_json::from_slice::<Value>(&payload) else {
        return;
    };
    if attach["method"].as_str() == Some("terminal.attach") {
        attach_count.fetch_add(1, Ordering::SeqCst);
    }
    let response = json!({
        "jsonrpc": "2.0", "id": attach["id"],
        "result": {"channel": 7, "resize_notifications": true}
    });
    write_wire_frame(conn, 0, super::WIRE_DATA, response.to_string().as_bytes());
    let mut sink = [0u8; 256];
    while matches!(conn.read(&mut sink), Ok(n) if n > 0) {}
}

fn send_upgrade_request(port: u16, origin: &str, token: &str) -> u16 {
    send_upgrade_request_for(port, origin, token, "t1")
}

fn send_upgrade_request_for(port: u16, origin: &str, token: &str, address_path: &str) -> u16 {
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let raw = format!(
        "GET /api/agents/{address_path}/attach HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {origin}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: spawn-terminal.v1, spawn-attach-ticket-{token}\r\n\r\n"
    );
    client.write_all(raw.as_bytes()).unwrap();
    client.flush().unwrap();
    let mut line = String::new();
    let _ = BufReader::new(client).read_line(&mut line);
    line.split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or(0)
}

#[test]
fn concurrent_attach_stream_single_ticket_reaches_open_attach_once() {
    let dir = crate::test_scratch::TestScratch::short("att-ticket-race");
    let sock = dir.join("herdr.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let attach_count = Arc::new(AtomicUsize::new(0));
    let (stop_t, count_t) = (Arc::clone(&stop), Arc::clone(&attach_count));
    let mock = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let count = Arc::clone(&count_t);
                    std::thread::spawn(move || serve_ticket_mock(&mut conn, &count));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let server = BoundServer::bind("127.0.0.1:0").unwrap();
    let port = server.address().port();
    let origin = format!("http://127.0.0.1:{port}");
    let shared = Arc::new(Shared {
        web: std::env::temp_dir(),
        token: Some("attach-ticket-test-master".to_owned()),
        port: Some(port),
        hosts: crate::serve::server_hosts("127.0.0.1:0", port),
        open: Vec::new(),
        pools: Ok(None),
        agent_socket: Some(sock),
        local_open: false,
        herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
        device_cache: Arc::new(crate::serve::device_auth::DeviceAuthCache::new()),
        agent_leases: Arc::new(crate::serve::agent_lease::AgentLeaseStore::default()),
        test_devices: None,
        gateway_bridge: None,
        cookie_domain: None,
        peers: Arc::new(PeerTable::new()),
    });
    let token = mint_ticket_token();
    let now = Instant::now();
    lock(&TICKETS).insert(
        token.clone(),
        Ticket {
            origin: origin.clone(),
            address: "t1".to_owned(),
            mode: AttachMode::Observe,
            visibility: DiscoveryScope::All,
            deadline: StreamDeadline::Unbounded,
            device_hash: None,
            expires: now + TICKET_TTL,
        },
        now,
    );
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let mut clients = Vec::new();
        for _ in 0..2 {
            let (port, origin, token) = (port, origin.clone(), token.clone());
            clients.push(scope.spawn(move || send_upgrade_request(port, &origin, &token)));
        }
        let mut requests = Vec::new();
        for _ in 0..2 {
            requests.push(server.recv().expect("upgrade request"));
        }
        let barrier = Arc::new(Barrier::new(3));
        let mut handlers = Vec::new();
        for request in requests {
            let (shared, barrier) = (Arc::clone(&shared), Arc::clone(&barrier));
            handlers.push(scope.spawn(move || {
                barrier.wait();
                handle_stream(
                    crate::serve::GuardedRequest::test_wrap(request),
                    "",
                    "t1",
                    &shared,
                )
            }));
        }
        barrier.wait();
        for handler in handlers {
            handler.join().unwrap().unwrap();
        }
        clients
            .into_iter()
            .map(|client| client.join().unwrap())
            .collect()
    });
    let mut sorted = statuses.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![401, 403], "{statuses:?}");
    assert_eq!(
        attach_count.load(Ordering::SeqCst),
        1,
        "one attach ticket must reach open_attach only once"
    );
    stop.store(true, Ordering::Relaxed);
    let _ = mock.join();
}

#[test]
fn open_attach_interactive_rechecks_observe_only_after_ticket_mint() {
    let dir = crate::test_scratch::TestScratch::short("att-ticket-observe");
    let sock = dir.join("herdr.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = Arc::clone(&stop);
    let mock = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let mut reader = BufReader::new(conn.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "address": "t1",
                            "labels": {"spawn.control": "observe_only"},
                            "state": "live",
                        }
                    });
                    let _ = conn.write_all(format!("{reply}\n").as_bytes());
                    let _ = conn.flush();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let shared = Shared {
        web: std::env::temp_dir(),
        token: None,
        port: None,
        hosts: crate::serve::server_hosts("127.0.0.1:0", 0),
        open: Vec::new(),
        pools: Ok(None),
        agent_socket: Some(sock),
        local_open: false,
        herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
        device_cache: Arc::new(crate::serve::device_auth::DeviceAuthCache::new()),
        agent_leases: Arc::new(crate::serve::agent_lease::AgentLeaseStore::default()),
        test_devices: None,
        gateway_bridge: None,
        cookie_domain: None,
        peers: Arc::new(PeerTable::new()),
    };
    let err = open_attach(
        &shared,
        "t1",
        DiscoveryScope::All,
        AttachMode::Interactive,
        80,
        24,
    )
    .err()
    .expect("observe_only terminal must reject interactive attach");
    assert_eq!(err.0, 409, "{err:?}");
    assert!(err.1.contains("observe_only"), "{err:?}");
    drop(shared);
    stop.store(true, Ordering::Relaxed);
    let _ = mock.join();
}

fn spawn_gateway_inventory_mock(mode: u8) -> (u16, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = Arc::clone(&stop);
    let h = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Relaxed) {
            let Ok((mut sock, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let head = String::from_utf8_lossy(&buf);
            let line = head.lines().next().unwrap_or_default();
            let (status, body) = if line.contains("/internal/v1/terminals?") {
                match mode {
                    1 => (
                        200,
                        json!({"terminals": [{
                            "address": "orb/t1",
                            "origin": {"kind": "external"},
                            "state": {"state": "live", "pid": 7},
                            "cwd": "", "title": "", "argv": [],
                            "labels": {"spawn.control": "observe_only"},
                            "cols": 80, "rows": 24, "agent_status": "unknown",
                            "turn": 1, "keep": true
                        }]})
                        .to_string(),
                    ),
                    2 => (500, json!({"error": "inventory unavailable"}).to_string()),
                    _ => (
                        200,
                        json!({"terminals": [{
                            "address": "orb/t1",
                            "origin": {"kind": "external"},
                            "state": {"state": "live", "pid": 7},
                            "cwd": "", "title": "", "argv": [],
                            "labels": {},
                            "cols": 80, "rows": 24, "agent_status": "unknown",
                            "turn": 1, "keep": true
                        }]})
                        .to_string(),
                    ),
                }
            } else {
                (
                    500,
                    json!({"error": "unexpected attach relay call"}).to_string(),
                )
            };
            let resp = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        }
    });
    (port, stop, h)
}

fn gateway_client_for(port: u16) -> GatewayBridgeClient {
    GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
        url: format!("http://127.0.0.1:{port}"),
        token: crate::config::SecretString::new("attach-ticket-bridge-token-0123456789"),
    })
    .unwrap()
}

fn shared_with_gateway(port: u16, server: &BoundServer) -> Shared {
    Shared {
        web: std::env::temp_dir(),
        token: None,
        port: Some(server.address().port()),
        hosts: crate::serve::server_hosts("127.0.0.1:0", server.address().port()),
        open: Vec::new(),
        pools: Ok(None),
        agent_socket: None,
        local_open: false,
        herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
        device_cache: Arc::new(crate::serve::device_auth::DeviceAuthCache::new()),
        agent_leases: Arc::new(crate::serve::agent_lease::AgentLeaseStore::default()),
        test_devices: None,
        gateway_bridge: Some(gateway_client_for(port)),
        cookie_domain: None,
        peers: server.peers(),
    }
}

#[test]
fn remote_observe_only_inventory_error_fails_closed() {
    let (port, stop, mock) = spawn_gateway_inventory_mock(2);
    let client = gateway_client_for(port);
    let err = client
        .is_observe_only_remote("orb", "t1")
        .expect_err("inventory error must fail closed, not report interactive");
    assert_eq!(err.0, 500, "{err:?}");
    let server = BoundServer::bind("127.0.0.1:0").unwrap();
    let shared = shared_with_gateway(port, &server);
    let err = ensure_interactive_target(&shared, "orb/t1", DiscoveryScope::All)
        .expect_err("inventory error must refuse interactive attach");
    assert_eq!(err.0, 500, "{err:?}");
    stop.store(true, Ordering::Relaxed);
    let _ = mock.join();
}

#[test]
fn remote_interactive_ticket_redeem_rechecks_observe_only_and_fails_closed() {
    for (mode, expected) in [(1u8, 409u16), (2, 500)] {
        let (gw_port, stop, mock) = spawn_gateway_inventory_mock(mode);
        let server = BoundServer::bind("127.0.0.1:0").unwrap();
        let port = server.address().port();
        let origin = format!("http://127.0.0.1:{port}");
        let shared = Arc::new(shared_with_gateway(gw_port, &server));
        let token = mint_ticket_token();
        let now = Instant::now();
        lock(&TICKETS).insert(
            token.clone(),
            Ticket {
                origin: origin.clone(),
                address: "orb/t1".to_owned(),
                mode: AttachMode::Interactive,
                visibility: DiscoveryScope::All,
                deadline: StreamDeadline::Unbounded,
                device_hash: None,
                expires: now + TICKET_TTL,
            },
            now,
        );
        let client_port = port;
        let (client_origin, client_token) = (origin.clone(), token.clone());
        let client = std::thread::spawn(move || {
            send_upgrade_request_for(client_port, &client_origin, &client_token, "orb%2Ft1")
        });
        let request = server.recv().expect("upgrade request");
        handle_stream(
            crate::serve::GuardedRequest::test_wrap(request),
            "",
            "orb%2Ft1",
            &shared,
        )
        .unwrap();
        let status = client.join().unwrap();
        assert_eq!(status, expected, "mode {mode} status");
        stop.store(true, Ordering::Relaxed);
        let _ = mock.join();
    }
}
