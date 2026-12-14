#![cfg(test)]
#![allow(clippy::disallowed_methods)]
use serde_json::json;

use super::support_tests::{Answer, exchange, post};
use super::transport::BoundServer;
use super::{
    Arc, BAD_REQUEST, Condvar, DEFAULT_LIMIT, FeatureAssociateRefusal, LogStart, MAX_IN_FLIGHT,
    MAX_INPUT_BODY, MAX_INPUT_TEXT, MAX_LIMIT, Mutex, PoisonError, ProcSocket, Shared, Slots,
    access_token, backups, content_type, coverage_projects, coverage_registry_checked,
    feature_associate_at, feature_paths, handle, is_json, is_loopback, keep_listening,
    listen_again_pause, load_mission_backlog, local_exemption, log_window, mission_feature_paths,
    mission_query, objective_json, objective_prompt, open_network_request, open_networks,
    owner_uid, peer_uid, proc_sockets, public_nodes, rsi_objective, rsi_summary, same_origin,
    serve_requests, server_hosts, stream, tokenless_request, typed_text, with_activity,
    with_last_gates, with_objectives, with_task_jobs, with_task_liveness,
};
use crate::objectives::{AdtContract, Task};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Default [`Shared`] bound to `server` with no token, no store, and temp web root.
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
        test_devices: None,
        gateway_bridge: None,
        peers: server.peers(),
    }
}

/// Live queued HTTP server (`serve_requests_with_queue`) that cleanly unblocks
/// and joins on drop.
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

/// Poll `pred` every `step` until it returns `true` or `timeout` elapses.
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

/// Private 0700 scratch directory under a short canonical root (`/tmp`
/// when it exists, else `std::env::temp_dir()`) holding a mock-agent
/// Unix domain socket, so `hc.sock` stays under `SUN_LEN` (108) even
/// with a ~92-byte `TMPDIR`.
///
/// The directory is created atomically and exclusively with
/// `DirBuilder::create` (never `create_dir_all` over a predictable name
/// in the shared `/tmp`: an existing entry, symlink included, makes us
/// retry with a fresh sequence). The guard exists before any listener
/// binds and removes the directory on drop, panic paths included.
pub(super) struct UdsScratch(PathBuf);

impl std::ops::Deref for UdsScratch {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for UdsScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Allocate a short, exclusive 0700 socket scratch named
/// `sp-sv-<pid>-<seq>`. `_tag` documents the caller but stays out of the
/// path so the final `hc.sock` path is always well under 100 bytes.
pub(super) fn short_uds_sock_dir(_tag: &str) -> UdsScratch {
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = if std::path::Path::new("/tmp").is_dir() {
        std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
    } else {
        std::env::temp_dir()
    };
    for _ in 0..32 {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!("sp-sv-{}-{seq}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                // Construct RAII owner immediately before fallible checks so
                // even a path-budget panic removes the created directory.
                let scratch = UdsScratch(dir);
                let socket = scratch.0.join("hc.sock");
                assert!(
                    socket.as_os_str().len() < 100,
                    "mock agent socket path must stay under SUN_LEN: {}",
                    socket.display()
                );
                return scratch;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("create the UDS scratch {}: {error}", dir.display()),
        }
    }
    panic!(
        "could not allocate a unique UDS scratch under {}",
        root.display()
    )
}

fn address(text: &str) -> SocketAddr {
    text.parse().expect("a socket address")
}

/// `/proc/net/tcp` on a little-endian host: a listener on
/// 127.0.0.1:8787, another user's client (uid 1001) at port 54321 and
/// the server's end of that connection (uid 1000), and the owner's own
/// client at port 54322.
const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:2253 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1313053 1 0000000000000000 100 0 0 10 0
   1: 0100007F:D431 0100007F:2253 01 00000000:00000000 00:00000000 00000000  1001        0 1313100 1 0000000000000000 20 4 30 10 -1
   2: 0100007F:2253 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 1313101 1 0000000000000000 20 4 30 10 -1
   3: 0100007F:D432 0100007F:2253 01 00000000:00000000 00:00000000 00000000  1000        0 1313102 1 0000000000000000 20 4 30 10 -1
   4: garbage
";

/// `/proc/net/tcp6`: a client at [::1]:54323 of uid 1001 and one at
/// [::ffff:127.0.0.1]:54324 of uid 1000, both to port 8787.
const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:D433 00000000000000000000000001000000:2253 01 00000000:00000000 00:00000000 00000000  1001        0 77 1 0000000000000000 20 4 30 10 -1
   1: 0000000000000000FFFF00000100007F:D434 0000000000000000FFFF00000100007F:2253 01 00000000:00000000 00:00000000 00000000  1000        0 78 1 0000000000000000 20 4 30 10 -1
";

/// Run `case` on a schema of its own in the test database
/// (`SPAWN_TEST_DATABASE_URL`, never the live one), migrated, its session
/// `session_supervisor` used by `agent_supervisor`, with its owner's URL
/// (the schema on its search path, as an install's URL names it) and
/// store. The schema is dropped afterwards.
pub(super) fn in_test_schema(case: impl FnOnce(&str, &spawn_postgres::PostgresStore)) {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("serve_input");
    let store = spawn_postgres::PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a schema of its own, migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
    seed_and_run(&owner, &store, case);
}

/// Run `case` against a database of the test's own on the test server
/// (`SPAWN_TEST_DATABASE_URL`): a [`spawn_postgres::testing::TestDatabase`]
/// guard creates a fresh database, migrates it (provisioning the four
/// per-database restricted logins) and drops it with those logins when
/// the test ends, including after a panic. The seeded
/// `MessageReceived` for `agent_supervisor`/`session_supervisor` is the
/// same one [`in_test_schema`] plants.
fn in_own_database(case: impl FnOnce(&str, &spawn_postgres::PostgresStore)) {
    let database = spawn_postgres::testing::TestDatabase::new("serve1k");
    seed_and_run(database.url(), &database.store(), case);
}

/// The supervisor's session starts an execution, as the Bridge records it.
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
