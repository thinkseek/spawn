#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use serde_json::{Value, json};
use spawn_cas::{Digest, NS_ARTIFACTS, Store};
use spawn_core::event::{EventKind, NewEvent};
use spawn_core::id::{AgentId, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::PostgresStore;

use super::routes::{PgRole, PoolKind, canonical_ipc_routes};
use super::{IpcState, RoleUrls, bind_uds, spawn_ipc_server, verify_peer_uid};

struct Scratch(PathBuf);

impl Scratch {
    fn new(_tag: &str) -> Self {
        // The verbose tag is deliberately kept out of the directory name:
        // under a short `/tmp` root the full socket path (e.g.
        // `/tmp/sp-ipc-<pid>-<seq>/.core.sock.tmp.<pid>.<n>`) stays well
        // under SUN_LEN (108) even when TMPDIR itself is ~92 bytes long.
        //
        // The directory is created atomically and exclusively at 0700
        // (never create_dir_all over a predictable name in the shared /tmp:
        // an existing entry, symlink included, makes us retry with a fresh
        // sequence), and the Drop guard removes it before any bound socket
        // outlives it.
        use std::os::unix::fs::DirBuilderExt;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = if Path::new("/tmp").is_dir() {
            std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
        } else {
            std::env::temp_dir()
        };
        for _ in 0..32 {
            let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = root.join(format!("sp-ipc-{}-{seq}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    // Construct RAII owner immediately before enforcing the
                    // worst-case `bind_uds` temporary pathname budget.
                    let scratch = Self(dir);
                    let max_tmp_socket = scratch.0.join("nested").join(format!(
                        ".relative-core.sock.tmp.{}.999999",
                        std::process::id()
                    ));
                    assert!(
                        max_tmp_socket.as_os_str().len() < 100,
                        "IPC scratch temp socket path must stay under SUN_LEN: {}",
                        max_tmp_socket.display()
                    );
                    return scratch;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create the IPC scratch {}: {error}", dir.display()),
            }
        }
        panic!(
            "could not allocate a unique IPC scratch under {}",
            root.display()
        )
    }
}

/// A socket file left at the path is refused: as left behind where
/// `/proc/net/unix` shows nothing listens on it, else (off Linux) as
/// listening, since nothing else tells a live socket from a dead one.
fn assert_leftover_socket_refused(refused: &str) {
    let expected = if std::fs::read_to_string("/proc/net/unix").is_ok() {
        "never removes it"
    } else {
        "a socket listens on"
    };
    assert!(refused.contains(expected), "{refused}");
}

/// Bounded drain for the inherited-OFD `flock` ghost that parallel
/// `routes::truth_tests` git-subprocess forks can leave on a scratch lock.
///
/// `flock` is bound to the open file description, not the fd: a sibling
/// thread's forked git child inherits this process's `O_CLOEXEC` lock fd,
/// and the lock survives the holder thread's own `close()` until the
/// child's successful `exec` closes the fd (the toolchain bin first on
/// `PATH` has no `git`, so the first exec fails `ENOENT` and does not close
/// `O_CLOEXEC`). The measured window (lockghost-probe, 2000 cycles under
/// live host load) is max 706 µs native and ~5.1 ms under strace; the
/// 2 s loud deadline here is ≈2800× / ≈390× those maxima and is only an
/// upper bound: the green-path probe returns on its first successful
/// non-blocking lock. The probe derives the
/// lock path exactly like `own_socket_path` (canonicalized parent plus
/// `<name>.lock`), so `./`, `..` and symlink alias spellings converge on
/// one lock. On deadline it panics: a persistent lock means a real holder
/// or a broken environment, never a false "free".
fn wait_ipc_lock_ghost(sock_path: &Path) {
    use rustix::fs::{FlockOperation, flock};
    use rustix::io::Errno;

    const INITIAL_PAUSE: std::time::Duration = std::time::Duration::from_millis(1);
    const MAX_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);
    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

    let name = sock_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("the IPC socket path has a file name");
    let parent = sock_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let resolved_parent = std::fs::canonicalize(parent).unwrap_or_else(|error| {
        panic!("resolve the IPC lock parent {}: {error}", parent.display())
    });
    let lock_path = resolved_parent.join(format!("{name}.lock"));

    let started = std::time::Instant::now();
    let mut pause = INITIAL_PAUSE;
    loop {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap_or_else(|error| panic!("open the IPC lock {}: {error}", lock_path.display()));
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                let _ = flock(&lock, FlockOperation::Unlock);
                return;
            }
            Err(Errno::WOULDBLOCK) => {}
            Err(error) => panic!("probe the IPC lock {}: {error}", lock_path.display()),
        }
        assert!(
            started.elapsed() < DEADLINE,
            "the inherited-OFD lock ghost on {} did not drain within {:?}",
            lock_path.display(),
            DEADLINE
        );
        std::thread::sleep(pause);
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

/// Bounded drain for the listening-socket facet of the same inherited-OFD
/// ghost. The test's own `UnixListener` (the simulated socket unit) is closed
/// in the test thread at a choreography transition, but a sibling
/// `routes::truth_tests` git-fork child may have inherited its `O_CLOEXEC`
/// listening fd and keeps the socket in `LISTEN` state until the child's
/// successful git exec closes it; the next `bind_uds` then takes the
/// `"a socket listens on"` refusal instead of the stale-file refusal the
/// phase asserts. The predicate is the product's own `listened_on` verdict
/// (`/proc/net/unix` accept-flag scan with the same alias matching), so the
/// wait returns exactly when the next product check would no longer see a
/// live listener. Same 2 s loud deadline and measurement justification as
/// [`wait_ipc_lock_ghost`]: the fork → failed-ENOENT-exec → git-2.52-exec
/// window is identical for every inherited `O_CLOEXEC` fd, and the concurrent
/// lockghost probe measured a 1202 µs maximum across 24 000 samples under
/// 192-thread fan-out (a 5399 µs outlier in the clean re-run, still hundreds
/// of times below the 2 s deadline). On deadline it panics with the path.
///
/// Off Linux there is no `/proc/net/unix`; the product's `listened_on`
/// fallback only proves that a socket FILE exists, which stays true for the
/// intentional leftover `core.sock`/`during.sock` after this test's own
/// listener is dropped. The choreography's subsequent
/// [`assert_leftover_socket_refused`] owns the platform-specific expectation
/// (`"a socket listens on"` for a leftover file off Linux), so there is no
/// listener ghost to drain on those platforms.
fn wait_ipc_listener_ghost(sock_path: &Path) {
    const INITIAL_PAUSE: std::time::Duration = std::time::Duration::from_millis(1);
    const MAX_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);
    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

    // The off-Linux early return and its rationale are documented on the
    // function above; const items stay at the top of the block (clippy
    // items_after_statements under `-D warnings`).
    if std::fs::read_to_string("/proc/net/unix").is_err() {
        return;
    }
    // Canonicalize before the `/proc/net/unix` alias match so relative and
    // symlink spellings converge on the same path the product scans.
    let sock_path = super::canonical_socket_path(sock_path)
        .expect("canonicalize the IPC socket path before the /proc match");

    let started = std::time::Instant::now();
    let mut pause = INITIAL_PAUSE;
    while super::listened_on(&sock_path) {
        assert!(
            started.elapsed() < DEADLINE,
            "the inherited-OFD listener ghost on {} did not drain within {:?}",
            sock_path.display(),
            DEADLINE
        );
        std::thread::sleep(pause);
        pause = (pause * 2).min(MAX_PAUSE);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ipc_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../spawn-core/testdata/spawn-ipc-v1")
}

fn exchange_raw(sock: &std::path::Path, raw: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = UnixStream::connect(sock).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut status = 0_u16;
    let mut content_len = 0_usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "EOF before end of headers: {head}");
        if line == "\r\n" {
            break;
        }
        if status == 0 {
            status = line
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u16>()
                .unwrap();
        } else if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse::<usize>().unwrap();
        }
        head.push_str(&line);
    }
    let mut body = vec![0_u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    (status, head, body)
}

#[test]
fn canonical_ipc_routes_match_golden_routes_json_and_never_allow_privileged_roles() {
    let routes_json: Value =
        serde_json::from_slice(&std::fs::read(ipc_fixture_dir().join("routes.json")).unwrap())
            .unwrap();
    let golden = routes_json["routes"].as_array().unwrap();
    let impl_routes = canonical_ipc_routes();
    assert_eq!(impl_routes.len(), golden.len());

    let mut expected_set = BTreeSet::new();
    for entry in golden {
        let method = entry["method"].as_str().unwrap();
        let pattern = entry["pattern"].as_str().unwrap();
        let pool = entry["pool"].as_str().unwrap();
        let role = entry["pg_role"].as_str().unwrap();
        let idem = entry["idempotency_key"].as_bool().unwrap();
        assert!(role != "owner" && role != "spawn_supervisor");
        expected_set.insert((method, pattern, pool, role, idem));
    }
    let actual_set: BTreeSet<_> = impl_routes
        .iter()
        .map(|r| {
            (
                r.method,
                r.pattern,
                r.pool.as_str(),
                r.role.as_str(),
                r.idempotency_required,
            )
        })
        .collect();
    assert_eq!(actual_set, expected_set);
    assert_ne!(PgRole::Reader.as_str(), "owner");
    assert_ne!(PgRole::Human.as_str(), "spawn_supervisor");
    assert_eq!(PoolKind::Node.as_str(), "node");
}

#[test]
fn spawn_ipc_v1_golden_pools_match_serve_ipc_default_constants() {
    // CODE-2 (L4-004/L4-002): the frozen spawn-ipc-v1 golden fixture's pool block
    // must describe the real admission-pool defaults in this module
    // (`READS/WRITES/NODE/EVENTS_POOL_SIZE` = 6/2/6/2). The spawn-core contract
    // test locks the fixture numbers; this cross-crate parity test locks them to
    // the runtime constants so a future default resize moves fixture, assertions
    // and constants together.
    let routes_json: Value =
        serde_json::from_slice(&std::fs::read(ipc_fixture_dir().join("routes.json")).unwrap())
            .unwrap();
    let pools = routes_json["pools"].as_object().unwrap();
    assert_eq!(pools["reads"], super::READS_POOL_SIZE);
    assert_eq!(pools["writes"], super::WRITES_POOL_SIZE);
    assert_eq!(pools["node"], super::NODE_POOL_SIZE);
    assert_eq!(pools["events"], super::EVENTS_POOL_SIZE);
}

#[test]
fn bind_uds_atomic_sets_0600_and_verifies_peercred() {
    let dir = Scratch::new("bind");
    let sock_path = dir.0.join("nested").join("core.sock");
    let worst_tmp =
        sock_path.with_file_name(format!(".core.sock.tmp.{}.999999", std::process::id()));
    assert!(
        sock_path.as_os_str().len() < 100 && worst_tmp.as_os_str().len() < 100,
        "IPC socket and temporary bind paths must stay under SUN_LEN: {}, {}",
        sock_path.display(),
        worst_tmp.display()
    );
    let (listener, _lock, _, ()) = bind_uds(&sock_path, |_| Ok(())).unwrap();
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(dir.0.join("nested").join("core.sock.lock").exists());

    let dir_mode = std::fs::metadata(dir.0.join("nested"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);

    let client = UnixStream::connect(&sock_path).unwrap();
    let (server_stream, _) = listener.accept().unwrap();
    verify_peer_uid(&server_stream).unwrap();
    drop(client);
}

#[test]
fn ipc_cas_bridge_pins_stats_and_reports_missing_under_flock() {
    let dir = Scratch::new("cas");
    let cas_root = dir.0.join("cas");
    let store = Store::open(&cas_root).unwrap();
    let payload = b"spawn-ipc-v1 cas test bytes";
    let digest = store.put_bytes(NS_ARTIFACTS, payload).unwrap();

    let stat_req = json!({
        "action": "stat",
        "digest": digest.to_string(),
    });
    let stat_resp = super::node::handle_node_cas(stat_req.to_string().as_bytes(), &cas_root);
    assert_eq!(stat_resp.status, 200);
    let stat_val: Value = serde_json::from_slice(&stat_resp.body).unwrap();
    assert_eq!(stat_val["status"], "ok");
    assert_eq!(stat_val["digest"], digest.to_string());
    assert_eq!(stat_val["size_bytes"], payload.len());

    let pin_req = json!({
        "action": "pin",
        "digest": digest.to_string(),
        "namespace": "artifacts",
        "ref": "gate-test-ref"
    });
    let pin_resp = super::node::handle_node_cas(pin_req.to_string().as_bytes(), &cas_root);
    assert_eq!(pin_resp.status, 200);
    assert!(store.pinned().unwrap().contains(&digest));

    let missing_digest = Digest::from_raw_sha256([0xee; 32]);
    let missing_req = json!({
        "action": "stat",
        "digest": missing_digest.to_string(),
    });
    let missing_resp = super::node::handle_node_cas(missing_req.to_string().as_bytes(), &cas_root);
    assert_eq!(missing_resp.status, 200);
    let missing_val: Value = serde_json::from_slice(&missing_resp.body).unwrap();
    assert_eq!(missing_val["status"], "missing");
}

#[test]
fn ipc_framing_enforces_reject_fixture_and_end_to_end_pg_routes() {
    let Ok(base_url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
        eprintln!("SPAWN_TEST_DATABASE_URL unset; skipping PG IPC end-to-end assertions");
        return;
    };
    let dir = Scratch::new("pg-e2e");
    let sock_path = dir.0.join("core.sock");
    let cas_root = dir.0.join("cas");
    let _cas = Store::open(&cas_root).unwrap();

    let schema = spawn_postgres::testing::TestSchema::new("serve_ipc");
    let store = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();

    let agent = AgentId::new("agent_ipc_1").unwrap();
    let session = SessionId::new("session_ipc_1").unwrap();
    EventLog::append(
        &store,
        NewEvent {
            agent_id: agent,
            session_id: session,
            execution_id: None,
            source: spawn_core::event::Source::Bridge,
            source_event_id: Some("ipc-seed-1".to_string()),
            kind: EventKind::MessageReceived {},
        },
    )
    .unwrap();

    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let urls = RoleUrls::from_owner(&owner_in_schema).unwrap();
    assert_ne!(urls.reader.as_str(), base_url);
    assert_ne!(urls.reader.as_str(), owner_in_schema);
    let server = spawn_ipc_server(sock_path.clone(), urls, cas_root, None).unwrap();

    verify_reject_fixture(&sock_path);
    verify_e2e_routes_and_events(&sock_path, &store);

    let state_only = IpcState::with_test_wait_timeout(
        RoleUrls::from_explicit(
            owner_in_schema.clone(),
            owner_in_schema.clone(),
            owner_in_schema,
        ),
        dir.0.join("cas2"),
        None,
        std::time::Duration::ZERO,
    );
    let mut permits = Vec::new();
    for _ in 0..super::WRITES_POOL_SIZE {
        permits.push(state_only.pools.human_pool().try_acquire_slot().unwrap());
    }
    assert!(state_only.pools.human_pool().try_acquire_slot().is_none());
    drop(permits);

    drop(state_only);
    drop(server);
    drop(store);
}

/// PR #313 round 3, over IPC: as over TCP (serve.rs
/// `a_timed_poll_takes_the_kept_backups_and_a_no_cache_read_the_stores_over_tcp`),
/// a timed poll (`max-age=1`) takes the kept newest backups, and a read
/// that says `no-cache`, on its own line or after `max-age=1`, reads the
/// store and keeps what it read. Each read has a query of its own
/// (`ipc-<n>`, never the TCP test's), so no whole answer is shared.
#[test]
fn a_timed_poll_takes_the_kept_backups_and_a_no_cache_read_the_stores_over_ipc() {
    let base_url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let dir = Scratch::new("kept-inputs");
    let sock_path = dir.0.join("core.sock");
    let schema = spawn_postgres::testing::TestSchema::new("serve_ipc_kept");
    let store = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let urls = RoleUrls::from_owner(&owner_in_schema).unwrap();
    let server = spawn_ipc_server(sock_path.clone(), urls, dir.0.join("cas"), None).unwrap();
    let read = |probe: u32, cache_control: &str| {
        let (status, _, body) = exchange_raw(
            &sock_path,
            format!(
                "GET /api/fleet?probe=ipc-{probe} HTTP/1.1\r\nHost: localhost\r\n\
                 {cache_control}Connection: close\r\n\r\n"
            )
            .as_bytes(),
        );
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        assert_eq!(status, 200, "{body}");
        body["health"]["backups"]["dump"]["key"].clone()
    };
    let timed = "Cache-Control: max-age=1\r\n";
    assert_eq!(read(1, timed), json!(null), "no copy yet, and that is kept");
    store
        .backup_record(&json!({"type": "backup.dumped",
                               "keys": ["postgres/hourly/ipc.dump.gpg"], "bytes": 7}))
        .expect("a database copy");
    assert_eq!(
        read(2, timed),
        json!(null),
        "a timed poll takes the kept input"
    );
    assert_eq!(
        read(3, "Cache-Control: max-age=1\r\nCache-Control: no-cache\r\n"),
        json!("postgres/hourly/ipc.dump.gpg"),
        "no-cache on a second line makes the read fresh"
    );
    assert_eq!(
        read(4, timed),
        json!("postgres/hourly/ipc.dump.gpg"),
        "and the timed polls after it take what it read"
    );
    store
        .backup_record(&json!({"type": "backup.dumped",
                               "keys": ["postgres/hourly/ipc-later.dump.gpg"], "bytes": 8}))
        .expect("a later copy");
    assert_eq!(
        read(5, "Cache-Control: no-cache\r\n"),
        json!("postgres/hourly/ipc-later.dump.gpg"),
        "the live stream's read is never the kept one"
    );
    drop(server);
    drop(store);
}

/// PR #313 ADR-003 Fix 1, over IPC: the same same-query burst as the TCP
/// test (`concurrent_same_query_tcp_reads_coalesce_to_one_answer`), through
/// the Unix socket the node-side IPC server serves. Eight concurrent
/// identical timed reads coalesce onto one `ANSWERS` lead; every connection
/// gets the same 200 body and the slot has exactly one lead. The reader
/// lease is acquired inside that leader's computation with
/// `acquire_upfront: false` (routes.rs), so the seven waiting requests hold
/// no reader-pool slot while parked on the flight — the pool-exhaustion
/// the review found in the old upfront-lease wrapping cannot recur.
#[test]
fn concurrent_same_query_ipc_reads_coalesce_to_one_answer() {
    const N: usize = 8;
    static PROBE: AtomicU64 = AtomicU64::new(0);
    let base_url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let dir = Scratch::new("coalesce-ipc");
    let sock_path = dir.0.join("core.sock");
    let schema = spawn_postgres::testing::TestSchema::new("serve_ipc_coalesce");
    let store = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let urls = RoleUrls::from_owner(&owner_in_schema).unwrap();
    let server = spawn_ipc_server(sock_path.clone(), urls, dir.0.join("cas"), None).unwrap();

    let probe = format!(
        "coalesce-ipc-{}-{}",
        std::process::id(),
        PROBE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let query = format!("probe={probe}");
    let key = crate::serve::answers::key("/api/fleet", &query);
    let raw = format!(
        "GET /api/fleet?{query} HTTP/1.1\r\nHost: localhost\r\n\
         Cache-Control: max-age=1\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(N));
    let mut handles = Vec::new();
    for _ in 0..N {
        let sock_path = sock_path.clone();
        let raw = raw.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            exchange_raw(&sock_path, &raw)
        }));
    }
    let replies: Vec<(u16, Vec<u8>)> = handles
        .into_iter()
        .map(|handle| {
            let (status, _head, body) = handle.join().expect("an IPC reader thread");
            (status, body)
        })
        .collect();
    let bodies: Vec<Value> = replies
        .iter()
        .map(|(status, body)| {
            assert_eq!(*status, 200, "coalesced IPC read status");
            serde_json::from_slice(body).expect("a JSON fleet answer")
        })
        .collect();
    assert!(
        bodies[0].get("health").is_some(),
        "a fleet answer: {}",
        bodies[0]
    );
    for body in &bodies[1..] {
        assert_eq!(
            body, &bodies[0],
            "coalesced same-query IPC reads get one answer"
        );
    }
    assert_eq!(
        crate::serve::answers::ANSWERS.lead_count(&key),
        1,
        "eight same-query IPC reads lead exactly one whole-response computation"
    );

    drop(server);
    drop(store);
}

fn verify_reject_fixture(sock_path: &std::path::Path) {
    let rejects: Value =
        serde_json::from_slice(&std::fs::read(ipc_fixture_dir().join("reject.json")).unwrap())
            .unwrap();
    for item in rejects.as_array().unwrap() {
        let Some(path) = item["path"].as_str() else {
            continue;
        };
        let case = item["case"].as_str().unwrap();
        let expected_status = u16::try_from(item["status"].as_u64().unwrap()).unwrap();
        let headers = item["headers"].as_object().unwrap();
        let mut raw = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        let declared_len = headers
            .get("Content-Length")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<usize>().ok());
        let body_str = if let Some(obj) = item.get("body_json").filter(|obj| !obj.is_null()) {
            obj.to_string()
        } else if matches!(declared_len, Some(len) if len <= super::http::MAX_IPC_BODY_BYTES) {
            "{}".repeat(declared_len.unwrap() / 2)
                + if declared_len.unwrap() % 2 == 1 {
                    " "
                } else {
                    ""
                }
        } else {
            String::new()
        };
        for (k, v) in headers {
            if k == "Idempotency-Key" && v.as_str().unwrap().contains('\n') {
                raw.push_str("Idempotency-Key: bad\x07key\r\n");
            } else if k == "Content-Length"
                && !body_str.is_empty()
                && declared_len.is_some_and(|l| l <= super::http::MAX_IPC_BODY_BYTES)
            {
                let _ = write!(raw, "Content-Length: {}\r\n", body_str.len());
            } else {
                let _ = write!(raw, "{k}: {}\r\n", v.as_str().unwrap());
            }
        }
        raw.push_str("\r\n");
        raw.push_str(&body_str);
        let (st, _, resp_body) = exchange_raw(sock_path, raw.as_bytes());
        assert_eq!(
            st,
            expected_status,
            "reject case {case}: {}",
            String::from_utf8_lossy(&resp_body)
        );
    }
}

fn verify_e2e_routes_and_events(sock_path: &std::path::Path, store: &PostgresStore) {
    let (st, _, body) = exchange_raw(
        sock_path,
        b"GET /ipc/v1/hello HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 200);
    let hello: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(hello["proto"], "spawn-ipc-v1");
    assert_eq!(hello["schema"], 1);
    assert!(hello["latest_id"].as_u64().unwrap() >= 1);

    let (st, head, _) = exchange_raw(
        sock_path,
        b"GET /api/overview HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 200);
    let etag = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("etag")
                .then(|| v.trim().to_string())
        })
        .expect("weak ETag on /api/overview");
    let conditional =
        format!("GET /api/overview HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\n\r\n");
    let (st304, _, body304) = exchange_raw(sock_path, conditional.as_bytes());
    assert_eq!(st304, 304);
    assert!(body304.is_empty());

    let vectors: Value = serde_json::from_slice(
        &std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../spawn-node-proto/testdata/node-protocol-v1/vectors.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let tok_hex = vectors["enroll_token_sha256"].as_str().unwrap();
    let token_bytes: [u8; 32] = spawn_core::node_proto::codec::unhex(tok_hex, 64)
        .unwrap()
        .try_into()
        .unwrap();
    store
        .node_enroll_token("n252", Some("c0"), &token_bytes, 600_000)
        .unwrap();

    let enroll_req = std::fs::read(ipc_fixture_dir().join("node.enroll.req.json")).unwrap();
    let mut full_enroll = format!(
        "POST /ipc/v1/node/enroll HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nIdempotency-Key: enroll-1\r\n\r\n",
        enroll_req.len()
    )
    .into_bytes();
    full_enroll.extend_from_slice(&enroll_req);
    let (st, _, body) = exchange_raw(sock_path, &full_enroll);
    assert_eq!(st, 200);
    let enroll_ans: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(enroll_ans["ok"], true, "{enroll_ans}");

    let key_req = std::fs::read(ipc_fixture_dir().join("node.key.req.json")).unwrap();
    let mut full_key = format!(
        "POST /ipc/v1/node/key HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nIdempotency-Key: key-1\r\n\r\n",
        key_req.len()
    )
    .into_bytes();
    full_key.extend_from_slice(&key_req);
    let (st, _, body) = exchange_raw(sock_path, &full_key);
    assert_eq!(st, 200);
    let key_ans: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(key_ans["node_id"], vectors["node_id"]);
    assert_eq!(key_ans["revoked"], false);
    assert!(key_ans["pubkey_b64"].as_str().unwrap().len() >= 43);

    let mut ev_stream = UnixStream::connect(sock_path).unwrap();
    ev_stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    ev_stream
        .write_all(b"GET /ipc/v1/events?after=0 HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut ev_reader = BufReader::new(ev_stream);
    loop {
        let mut h = String::new();
        ev_reader.read_line(&mut h).unwrap();
        if h == "\r\n" {
            break;
        }
    }
    let mut ready_line = String::new();
    ev_reader.read_line(&mut ready_line).unwrap();
    let ready_val: Value = serde_json::from_str(&ready_line).unwrap();
    assert_eq!(ready_val["type"], "ready");
    assert_eq!(ready_val["replayed"], 2);
    let mut event_line = String::new();
    ev_reader.read_line(&mut event_line).unwrap();
    let event_val: Value = serde_json::from_str(&event_line).unwrap();
    assert_eq!(event_val["type"], "event");
    assert_eq!(event_val["session_id"], "session_ipc_1");

    verify_e2e_nodes_and_episodes(sock_path);
}

fn verify_e2e_nodes_and_episodes(sock_path: &std::path::Path) {
    // Record a beat carrying build_sha, node_version, and power over IPC, then
    // confirm GET /api/nodes surfaces enrolled v1 node n252 without pubkey and
    // GET /api/episodes?limit=5 returns the bounded contract JSON payload.
    let mut beat_req: Value = serde_json::from_slice(
        &std::fs::read(ipc_fixture_dir().join("node.beat.req.json")).unwrap(),
    )
    .unwrap();
    let beat_sha = "0123456789abcdef0123456789abcdef01234567";
    beat_req["beat"]["build_sha"] = json!(beat_sha);
    beat_req["beat"]["node_version"] = json!("0.1.0");
    beat_req["beat"]["power"] = json!({
        "on_ac": true,
        "battery_pct": 100,
        "charging": false,
        "remaining_mins": null
    });
    let beat_bytes = beat_req.to_string();
    let full_beat = format!(
        "POST /ipc/v1/node/beat HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nIdempotency-Key: beat-1\r\n\r\n{}",
        beat_bytes.len(),
        beat_bytes
    );
    let (st, _, body) = exchange_raw(sock_path, full_beat.as_bytes());
    assert_eq!(st, 200);
    let beat_ans: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(beat_ans["ok"], true, "{beat_ans}");

    let (st, _, body) = exchange_raw(
        sock_path,
        b"GET /api/nodes HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 200);
    let nodes_ans: Value = serde_json::from_slice(&body).unwrap();
    let n252 = nodes_ans["nodes"]
        .as_array()
        .expect("nodes array")
        .iter()
        .find(|n| n["name"] == "n252")
        .expect("n252 surfaced in /api/nodes");
    assert_eq!(n252["proto"], "node-v1");
    assert_eq!(n252["build_sha"], beat_sha);
    assert_eq!(n252["node_version"], "0.1.0");
    assert_eq!(n252["state"], "active");
    assert_eq!(n252["lost"], false);
    assert_eq!(n252["schedulable"], true);
    assert_eq!(n252["host_fault_strikes"], 0);
    assert!(n252["last_beat_ms"].as_i64().is_some_and(|ms| ms > 0));
    assert_eq!(n252["power"]["on_ac"], true);
    assert!(n252.get("pubkey").is_none());

    let (st, _, body) = exchange_raw(
        sock_path,
        b"GET /api/episodes?limit=5 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(st, 200);
    let ep_ans: Value = serde_json::from_slice(&body).unwrap();
    assert!(ep_ans["mission"].is_null());
    assert!(ep_ans["episodes"].is_array());
    assert!(ep_ans["summary"].is_object());
    assert_eq!(ep_ans["parity_ok"], true);
    assert_eq!(ep_ans["warnings"], 0);
    assert_eq!(ep_ans["drift_count"], 0);

    verify_ipc_node_agent_events(sock_path);
}

fn verify_ipc_node_agent_events(sock_path: &std::path::Path) {
    let vectors: Value = serde_json::from_slice(
        &std::fs::read(ipc_fixture_dir().join("node.beat.req.json")).unwrap(),
    )
    .unwrap();
    let push = json!({
        "node_id": vectors["node_id"],
        "boot_id": vectors["boot_id"],
        "terminal": "t7",
        "events": [{
            "source_event_id": "ipc-obs-1",
            "kind": {
                "name": "agent.observed",
                "detail": {
                    "terminal_address": "other/t7",
                    "managed_session_id": "session_evil",
                    "engine": "claude",
                    "fidelity": "session_enriched",
                    "origins": ["native_session"],
                    "event_kind": "tool_started",
                    "summary": "export TOKEN=ghp_0123456789abcdefghij012345",
                    "metadata": {}
                }
            }
        }]
    })
    .to_string();
    let req1 = format!(
        "POST /ipc/v1/node/agent-events HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nIdempotency-Key: ev-1\r\n\r\n{}",
        push.len(),
        push
    );
    let (st1, _, body1) = exchange_raw(sock_path, req1.as_bytes());
    assert_eq!(st1, 200);
    let ans1: Value = serde_json::from_slice(&body1).unwrap();
    assert_eq!(ans1["ok"], true, "{ans1}");
    assert_eq!(ans1["terminal_address"], "n252/t7");
    assert_eq!(
        (ans1["inserted"].as_u64(), ans1["deduplicated"].as_u64()),
        (Some(1), Some(0))
    );

    let (st2, _, body2) = exchange_raw(sock_path, req1.as_bytes());
    assert_eq!(st2, 200);
    let ans2: Value = serde_json::from_slice(&body2).unwrap();
    assert_eq!(
        (ans2["inserted"].as_u64(), ans2["deduplicated"].as_u64()),
        (Some(0), Some(1))
    );

    let spoof = json!({
        "node_id": vectors["node_id"],
        "boot_id": vectors["boot_id"],
        "terminal": "other/t7",
        "events": []
    })
    .to_string();
    let req_bad = format!(
        "POST /ipc/v1/node/agent-events HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nIdempotency-Key: ev-bad\r\n\r\n{}",
        spoof.len(),
        spoof
    );
    let (st_bad, _, _) = exchange_raw(sock_path, req_bad.as_bytes());
    assert_eq!(st_bad, 400);

    let limit = spawn_core::node_proto::Limit::AgentEvents.bytes();
    let req_big = format!(
        "POST /ipc/v1/node/agent-events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\nIdempotency-Key: ev-big\r\n\r\n",
        limit + 1,
    );
    let (st_big, _, body_big) = exchange_raw(sock_path, req_big.as_bytes());
    assert_eq!(st_big, 413);
    let big_ans: Value = serde_json::from_slice(&body_big).unwrap();
    assert_eq!(big_ans["code"], "payload_too_large");
    assert!(
        big_ans["error"]
            .as_str()
            .is_some_and(|msg| msg.contains(&limit.to_string())),
        "{big_ans}"
    );
}

#[test]
fn pool_config_from_env_defaults_overrides_and_fail_closed() {
    use std::collections::HashMap;
    let defaults = super::PoolConfig::from_env(|_| None).expect("default config");
    assert_eq!(defaults.reads, 6);
    assert_eq!(defaults.writes, 2);
    assert_eq!(defaults.node, 6);
    assert_eq!(defaults.events, 2);
    // Combined default control plane budget: 6 + 2 + 6 + 2 + 6 (gateway) = 22 <= 22.
    assert!(defaults.reads + defaults.writes + defaults.node + defaults.events + 6 <= 22);

    let custom_env: HashMap<&str, &str> = [
        (super::ENV_READS_POOL, " 12 "),
        (super::ENV_WRITES_POOL, "4"),
        (super::ENV_NODE_POOL, "10"),
        (super::ENV_EVENTS_POOL, "3"),
    ]
    .into_iter()
    .collect();
    let custom = super::PoolConfig::from_env(|k| custom_env.get(k).map(|v| (*v).to_string()))
        .expect("custom");
    assert_eq!(
        (custom.reads, custom.writes, custom.node, custom.events),
        (12, 4, 10, 3)
    );

    for var in [
        super::ENV_READS_POOL,
        super::ENV_WRITES_POOL,
        super::ENV_NODE_POOL,
        super::ENV_EVENTS_POOL,
    ] {
        for bad in [
            "",
            "   ",
            "0",
            "-1",
            "abc",
            "1.5",
            "99999999999999999999999",
        ] {
            let err = super::PoolConfig::from_env(|k| (k == var).then(|| bad.to_string()))
                .expect_err("invalid pool size must fail closed");
            assert!(err.contains(var), "{var}={bad:?}: {err}");
        }
    }

    // Issue #553: the acquire wait is configurable in whole milliseconds and
    // defaults to the 10 s bound; invalid values fail closed at startup.
    assert_eq!(defaults.wait_timeout, std::time::Duration::from_secs(10));
    let wait =
        super::PoolConfig::from_env(|k| (k == super::ENV_POOL_WAIT_MS).then(|| "2500".to_string()))
            .expect("valid wait");
    assert_eq!(wait.wait_timeout, std::time::Duration::from_millis(2500));
    for bad in [
        "",
        "   ",
        "0",
        "-1",
        "abc",
        "1.5",
        "600001",
        "99999999999999999999",
    ] {
        let err = super::PoolConfig::from_env(|k| {
            (k == super::ENV_POOL_WAIT_MS).then(|| bad.to_string())
        })
        .expect_err("invalid pool wait must fail closed");
        assert!(err.contains(super::ENV_POOL_WAIT_MS), "{bad:?}: {err}");
    }
    let max_wait = super::PoolConfig::from_env(|k| {
        (k == super::ENV_POOL_WAIT_MS).then(|| "600000".to_string())
    })
    .expect("the upper bound is accepted");
    assert_eq!(max_wait.wait_timeout, std::time::Duration::from_mins(10));
}

#[test]
fn role_conn_pool_reuses_warm_conns_bounds_queue_and_evicts_broken() {
    let Ok(base_url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
        eprintln!("SPAWN_TEST_DATABASE_URL unset; skipping RoleConnPool PG lifecycle test");
        return;
    };
    let schema = spawn_postgres::testing::TestSchema::new("role_pool_lifecycle");
    let _owner_store = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let reader_url =
        spawn_postgres::role_url_with_passfile(&owner_in_schema, "spawn_reader", None).unwrap();

    // Observer client inspects backend PIDs and terminates idle connections.
    let mut observer = postgres::Client::connect(&base_url, postgres::NoTls).unwrap();

    let pool = super::RoleConnPool::new(
        "reads",
        zeroize::Zeroizing::new(reader_url),
        2,
        std::time::Duration::from_millis(80),
    );

    // 1. Warm reuse: two sequential checkouts reuse the exact same PG backend process.
    let pid1: i32 = {
        let conn = pool.checkout().unwrap();
        assert!(!conn.was_reused_for_test());
        conn.backend_pid().unwrap()
    };
    assert_eq!(pool.stats(), (0, 1));
    let pid2: i32 = {
        let conn = pool.checkout().unwrap();
        assert!(conn.was_reused_for_test());
        conn.backend_pid().unwrap()
    };
    assert_eq!(pid1, pid2, "sequential checkouts reuse warm connection");

    // 2. Bounded concurrency + finite queue wait timeout (503 Busy when full past wait_timeout).
    let c1 = pool.checkout().unwrap();
    let c2 = pool.checkout().unwrap();
    assert_eq!(pool.stats().0, 2);

    let err = pool
        .checkout()
        .err()
        .expect("saturated past 80ms times out");
    assert_eq!(err.status_and_message().0, 503);

    // Waiter wakes up cleanly when a slot frees before wait_timeout.
    let pool_bg = std::sync::Arc::clone(&pool);
    let waiter = std::thread::spawn(move || pool_bg.checkout().map(|c| c.backend_pid().unwrap()));
    std::thread::sleep(std::time::Duration::from_millis(20));
    drop(c2);
    let pid_waited = waiter.join().unwrap().unwrap();
    assert!(pid_waited > 0);
    drop(c1);
    assert_eq!(pool.stats().0, 0);

    // 3. Broken connection eviction + transparent 1x reconnect retry on dead backend.
    let pid_before = {
        let conn = pool.checkout().unwrap();
        conn.backend_pid().unwrap()
    };
    let terminated: bool = observer
        .query_one("select pg_terminate_backend($1)", &[&pid_before])
        .unwrap()
        .get(0);
    assert!(terminated, "observer terminated pooled reader backend");

    // First reused checkout fails on dead socket -> run_with_reader_pool_status marks it
    // broken (evicts it) and retries once on a fresh connection transparently!
    let mut called = 0usize;
    let recovered_pid = crate::serve::run_with_reader_pool_status(
        &pool,
        false,
        || -> Result<i32, String> {
            called += 1;
            let store = crate::serve::open_store()?;
            store.backend_pid().map_err(|e| e.to_string())
        },
        Result::is_err,
        |e| Err(e.to_string()),
    )
    .expect("transparent reconnect succeeds after terminating pooled backend");
    assert_eq!(called, 2, "retried once after evicting broken idle conn");
    assert_ne!(
        recovered_pid, pid_before,
        "fresh backend pid after eviction"
    );
}

fn set_remaining_read_timeout(
    stream: &UnixStream,
    deadline: std::time::Instant,
    context: &str,
    seen: &str,
) {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    assert!(
        !remaining.is_zero(),
        "timed out waiting for {context}: {seen}"
    );
    stream.set_read_timeout(Some(remaining)).unwrap();
}

fn read_uds_headers_and_first_frame(
    sock_path: &std::path::Path,
    path: &str,
    marker: &str,
) -> BufReader<UnixStream> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut stream = UnixStream::connect(sock_path).unwrap();
    set_remaining_read_timeout(&stream, deadline, &format!("status on {path}"), "");
    write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    assert!(status_line.starts_with("HTTP/1.1 200 "), "{status_line}");
    loop {
        set_remaining_read_timeout(
            reader.get_ref(),
            deadline,
            &format!("headers on {path}"),
            "",
        );
        let mut h = String::new();
        let n = reader.read_line(&mut h).unwrap();
        assert!(n > 0, "unexpected EOF reading headers for {path}");
        if h == "\r\n" {
            break;
        }
    }
    let mut seen = String::new();
    while !seen.contains(marker) {
        set_remaining_read_timeout(
            reader.get_ref(),
            deadline,
            &format!("{marker:?} on {path}"),
            &seen,
        );
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "EOF before {marker:?} on {path}: {seen}");
        seen.push_str(&line);
    }
    reader
}

fn read_uds_until(reader: &mut BufReader<UnixStream>, needle: &str) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut seen = String::new();
    while !seen.contains(needle) {
        set_remaining_read_timeout(reader.get_ref(), deadline, needle, &seen);
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "EOF before {needle:?}: {seen}");
        seen.push_str(&line);
    }
    seen
}

#[test]
fn with_write_never_replays_failed_write_and_recovers_stale_idle_before_dispatch() {
    let Ok(base_url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
        eprintln!("SPAWN_TEST_DATABASE_URL unset; skipping with_write test");
        return;
    };
    let schema = spawn_postgres::testing::TestSchema::new("pool_no_write_replay");
    let _owner = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let node_url =
        spawn_postgres::role_url_with_passfile(&owner_in_schema, "spawn_node_gateway", None)
            .unwrap();
    let mut observer = postgres::Client::connect(&base_url, postgres::NoTls).unwrap();

    let pool = super::RoleConnPool::new(
        "node",
        zeroize::Zeroizing::new(node_url),
        1,
        std::time::Duration::from_millis(200),
    );

    // Warm one connection so next checkout reuses it.
    let pid1 = super::with_write(&pool, PostgresStore::backend_pid).unwrap();
    assert_eq!(pool.stats(), (0, 1));

    // A write returning Unreachable (simulating lost commit response) must execute AT MOST ONCE.
    let mut calls = 0usize;
    let err = super::with_write(
        &pool,
        |_store| -> Result<(), spawn_core::port::StoreError> {
            calls += 1;
            Err(spawn_core::port::StoreError::Unreachable(
                "simulated lost commit response".to_string(),
            ))
        },
    )
    .expect_err("failed write must fail closed without replay");
    assert_eq!(calls, 1, "write closure must execute at most once");
    assert_eq!(err.0, 500);
    assert_eq!(pool.stats(), (0, 0), "failed write connection evicted");

    // Pre-dispatch stale socket termination: checkout_verified replaces dead idle socket
    // before invoking write closure, so write closure runs exactly once on fresh backend.
    let pid2 = super::with_write(&pool, PostgresStore::backend_pid).unwrap();
    assert_ne!(pid1, pid2);
    let killed: bool = observer
        .query_one("select pg_terminate_backend($1)", &[&pid2])
        .unwrap()
        .get(0);
    assert!(killed);

    let mut stale_write_calls = 0usize;
    let pid3 = super::with_write(&pool, |store| {
        stale_write_calls += 1;
        store.backend_pid()
    })
    .expect("pre-dispatch health check recovers before running write");
    assert_eq!(stale_write_calls, 1);
    assert_ne!(pid3, pid2);

    // Contrast: pure read helper transparently retries 1x on Unreachable reused conn.
    let mut read_calls = 0usize;
    let pid4 = super::with_read(&pool, |store| {
        read_calls += 1;
        if read_calls == 1 {
            return Err(spawn_core::port::StoreError::Unreachable(
                "transient read drop".to_string(),
            ));
        }
        store.backend_pid()
    })
    .expect("read retries once");
    assert_eq!(read_calls, 2);
    assert_ne!(pid4, pid3);
}

#[test]
fn pool_slot_drop_evicts_on_panic_and_unmarked_dead_backend_without_leaking_slot() {
    let Ok(base_url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
        eprintln!("SPAWN_TEST_DATABASE_URL unset; skipping panic/dirty eviction test");
        return;
    };
    let schema = spawn_postgres::testing::TestSchema::new("pool_panic_dirty");
    let _owner = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let reader_url =
        spawn_postgres::role_url_with_passfile(&owner_in_schema, "spawn_reader", None).unwrap();
    let mut observer = postgres::Client::connect(&base_url, postgres::NoTls).unwrap();

    let pool = super::RoleConnPool::new(
        "reads",
        zeroize::Zeroizing::new(reader_url),
        1,
        std::time::Duration::from_millis(200),
    );

    let pid1 = super::with_read(&pool, PostgresStore::backend_pid).unwrap();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = super::with_write(
            &pool,
            |_store| -> Result<(), spawn_core::port::StoreError> {
                panic!("simulated panic while holding pooled conn");
            },
        );
    }));
    assert!(panicked.is_err());
    assert_eq!(pool.stats(), (0, 0), "panicking slot must not enter idle");
    assert_eq!(pool.open_conns(), 0, "panicking slot closed PG socket");

    let pid2 = {
        let conn = pool.checkout().unwrap();
        let pid = conn.backend_pid().unwrap();
        assert_ne!(pid, pid1);
        let killed: bool = observer
            .query_one("select pg_terminate_backend($1)", &[&pid])
            .unwrap()
            .get(0);
        assert!(killed);
        // Drop WITHOUT calling mark_broken(): Drop health probe must evict dead backend.
        pid
    };
    assert_eq!(pool.stats(), (0, 0), "dead backend evicted on drop");
    assert_eq!(pool.open_conns(), 0);
    let pid3 = pool.checkout().unwrap().backend_pid().unwrap();
    assert_ne!(pid3, pid2);
}

#[test]
fn broken_slot_eviction_closes_socket_before_waking_waiter() {
    let Ok(base_url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
        eprintln!("SPAWN_TEST_DATABASE_URL unset; skipping eviction order test");
        return;
    };
    let schema = spawn_postgres::testing::TestSchema::new("pool_evict_order");
    let _owner = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let reader_url =
        spawn_postgres::role_url_with_passfile(&owner_in_schema, "spawn_reader", None).unwrap();

    let pool = super::RoleConnPool::new(
        "reads",
        zeroize::Zeroizing::new(reader_url),
        1,
        std::time::Duration::from_secs(2),
    );
    for _ in 0..8 {
        let conn = pool.checkout().unwrap();
        let pid_old = conn.backend_pid().unwrap();
        let pool_waiter = std::sync::Arc::clone(&pool);
        let waiter = std::thread::spawn(move || {
            let next = pool_waiter.checkout().unwrap();
            next.backend_pid().unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(15));
        conn.mark_broken();
        drop(conn);
        let pid_new = waiter.join().unwrap();
        assert_ne!(pid_new, pid_old);
        assert_eq!(
            pool.peak_open_conns(),
            1,
            "broken socket must close before waiter opens replacement"
        );
    }
    assert_eq!(pool.stats(), (0, 1));
    assert_eq!(pool.open_conns(), 1);
}

#[test]
fn uds_four_concurrent_streams_under_reads_one_events_two_do_not_starve_reads() {
    let Ok(base_url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
        eprintln!("SPAWN_TEST_DATABASE_URL unset; skipping UDS stream starvation test");
        return;
    };
    let dir = Scratch::new("uds-streams-no-starve");
    let sock_path = dir.0.join("core.sock");
    let cas_root = dir.0.join("cas");
    let _cas = Store::open(&cas_root).unwrap();

    let schema = spawn_postgres::testing::TestSchema::new("ipc_stream_pool");
    let store = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
    let urls = RoleUrls::from_owner(&owner_in_schema).unwrap();

    let config = super::PoolConfig {
        reads: 1,
        writes: 1,
        node: 1,
        events: 2,
        wait_timeout: std::time::Duration::from_millis(400),
    };
    let (_server, pools) =
        super::spawn_ipc_server_with_config(sock_path.clone(), urls, cas_root, None, config)
            .unwrap();

    // 4 simultaneous UDS long-lived streams exceed both reads=1 and events=2!
    let mut n1 =
        read_uds_headers_and_first_frame(&sock_path, "/ipc/v1/events", "\"type\":\"ready\"");
    let mut n2 =
        read_uds_headers_and_first_frame(&sock_path, "/ipc/v1/events", "\"type\":\"ready\"");
    let mut s1 = read_uds_headers_and_first_frame(&sock_path, "/api/stream", "event: ready\n");
    let mut s2 = read_uds_headers_and_first_frame(&sock_path, "/api/stream", "event: ready\n");

    assert_eq!(
        pools.reader.stats().0,
        0,
        "streams must release READS_POOL immediately after catch-up"
    );

    // Concurrent normal reads succeed cleanly without starving on READS_POOL=1.
    for _ in 0..8 {
        let (st, _, _) = exchange_raw(
            &sock_path,
            b"GET /ipc/v1/hello HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(st, 200);
        let (st, _, _) = exchange_raw(
            &sock_path,
            b"GET /api/overview HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert_eq!(st, 200);
    }

    // Live event fans out to all 4 UDS streams through the single shared hub.
    let live_id = EventLog::append(
        &store,
        NewEvent {
            agent_id: AgentId::new("agent_uds_fanout").unwrap(),
            session_id: SessionId::new("session_uds_fanout").unwrap(),
            execution_id: None,
            source: spawn_core::event::Source::Bridge,
            source_event_id: Some("uds-fanout-1".to_string()),
            kind: EventKind::MessageReceived {},
        },
    )
    .unwrap()
    .record
    .position
    .0;
    let ndjson_needle = format!("\"id\":{live_id}");
    let sse_id_needle = format!("id: {live_id}\n");
    for ndjson in [&mut n1, &mut n2] {
        let seen = read_uds_until(ndjson, &ndjson_needle);
        assert!(seen.contains("\"session_uds_fanout\""), "{seen}");
    }
    for sse in [&mut s1, &mut s2] {
        let seen = read_uds_until(sse, "\"session_uds_fanout\"");
        assert!(seen.contains(&sse_id_needle), "{seen}");
    }

    drop((n1, n2, s1, s2));
    // Trigger one quiet publish/write failure check or wait briefly for idle listener release.
    EventLog::append(
        &store,
        NewEvent {
            agent_id: AgentId::new("agent_uds_fanout").unwrap(),
            session_id: SessionId::new("session_uds_fanout").unwrap(),
            execution_id: None,
            source: spawn_core::event::Source::Bridge,
            source_event_id: Some("uds-fanout-close-probe".to_string()),
            kind: EventKind::MessageReceived {},
        },
    )
    .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while pools.events.stats().0 != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert_eq!(pools.reader.stats().0, 0);
    assert_eq!(
        pools.events.stats().0,
        0,
        "idle shared hub listener must release events pool slot"
    );
}

/// A client taken before a drain is owed one answer: its request, read
/// after the stop, is answered with `Connection: close`, a request after
/// it is not read, and the drain's wait sees the client until then.
#[test]
fn a_client_taken_before_the_drain_is_answered_once_with_connection_close() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::admit::Admissions;

    let dir = Scratch::new("drain-owed");
    let nowhere = "postgres://nobody@127.0.0.1:1/none".to_string();
    let state = Arc::new(IpcState::with_config(
        RoleUrls::from_explicit(nowhere.clone(), nowhere.clone(), nowhere),
        dir.0.join("cas"),
        None,
        super::PoolConfig::default(),
    ));
    let shutdown = Arc::new(AtomicBool::new(false));
    let (mut client, taken) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let owed = Admissions::owe(&state.admissions);
    // The stop lands after the accept, before the request is read.
    shutdown.store(true, Ordering::Release);
    let (serving, stop) = (Arc::clone(&state), Arc::clone(&shutdown));
    let connection = std::thread::spawn(move || super::handle_client(taken, &serving, &stop, owed));
    assert!(
        !state.admissions.wait_idle(Duration::from_millis(50)),
        "the owed answer is waited for"
    );
    client
        .write_all(
            b"GET /ipc/v1/no-such-route HTTP/1.1\r\nHost: core\r\n\r\n\
              GET /ipc/v1/after-the-stop HTTP/1.1\r\nHost: core\r\n\r\n",
        )
        .unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    assert_eq!(answer.matches("HTTP/1.1 ").count(), 1, "{answer}");
    assert!(
        answer.starts_with("HTTP/1.1 404 ") && answer.contains("\r\nConnection: close\r\n"),
        "{answer}"
    );
    connection.join().expect("no panic");
    assert!(state.admissions.wait_idle(Duration::from_secs(1)));
}

/// One core per socket path: a core serving the socket systemd passed
/// holds the path's lock, so one started beside it without `LISTEN_FDS`
/// binds nothing and publishes nothing over the path; the socket file left
/// once both are gone stays until removed; and a core that bound the path
/// refuses the lock to an inherited start.
#[test]
fn one_core_owns_a_socket_path_whether_it_bound_it_or_systemd_passed_it() {
    use std::os::unix::net::UnixListener;

    use super::own_socket_path;

    let dir = Scratch::new("owner");
    let sock_path = dir.0.join("core.sock");
    let systemd = UnixListener::bind(&sock_path).unwrap();
    let inherited = own_socket_path(&sock_path).expect("the inherited core's lock");
    let refused = bind_uds(&sock_path, |_| Ok(())).expect_err("a second core beside it");
    assert!(refused.contains("another spawn core holds"), "{refused}");
    let _client = UnixStream::connect(&sock_path).unwrap();
    systemd.set_nonblocking(true).unwrap();
    assert!(
        systemd.accept().is_ok(),
        "the path is still the socket systemd passed"
    );
    drop(inherited);
    drop(systemd);
    wait_ipc_lock_ghost(&sock_path);
    wait_ipc_listener_ghost(&sock_path);
    // The socket file left behind is never removed by a core: it stays until
    // the owner removes it.
    let refused = bind_uds(&sock_path, |_| Ok(())).expect_err("a socket file left behind");
    assert_leftover_socket_refused(&refused);
    assert!(sock_path.exists(), "the file left behind stays");
    std::fs::remove_file(&sock_path).unwrap();
    wait_ipc_lock_ghost(&sock_path);
    let (_bound, _held, _, ()) =
        bind_uds(&sock_path, |_| Ok(())).expect("free once the first core is gone");
    let refused = own_socket_path(&sock_path).expect_err("held by the core that bound it");
    assert!(refused.contains("another spawn core holds"), "{refused}");
}

/// Between two cores systemd's socket unit listens on the path and nobody
/// holds its lock: a core started then without `LISTEN_FDS` takes the lock
/// but binds and publishes nothing over the path, which stays the socket
/// unit's (it connected to nothing to find out). Once nobody listens, the
/// file left behind still stays until the owner removes it.
#[test]
fn a_socket_listening_on_the_path_without_its_lock_is_never_bound_over() {
    use std::os::unix::net::UnixListener;

    let dir = Scratch::new("listening");
    let sock_path = dir.0.join("core.sock");
    let systemd = UnixListener::bind(&sock_path).unwrap();
    systemd.set_nonblocking(true).unwrap();
    let refused = bind_uds(&sock_path, |_| Ok(())).expect_err("the socket unit listens there");
    assert!(refused.contains("a socket listens on"), "{refused}");
    assert!(systemd.accept().is_err(), "the check connected to nothing");
    let _client = UnixStream::connect(&sock_path).unwrap();
    assert!(
        systemd.accept().is_ok(),
        "the path is still the socket unit's"
    );
    let files: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        !files
            .iter()
            .any(|file| file.to_string_lossy().contains(".tmp.")),
        "nothing bound beside it: {files:?}"
    );
    drop(systemd);
    wait_ipc_lock_ghost(&sock_path);
    wait_ipc_listener_ghost(&sock_path);
    let refused =
        bind_uds(&sock_path, |_| Ok(())).expect_err("the file left behind is not removed");
    assert_leftover_socket_refused(&refused);
    assert!(sock_path.exists(), "the file left behind stays");
    std::fs::remove_file(&sock_path).unwrap();
    wait_ipc_lock_ghost(&sock_path);
    let (_bound, _held, _, ()) =
        bind_uds(&sock_path, |_| Ok(())).expect("bound once the owner removed it");
}

/// Another spelling of the same path (a `./` in it, a `..` in it, or a
/// symlink to its directory) finds the socket listening there: the
/// self-bound start refuses, and the listener keeps its path.
#[test]
fn a_listening_socket_is_found_under_another_spelling_of_its_path() {
    use std::os::unix::net::UnixListener;

    let dir = Scratch::new("alias");
    let real = dir.0.join("run");
    std::fs::create_dir_all(&real).unwrap();
    let sock_path = real.join("core.sock");
    let systemd = UnixListener::bind(&sock_path).unwrap();
    systemd.set_nonblocking(true).unwrap();
    let link = dir.0.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    for alias in [
        real.join(".").join("core.sock"),
        dir.0.join("run").join("..").join("run").join("core.sock"),
        link.join("core.sock"),
    ] {
        // Every spelling resolves to the same `<run>/core.sock.lock`; drain
        // an inherited-OFD ghost from a sibling git fork before re-probing.
        wait_ipc_lock_ghost(&alias);
        let refused = bind_uds(&alias, |_| Ok(())).expect_err("the same path, spelled otherwise");
        assert!(
            refused.contains("a socket listens on"),
            "{alias:?}: {refused}"
        );
    }
    let _client = UnixStream::connect(&sock_path).unwrap();
    assert!(systemd.accept().is_ok(), "the path is still the listener's");
}

/// A socket bound at the path after the check, before this start publishes
/// its own (as systemd may bind it, taking no lock), is kept: the start
/// publishes with a hard link, which fails rather than replace it, and its
/// temporary socket goes.
#[test]
fn a_socket_bound_at_the_path_during_a_start_is_never_replaced() {
    use std::os::unix::net::UnixListener;

    let dir = Scratch::new("race");
    let sock_path = dir.0.join("core.sock");
    let mut late = None;
    let refused = bind_uds(&sock_path, |_| {
        late = Some(UnixListener::bind(&sock_path).unwrap());
        Ok(())
    })
    .expect_err("a socket bound meanwhile");
    assert!(refused.contains("during this start"), "{refused}");
    let late = late.expect("bound before publication");
    late.set_nonblocking(true).unwrap();
    let _client = UnixStream::connect(&sock_path).unwrap();
    assert!(
        late.accept().is_ok(),
        "the path is still the late listener's"
    );
    let files: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        !files
            .iter()
            .any(|file| file.to_string_lossy().contains(".tmp.")),
        "the temporary socket is gone: {files:?}"
    );
}

/// An `--ipc` core with no database, for the drain tests.
fn drain_state(dir: &Scratch) -> std::sync::Arc<IpcState> {
    let nowhere = "postgres://nobody@127.0.0.1:1/none".to_string();
    std::sync::Arc::new(IpcState::with_config(
        RoleUrls::from_explicit(nowhere.clone(), nowhere.clone(), nowhere),
        dir.0.join("cas"),
        None,
        super::PoolConfig::default(),
    ))
}

/// A request the parser refuses, keep-alive by itself (no
/// `Idempotency-Key`), as a connection's owed first one during a drain: it
/// is answered once, with `Connection: close`, counted while it is.
#[test]
fn an_unreadable_first_request_during_a_drain_is_answered_with_connection_close() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::admit::Admissions;

    let dir = Scratch::new("drain-owed-error");
    let state = drain_state(&dir);
    let shutdown = Arc::new(AtomicBool::new(false));
    let (mut client, taken) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let owed = Admissions::owe(&state.admissions);
    shutdown.store(true, Ordering::Release);
    let (serving, stop) = (Arc::clone(&state), Arc::clone(&shutdown));
    let connection = std::thread::spawn(move || super::handle_client(taken, &serving, &stop, owed));
    assert!(
        !state.admissions.wait_idle(Duration::from_millis(50)),
        "the owed answer is waited for"
    );
    client
        .write_all(
            b"POST /ipc/v1/anything HTTP/1.1\r\nHost: core\r\nContent-Length: 0\r\n\r\n\
              GET /ipc/v1/after-the-stop HTTP/1.1\r\nHost: core\r\n\r\n",
        )
        .unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    assert_eq!(answer.matches("HTTP/1.1 ").count(), 1, "{answer}");
    assert!(
        answer.starts_with("HTTP/1.1 400 ") && answer.contains("\r\nConnection: close\r\n"),
        "{answer}"
    );
    connection.join().expect("no panic");
    assert!(state.admissions.wait_idle(Duration::from_secs(1)));
}

/// On a kept-alive connection, a request the parser refuses that comes
/// while the connection waits for it, after the stop, is not admitted:
/// nothing is written, and the connection closes.
#[test]
fn an_unreadable_request_on_a_kept_alive_connection_after_the_stop_is_not_answered() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::admit::Admissions;

    let dir = Scratch::new("drain-kept-error");
    let state = drain_state(&dir);
    let shutdown = Arc::new(AtomicBool::new(false));
    let (client, taken) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let owed = Admissions::owe(&state.admissions);
    let (serving, stop) = (Arc::clone(&state), Arc::clone(&shutdown));
    let connection = std::thread::spawn(move || super::handle_client(taken, &serving, &stop, owed));
    let mut writer = client.try_clone().unwrap();
    let mut reader = BufReader::new(client);
    writer
        .write_all(b"GET /ipc/v1/no-such-route HTTP/1.1\r\nHost: core\r\n\r\n")
        .unwrap();
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>().unwrap();
        }
        head.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body).unwrap();
    assert!(
        head.starts_with("HTTP/1.1 404 ") && head.contains("\r\nConnection: keep-alive\r\n"),
        "kept alive before the stop: {head}"
    );
    // The connection now waits for its next request; the stop lands, then
    // a request the parser refuses.
    std::thread::sleep(Duration::from_millis(200));
    shutdown.store(true, Ordering::Release);
    let _ = writer
        .write_all(b"POST /ipc/v1/anything HTTP/1.1\r\nHost: core\r\nContent-Length: 0\r\n\r\n");
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);
    assert!(rest.is_empty(), "{:?}", String::from_utf8_lossy(&rest));
    connection.join().expect("no panic");
    assert!(state.admissions.wait_idle(Duration::from_secs(1)));
}

/// What is at the path and is not a socket (a regular file, a symlink) is
/// refused and left exactly as it is.
#[test]
fn a_path_that_is_not_a_socket_is_refused_and_left_as_it_is() {
    let dir = Scratch::new("not-a-socket");
    let file = dir.0.join("core.sock");
    std::fs::write(&file, "the owner's notes\n").unwrap();
    let refused = bind_uds(&file, |_| Ok(())).expect_err("a regular file");
    assert!(refused.contains("is not a socket"), "{refused}");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "the owner's notes\n"
    );
    let target = dir.0.join("elsewhere");
    std::fs::write(&target, "kept\n").unwrap();
    let link = dir.0.join("link.sock");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let refused = bind_uds(&link, |_| Ok(())).expect_err("a symlink");
    assert!(refused.contains("is not a socket"), "{refused}");
    assert_eq!(std::fs::read_link(&link).unwrap(), target);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept\n");
}

/// A listener bound at a relative name (its directory unknown to this core)
/// at the path is refused as listening, and keeps accepting.
#[test]
fn a_listener_bound_at_a_relative_name_is_refused_and_keeps_accepting() {
    use std::os::unix::net::UnixListener;

    let dir = Scratch::new("relative");
    // A name of its own: a relative name counts by its file name alone, and
    // the tests beside this one bind `core.sock`.
    let sock_path = dir.0.join("relative-core.sock");
    // The same file, named relative to this process's directory (`..`
    // follows the real parent, hence the resolved directory): up to the
    // root, then down, with no change of directory, which the tests share.
    let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let mut relative = PathBuf::new();
    for _ in cwd.components().skip(1) {
        relative.push("..");
    }
    relative.push(sock_path.strip_prefix("/").unwrap());
    let systemd = UnixListener::bind(&relative).unwrap();
    systemd.set_nonblocking(true).unwrap();
    let refused = bind_uds(&sock_path, |_| Ok(())).expect_err("listened on, by a relative name");
    assert!(refused.contains("a socket listens on"), "{refused}");
    let _client = UnixStream::connect(&sock_path).unwrap();
    assert!(systemd.accept().is_ok(), "the listener keeps its path");
}

/// A socket file nobody listens on is never removed by a start: not one
/// there before it, and not one put there during it (the hard link fails
/// rather than replace it).
#[test]
fn a_socket_file_left_at_the_path_is_never_removed_by_a_start() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixListener;

    let id = |path: &std::path::Path| {
        let meta = std::fs::symlink_metadata(path).unwrap();
        (meta.dev(), meta.ino())
    };
    let dir = Scratch::new("left-behind");
    let sock_path = dir.0.join("core.sock");
    drop(UnixListener::bind(&sock_path).unwrap());
    wait_ipc_listener_ghost(&sock_path);
    let before = id(&sock_path);
    let refused = bind_uds(&sock_path, |_| Ok(())).expect_err("a socket file left behind");
    assert_leftover_socket_refused(&refused);
    assert_eq!(id(&sock_path), before, "the same file stays");

    let during = dir.0.join("during.sock");
    let refused = bind_uds(&during, |_| {
        drop(UnixListener::bind(&during).unwrap());
        Ok(())
    })
    .expect_err("a socket file put there during the start");
    assert!(refused.contains("during this start"), "{refused}");
    let after = id(&during);
    wait_ipc_lock_ghost(&during);
    wait_ipc_listener_ghost(&during);
    let refused = bind_uds(&during, |_| Ok(())).expect_err("still left alone");
    assert_leftover_socket_refused(&refused);
    assert_eq!(id(&during), after, "the same file stays");
}

/// A start whose setup fails (`before_publish`: a thread that would not
/// start, say) publishes nothing: no socket at the path, no temporary one
/// beside it, and the next start binds.
#[test]
fn a_start_whose_setup_fails_leaves_no_socket_behind() {
    let dir = Scratch::new("setup-fails");
    let sock_path = dir.0.join("core.sock");
    let refused = bind_uds(&sock_path, |_| {
        Err::<(), _>("watcher thread failed".to_string())
    })
    .expect_err("the setup failed");
    assert_eq!(refused, "watcher thread failed");
    assert!(
        std::fs::symlink_metadata(&sock_path).is_err(),
        "nothing published"
    );
    let files: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        !files
            .iter()
            .any(|file| file.to_string_lossy().contains(".tmp.")),
        "the temporary socket is gone: {files:?}"
    );
    wait_ipc_lock_ghost(&sock_path);
    let (_bound, _held, _, ()) = bind_uds(&sock_path, |_| Ok(())).expect("the next start binds");
}

/// While `<sock>.systemd` says `spawn-core.socket` owns the path, a start
/// binds nothing there, and a core at its exit removes nothing there; nor
/// does it remove a socket that replaced its own.
#[test]
fn a_path_its_socket_unit_owns_is_never_bound_or_emptied() {
    use std::os::unix::net::UnixListener;

    use super::{remove_published, socket_unit_marker};

    let dir = Scratch::new("unit-marker");
    let sock_path = dir.0.join("core.sock");
    let marker = dir.0.join("core.sock.systemd");
    assert_eq!(
        socket_unit_marker(&sock_path).unwrap(),
        std::fs::canonicalize(&dir.0)
            .unwrap()
            .join("core.sock.systemd")
    );
    std::fs::write(&marker, "").unwrap();
    let refused = bind_uds(&sock_path, |_| Ok(())).expect_err("the socket unit's path");
    assert!(
        refused.contains("spawn-core.socket owns") && refused.contains("core.sock.systemd"),
        "{refused}"
    );
    assert!(
        std::fs::symlink_metadata(&sock_path).is_err(),
        "nothing bound there"
    );
    std::fs::remove_file(&marker).unwrap();

    wait_ipc_lock_ghost(&sock_path);
    let (listener, held, published, ()) = bind_uds(&sock_path, |_| Ok(())).expect("no marker");
    std::fs::write(&marker, "").unwrap();
    remove_published(&sock_path, published);
    assert!(sock_path.exists(), "the socket unit owns the path now");
    std::fs::remove_file(&marker).unwrap();

    std::fs::remove_file(&sock_path).unwrap();
    let replacement = UnixListener::bind(&sock_path).unwrap();
    remove_published(&sock_path, published);
    assert!(sock_path.exists(), "another socket at the path stays");
    replacement.set_nonblocking(true).unwrap();
    let _client = UnixStream::connect(&sock_path).unwrap();
    assert!(replacement.accept().is_ok(), "and keeps its listener");
    drop((listener, held));
}

/// A core removes its socket at exit while it still holds `<sock>.lock`:
/// `spawn-core.socket`'s `ExecStartPre=` (`flock -n` on that lock) fails
/// until the core is gone, so the socket unit never publishes its socket
/// while a core may still remove one.
#[test]
fn the_socket_units_lock_is_refused_until_a_core_has_removed_its_socket() {
    use rustix::fs::{FlockOperation, flock};
    use rustix::io::Errno;

    use super::remove_published;

    let dir = Scratch::new("exit-lock");
    let sock_path = dir.0.join("core.sock");
    let (listener, held, published, ()) = bind_uds(&sock_path, |_| Ok(())).unwrap();
    let unit = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.0.join("core.sock.lock"))
        .unwrap();
    let try_lock = || flock(&unit, FlockOperation::NonBlockingLockExclusive);
    assert_eq!(try_lock(), Err(Errno::WOULDBLOCK), "the core holds it");
    remove_published(&sock_path, published);
    assert!(
        std::fs::symlink_metadata(&sock_path).is_err(),
        "its own socket removed"
    );
    assert_eq!(
        try_lock(),
        Err(Errno::WOULDBLOCK),
        "held until the core exits"
    );
    drop((listener, held));
    wait_ipc_lock_ghost(&sock_path);
    try_lock().expect("free once the core is gone");
    flock(&unit, FlockOperation::Unlock).unwrap();
    let (_bound, _held, _, ()) = bind_uds(&sock_path, |_| Ok(())).expect("a new core binds");
}
