#![cfg(test)]
#![allow(clippy::disallowed_methods)]
use serde_json::json;

use super::support_tests::{Answer, exchange, post};
use super::transport::BoundServer;
use super::{
    Arc, BAD_REQUEST, DEFAULT_LIMIT, FeatureAssociateRefusal, LogStart, MAX_IN_FLIGHT,
    MAX_INPUT_BODY, MAX_INPUT_TEXT, MAX_LIMIT, Shared, Slots, access_token, content_type,
    coverage_projects, coverage_registry_checked, feature_associate_at, feature_paths, handle,
    is_json, is_loopback, keep_listening, listen_again_pause, local_exemption, log_window,
    mission_feature_paths, mission_query, objective_prompt, open_network_request, open_networks,
    owner_uid, peer_uid, proc_sockets, public_nodes, rsi_objective, rsi_summary, same_origin,
    serve_requests, server_hosts, stream, tokenless_request, typed_text, with_activity,
    with_last_gates, with_objectives, with_task_jobs, with_task_liveness,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn test_shared(server: &BoundServer) -> Shared {
    let port = server.address().port();
    Shared {
        web: std::env::temp_dir(),
        token: None,
        port: Some(port),
        hosts: server_hosts("127.0.0.1:0", port),
        open: Vec::new(),
        pools: Ok(None),
        agent_socket: None,
        local_open: false,
        herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
        device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
        agent_leases: Arc::new(super::agent_lease::AgentLeaseStore::default()),
        test_devices: None,
        gateway_bridge: None,
        cookie_domain: None,
        peers: server.peers(),
    }
}

struct LiveQueuedServer {
    server: Arc<BoundServer>,
    port: u16,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl LiveQueuedServer {
    fn start(configure: impl FnOnce(&mut Shared)) -> Self {
        let server = Arc::new(BoundServer::bind("127.0.0.1:0").expect("listen"));
        let port = server.address().port();
        let mut shared = test_shared(&server);
        configure(&mut shared);
        let shared = Arc::new(shared);
        let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
        let srv_loop = Arc::clone(&server);
        let serving = std::thread::spawn(move || {
            let _ = super::serve_requests_with_queue(
                &srv_loop,
                &shared,
                MAX_IN_FLIGHT,
                super::MAX_REQUEST_QUEUE,
                &streams,
            );
        });
        Self {
            server,
            port,
            serving: Some(serving),
        }
    }
}

impl Drop for LiveQueuedServer {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(serving) = self.serving.take() {
            let _ = serving.join();
        }
    }
}

fn wait_until(timeout: Duration, step: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(step);
    }
    pred()
}

fn parse_http_answer(raw: &str) -> Answer {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    Answer {
        status: head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0),
        head: head.to_string(),
        body: serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
    }
}

fn send_raw_http_text(port: u16, raw: &str, timeout: Option<Duration>) -> String {
    use std::io::{Read, Write};
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    if let Some(t) = timeout {
        client.set_read_timeout(Some(t)).expect("timeout");
    }
    client
        .write_all(raw.replace("PORT", &port.to_string()).as_bytes())
        .expect("send");
    let mut answer = String::new();
    let _ = client.read_to_string(&mut answer);
    answer
}

fn open_sse(port: u16, path: &str, extra_headers: &str) -> std::net::TcpStream {
    use std::io::Write;
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    write!(
        client,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra_headers}\r\n"
    )
    .unwrap();
    client.flush().unwrap();
    let _ = read_tcp_until(&mut client, "event: ready\n");
    client
}

fn append_message_event(
    store: &spawn_postgres::PostgresStore,
    agent: &str,
    session: &str,
    source: spawn_core::event::Source,
    source_event_id: &str,
) -> u64 {
    spawn_core::port::EventLog::append(
        store,
        spawn_core::event::NewEvent {
            agent_id: spawn_core::id::AgentId::new(agent).expect("valid agent"),
            session_id: spawn_core::id::SessionId::new(session).expect("valid session"),
            execution_id: None,
            source,
            source_event_id: Some(source_event_id.to_string()),
            kind: spawn_core::event::EventKind::MessageReceived {},
        },
    )
    .expect("append message event")
    .record
    .position
    .0
}

fn mint_test_viewer_pair(master: &str) -> (String, String) {
    let now = super::auth_token::current_epoch_secs().expect("clock");
    let (viewer, _) =
        super::auth_token::mint_viewer_token(master, now, 3_600).expect("mint viewer");
    let (expired, _) = super::auth_token::mint_viewer_token(master, now.saturating_sub(120), 60)
        .expect("mint expired");
    (viewer, expired)
}

fn seed_and_run(
    owner: &str,
    store: &spawn_postgres::PostgresStore,
    case: impl FnOnce(&str, &spawn_postgres::PostgresStore),
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        append_message_event(
            store,
            "agent_supervisor",
            "session_supervisor",
            spawn_core::event::Source::Claude,
            "message-1",
        );
        case(owner, store);
    }));
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

pub(in crate::serve) type UdsScratch = crate::test_scratch::TestScratch;

pub(in crate::serve) fn short_uds_sock_dir(_tag: &str) -> UdsScratch {
    let scratch = crate::test_scratch::TestScratch::short("sp-sv");
    let socket = scratch.join("hc.sock");
    assert!(
        socket.as_os_str().len() < 100,
        "mock agent socket path must stay under SUN_LEN: {}",
        socket.display()
    );
    scratch
}

fn address(text: &str) -> SocketAddr {
    text.parse().expect("a socket address")
}

const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:2253 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1313053 1 0000000000000000 100 0 0 10 0
   1: 0100007F:D431 0100007F:2253 01 00000000:00000000 00:00000000 00000000  1001        0 1313100 1 0000000000000000 20 4 30 10 -1
   2: 0100007F:2253 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 1313101 1 0000000000000000 20 4 30 10 -1
   3: 0100007F:D432 0100007F:2253 01 00000000:00000000 00:00000000 00000000  1000        0 1313102 1 0000000000000000 20 4 30 10 -1
   4: garbage
";

const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:D433 00000000000000000000000001000000:2253 01 00000000:00000000 00:00000000 00000000  1001        0 77 1 0000000000000000 20 4 30 10 -1
   1: 0000000000000000FFFF00000100007F:D434 0000000000000000FFFF00000100007F:2253 01 00000000:00000000 00:00000000 00000000  1000        0 78 1 0000000000000000 20 4 30 10 -1
";

pub(super) fn in_test_schema(case: impl FnOnce(&str, &spawn_postgres::PostgresStore)) {
    let schema = spawn_postgres::testing::TestSchema::new("serve_input");
    let store = schema.store();
    let owner = spawn_postgres::testing::common::schema_url(&schema);
    seed_and_run(&owner, &store, case);
}

pub(super) fn execution_starts(store: &spawn_postgres::PostgresStore) {
    spawn_core::port::EventLog::append(
        store,
        spawn_core::event::NewEvent {
            agent_id: spawn_core::id::AgentId::new("agent_supervisor").expect("valid agent"),
            session_id: spawn_core::id::SessionId::new("session_supervisor")
                .expect("valid session"),
            execution_id: Some(
                spawn_core::id::ExecutionId::new("exec_key").expect("valid execution"),
            ),
            source: spawn_core::event::Source::Bridge,
            source_event_id: Some("exec_key:started".to_string()),
            kind: spawn_core::event::EventKind::ExecutionStarted {
                engine: spawn_core::event::ENGINE.to_string(),
                workspace: spawn_core::id::WorkspaceId::new("1:/workspaces/1")
                    .expect("valid workspace"),
                command_id: spawn_core::id::CommandId(1),
                fork: None,
                model: spawn_core::event::ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        },
    )
    .expect("an execution starts");
}

include!("auth_and_writes.rs");
include!("reads_and_cost.rs");
include!("listener_and_static.rs");
include!("tickets_and_busy.rs");
include!("shed_reaper.rs");
include!("routes_and_storage.rs");
include!("stress_sse_and_rbac.rs");
include!("agent_http_and_queue.rs");
include!("snapshot_device_bridge.rs");
include!("monitor_scan_guards.rs");
mod push_enqueue_tests {
    include!("push_enqueue.rs");
}
mod push_unit_tests {
    include!("push_unit.rs");
}
mod push_delivery_tests {
    include!("push_delivery.rs");
}

#[test]
fn upgrade_framed_logout_without_declared_body_length_is_refused_promptly() {
    use std::io::{Read, Write};
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let port = server.address().port();
    let shared = test_shared(&server);
    let worker = std::thread::spawn(move || {
        let request = server.recv().expect("request");
        handle(request, &shared).expect("answered");
    });
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    write!(
        client,
        "POST /api/auth/logout HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: Upgrade\r\n\r\n"
    )
    .unwrap();
    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).expect("answer before timeout");
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(text.starts_with("HTTP/1.1 400"), "got: {text:?}");
    drop(client);
    worker.join().expect("handler");
}

#[test]
fn upgrade_framed_logout_with_declared_body_length_is_refused_without_reading_it() {
    use std::io::{Read, Write};
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let port = server.address().port();
    let shared = test_shared(&server);
    let worker = std::thread::spawn(move || {
        let request = server.recv().expect("request");
        handle(request, &shared).expect("answered");
    });
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    write!(
        client,
        "POST /api/auth/logout HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: Upgrade\r\nContent-Length: 2\r\n\r\n"
    )
    .unwrap();
    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).expect("answer before timeout");
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(text.starts_with("HTTP/1.1 400"), "got: {text:?}");
    drop(client);
    worker.join().expect("handler");
}

static LIVE_TERMINALS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn live_managed_terminals_for_fleet_caches_hits_invalidates_and_expires() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _guard = LIVE_TERMINALS_TEST_LOCK.lock().expect("serialize test");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bridge");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let server = std::thread::spawn(move || {
        let term = spawn_core::tui::DiscoveredTerminal {
            structured_driver: false,
            driver_kind: None,
            address: "n1/t1".into(),
            machine: Some("n1".into()),
            name: None,
            origin: spawn_core::tui::TerminalOrigin::SpawnManaged {
                owner_session: "session_guardian_n1".into(),
                terminal_name: "spawn-guardian".into(),
                workspace: None,
            },
            state: spawn_core::tui::TerminalLiveState::Live { pid: Some(42) },
            cwd: "/tmp".into(),
            title: "guardian".into(),
            argv: vec!["claude".into()],
            labels: std::collections::BTreeMap::new(),
            cols: 80,
            rows: 24,
            agent: Some("claude".into()),
            agent_status: spawn_core::port::AgentStatus::from_herdr("idle"),
            agent_phase: None,
            current_activity: None,
            screen_preview: None,
            session: None,
            telemetry: None,
            turn: 0,
            keep: false,
        };
        let body = json!({"terminals": [term]}).to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let bridge =
        super::attach::GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config_file::SecretString::new("test-bridge-token-123456"),
        })
        .expect("bridge client");

    let first = super::live_managed_terminals_for_fleet(super::Freshness::Shared, Some(&bridge))
        .expect("first load");
    let second = super::live_managed_terminals_for_fleet(super::Freshness::Shared, Some(&bridge))
        .expect("cached load");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "second call must hit TTL cache"
    );
    assert!(first.iter().any(|t| t.address == "n1/t1"));
    assert_eq!(first.len(), second.len());

    super::LIVE_MANAGED_TERMINALS.invalidate_all();
    let third = super::live_managed_terminals_for_fleet(super::Freshness::Shared, Some(&bridge))
        .expect("reload after invalidate");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "invalidate_all must force reload"
    );
    assert!(third.iter().any(|t| t.address == "n1/t1"));

    let _fourth = super::live_managed_terminals_for_fleet(super::Freshness::Now, Some(&bridge))
        .expect("fresh load");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        3,
        "Freshness::Now must bypass cache"
    );
    server.join().expect("mock bridge");
}

#[test]
fn ttl_cache_short_ttl_expires() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let short = super::TtlCache::new(Duration::from_millis(15), 16, |v: &usize, _| *v);
    let loads = AtomicUsize::new(0);
    let a = short
        .get_for_target(7, super::Freshness::Shared, || {
            Ok(loads.fetch_add(1, Ordering::SeqCst) + 1)
        })
        .unwrap();
    let b = short
        .get_for_target(7, super::Freshness::Shared, || {
            Ok(loads.fetch_add(1, Ordering::SeqCst) + 1)
        })
        .unwrap();
    assert_eq!((*a, *b), (1, 1));
    std::thread::sleep(Duration::from_millis(25));
    let c = short
        .get_for_target(7, super::Freshness::Shared, || {
            Ok(loads.fetch_add(1, Ordering::SeqCst) + 1)
        })
        .unwrap();
    assert_eq!(*c, 2, "entry must expire after TTL");
}

#[test]
fn guardian_ensure_error_still_invalidates_live_managed_terminals_cache() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _guard = LIVE_TERMINALS_TEST_LOCK.lock().expect("serialize test");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bridge");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let server = std::thread::spawn(move || {
        let body = json!({"terminals": []}).to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    let bridge =
        super::attach::GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config_file::SecretString::new("test-bridge-token-123456"),
        })
        .expect("bridge client");
    super::live_managed_terminals_for_fleet(super::Freshness::Shared, Some(&bridge))
        .expect("prime cache");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let dead = TcpListener::bind("127.0.0.1:0").expect("bind dead bridge");
    let dead_addr = dead.local_addr().expect("dead addr");
    drop(dead);
    let dead_bridge =
        super::attach::GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{dead_addr}"),
            token: crate::config_file::SecretString::new("test-bridge-token-123456"),
        })
        .expect("dead bridge client");
    assert!(
        super::node_guardian_ensure("n1", Some(&dead_bridge)).is_err(),
        "guardian ensure against unreachable bridge must fail"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1, "error itself does not load");
    super::live_managed_terminals_for_fleet(super::Freshness::Shared, Some(&bridge))
        .expect("reload after guardian failure");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "guardian ensure error must invalidate the terminal cache"
    );
    server.join().expect("mock bridge");
}

#[test]
fn live_managed_terminals_propagates_bridge_errors_without_caching() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _guard = LIVE_TERMINALS_TEST_LOCK.lock().expect("serialize test");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bridge");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let server = std::thread::spawn(move || {
        for i in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let (status, body) = if i == 0 {
                (
                    "503 Service Unavailable",
                    json!({"error": "bridge unavailable"}).to_string(),
                )
            } else {
                ("200 OK", json!({"terminals": []}).to_string())
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    let bridge =
        super::attach::GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config_file::SecretString::new("test-bridge-token-123456"),
        })
        .expect("bridge client");
    super::LIVE_MANAGED_TERMINALS.invalidate_all();

    let err = super::live_managed_terminals_for_fleet(super::Freshness::Shared, Some(&bridge))
        .expect_err("configured bridge failure must propagate");
    assert!(err.contains("bridge unavailable"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    super::live_managed_terminals_for_fleet(super::Freshness::Shared, Some(&bridge))
        .expect("failed bridge load must not poison the cache");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "the next shared call must retry the bridge"
    );
    server.join().expect("mock bridge");
}

#[test]
fn answers_cache_canonicalizes_keys_and_enforces_hard_slot_cap() {
    use super::answers::{Answer, Answers, SHARE_FOR, key};

    assert_eq!(key("/api/home", "noise=1&a=2"), "/api/home");
    assert_eq!(
        key("/api/cost", "window=7d&bogus=9&mission=3&token=secret"),
        "/api/cost?mission=3&window=7d"
    );
    assert_eq!(
        key("/api/cost", "mission=3&window=7d"),
        key("/api/cost", "window=7d&mission=3&ignored=yes")
    );
    assert_eq!(
        key("/api/graft/monitor/dir", "x=1&window=1h"),
        "/api/graft/monitor/dir?window=1h"
    );

    let cache = Answers::default();
    for i in 0..400usize {
        let k = format!("/api/cost?mission={i}");
        let ans = cache.get(&k, SHARE_FOR, || {
            Answer::new(200, format!("{{\"i\":{i}}}"), None)
        });
        assert_eq!(ans.status, 200);
    }
    assert!(
        cache.len() <= 256,
        "answers cache slots must stay bounded by hard cap independent of SHARE_FOR, got {}",
        cache.len()
    );
}

#[test]
fn discovered_terminals_bytes_bounds_entries_and_byte_budget() {
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{DiscoveredTerminal, TerminalLiveState, TerminalOrigin};

    let make = |preview_len: usize| DiscoveredTerminal {
        structured_driver: false,
        driver_kind: None,
        address: "n1/t1".into(),
        machine: Some("n1".into()),
        name: None,
        origin: TerminalOrigin::External {},
        state: TerminalLiveState::Live { pid: Some(1) },
        cwd: "/tmp".into(),
        title: "t".into(),
        argv: vec!["bash".into()],
        labels: std::collections::BTreeMap::new(),
        cols: 80,
        rows: 24,
        agent: None,
        agent_status: AgentStatus::Idle,
        agent_phase: None,
        current_activity: None,
        screen_preview: (preview_len > 0).then(|| vec!["x".repeat(preview_len)]),
        session: None,
        telemetry: None,
        turn: 0,
        keep: false,
    };

    let cap = super::input_cache::KEPT_BYTES_MAX;
    assert!(super::discovered_terminals_bytes(&[make(10)], cap) <= cap);
    assert!(
        super::discovered_terminals_bytes(&[make(cap)], cap) > cap,
        "oversized screen_preview must exceed byte cap instead of counting as 1"
    );
    let many: Vec<_> = (0..4097).map(|_| make(0)).collect();
    assert!(
        super::discovered_terminals_bytes(&many, usize::MAX / 2) > usize::MAX / 2,
        "entry count above 4096 must be rejected"
    );
}
