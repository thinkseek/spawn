#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use spawn_cas::{NS_ARTIFACTS, Store};
use zeroize::Zeroizing;

use super::routes::{PgRole, PoolKind, canonical_ipc_routes};
use super::{
    PoolConfig, RoleConnPool, RoleUrls, ServePools, bind_uds, dispatch_ipc_with_pools_for_test,
    spawn_ipc_server, spawn_ipc_server_with_config, verify_peer_uid,
};
use crate::serve::tests::short_uds_sock_dir;

fn ipc_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../spawn-core/testdata/spawn-ipc-v1")
}

fn exchange_raw(sock: &Path, raw: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = UnixStream::connect(sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw).unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    let (mut head, mut status, mut cl) = (String::new(), 0_u16, 0_usize);
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if status == 0 {
            status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        } else if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            cl = v.trim().parse().unwrap();
        }
        head.push_str(&line);
    }
    let mut body = vec![0_u8; cl];
    if cl > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    (status, head, body)
}

#[test]
fn ipc_golden_routes_pools_uds_permissions_and_cas_bridge() {
    let routes_json: Value =
        serde_json::from_slice(&std::fs::read(ipc_fixture_dir().join("routes.json")).unwrap())
            .unwrap();
    let golden = routes_json["routes"].as_array().unwrap();
    let impl_routes = canonical_ipc_routes();
    assert_eq!(impl_routes.len(), golden.len());

    let expected: BTreeSet<_> = golden
        .iter()
        .map(|e| {
            let role = e["pg_role"].as_str().unwrap();
            assert!(role != "owner" && role != "spawn_supervisor");
            (
                e["method"].as_str().unwrap(),
                e["pattern"].as_str().unwrap(),
                e["pool"].as_str().unwrap(),
                role,
                e["idempotency_key"].as_bool().unwrap(),
            )
        })
        .collect();
    let actual: BTreeSet<_> = impl_routes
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
    assert_eq!(actual, expected);
    assert_ne!(PgRole::Reader.as_str(), "owner");
    assert_eq!(PoolKind::Node.as_str(), "node");

    let pools = routes_json["pools"].as_object().unwrap();
    assert_eq!(pools["reads"], super::READS_POOL_SIZE);
    assert_eq!(pools["writes"], super::WRITES_POOL_SIZE);
    assert_eq!(pools["node"], super::NODE_POOL_SIZE);
    assert_eq!(pools["events"], super::EVENTS_POOL_SIZE);

    let dir = short_uds_sock_dir("ipc-bind");
    let sock = dir.join("nested").join("core.sock");
    let (listener, _lock, _, ()) = bind_uds(&sock, |_| Ok(())).unwrap();
    assert_eq!(
        std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(dir.join("nested"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let _cli = UnixStream::connect(&sock).unwrap();
    let (srv, _) = listener.accept().unwrap();
    verify_peer_uid(&srv).unwrap();

    let cas_root = dir.join("cas");
    let store = Store::open(&cas_root).unwrap();
    let digest = store
        .put_bytes(NS_ARTIFACTS, b"spawn-ipc-v1 cas bytes")
        .unwrap();
    let ipc_sock = dir.join("ipc.sock");
    let urls = RoleUrls::from_explicit(
        "postgres://spawn_reader@127.0.0.1:1/spawn".into(),
        "postgres://spawn_human@127.0.0.1:1/spawn".into(),
        "postgres://spawn_node_gateway@127.0.0.1:1/spawn".into(),
    );
    let _srv = spawn_ipc_server(ipc_sock.clone(), urls, cas_root.clone(), None).unwrap();
    let req_body =
        json!({"action": "stat", "namespace": NS_ARTIFACTS, "digest": digest.to_string()})
            .to_string();
    let raw = format!(
        "POST /ipc/v1/node/cas HTTP/1.1\r\nHost: localhost\r\nIdempotency-Key: k1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{req_body}",
        req_body.len()
    );
    let (st, _, body) = exchange_raw(&ipc_sock, raw.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["status"], "ok");
}

#[test]
fn ipc_pool_reuse_eviction_and_end_to_end_pg_routes() {
    let schema = spawn_postgres::testing::TestSchema::new("ipc_matrix");
    let _store = schema.store();
    let owner = spawn_postgres::testing::common::schema_url(&schema);
    let reader_url = spawn_postgres::role_url_with_passfile(&owner, "spawn_reader", None).unwrap();

    let pool = RoleConnPool::new(
        "reads",
        Zeroizing::new(reader_url),
        2,
        Duration::from_millis(200),
    );
    let c1 = pool.checkout().unwrap();
    assert!(!c1.was_reused_for_test());
    assert_eq!(pool.stats(), (1, 0));
    assert_eq!(pool.open_conns(), 1);
    drop(c1);
    let c2 = pool.checkout().unwrap();
    assert!(c2.was_reused_for_test());
    assert_eq!(pool.peak_open_conns(), 1);
    let s1 = pool.try_acquire_slot().unwrap();
    assert!(pool.try_acquire_slot().is_none());
    drop((c2, s1));

    let dir = short_uds_sock_dir("ipc-pg");
    let sock = dir.join("pg.sock");
    let urls = RoleUrls::from_owner(&owner).unwrap();
    let cfg = PoolConfig {
        reads: 2,
        writes: 1,
        node: 1,
        events: 1,
        wait_timeout: Duration::from_secs(2),
    };
    let _srv =
        spawn_ipc_server_with_config(sock.clone(), urls, dir.join("cas"), None, cfg).unwrap();
    let (st, _, _) = exchange_raw(
        &sock,
        b"GET /api/overview HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(st, 200);

    let serve_pools = ServePools::from_serve_env(Some(&owner), None, cfg)
        .unwrap()
        .unwrap();
    let (status, _) = dispatch_ipc_with_pools_for_test(
        Arc::clone(&serve_pools),
        "GET",
        "/api/overview",
        "",
        vec![],
    );
    assert_eq!(status, 200);
}

#[test]
fn ipc_pool_zero_io_return_idle_probe_and_dead_eviction() {
    let schema = spawn_postgres::testing::TestSchema::new("ipc_pool_evict");
    let admin_store = schema.store();
    let owner = spawn_postgres::testing::common::schema_url(&schema);
    let reader_url = spawn_postgres::role_url_with_passfile(&owner, "spawn_reader", None).unwrap();

    let pool = RoleConnPool::new(
        "reads",
        Zeroizing::new(reader_url),
        2,
        Duration::from_millis(200),
    );

    // 1. Fresh checkout + zero-I/O return + reuse keeps the same live backend PID.
    let c1 = pool.checkout_verified().unwrap();
    assert!(!c1.is_closed());
    let pid1 = c1.backend_pid().unwrap();
    drop(c1);
    let c2 = pool.checkout_verified().unwrap();
    assert!(c2.was_reused_for_test());
    assert_eq!(c2.backend_pid().unwrap(), pid1);
    assert_eq!(pool.open_conns(), 1);
    assert_eq!(pool.peak_open_conns(), 1);

    // 2. Closed connection is evicted by PoolSlot::drop via zero-I/O is_closed() even without mark_broken().
    let mut admin = postgres::Client::connect(&owner, postgres::NoTls).unwrap();
    admin
        .execute("select pg_terminate_backend($1, 5000)", &[&pid1])
        .unwrap();
    assert!(c2.backend_pid().is_err());
    assert!(c2.is_closed());
    drop(c2);
    assert_eq!(pool.stats(), (0, 0));
    assert_eq!(pool.open_conns(), 0);

    // 3. Freshly idle (<30s) connection terminated server-side is evicted and retried by with_read().
    let c3 = pool.checkout_verified().unwrap();
    let pid3 = c3.backend_pid().unwrap();
    drop(c3);
    admin
        .execute("select pg_terminate_backend($1, 5000)", &[&pid3])
        .unwrap();
    let pid_after_retry =
        super::with_read(&pool, spawn_postgres::PostgresStore::backend_pid).unwrap();
    assert_ne!(pid_after_retry, pid3);
    assert_eq!(pool.stats(), (0, 1));

    // 4. Connection aged past IDLE_VERIFY_AFTER is probed on checkout_verified() and replaced if dead.
    admin
        .execute("select pg_terminate_backend($1, 5000)", &[&pid_after_retry])
        .unwrap();
    pool.age_idle_for_test(Duration::from_mins(1));
    let c4 = pool.checkout_verified().unwrap();
    assert!(!c4.was_reused_for_test());
    let pid4 = c4.backend_pid().unwrap();
    assert_ne!(pid4, pid_after_retry);
    drop(c4);

    // 5. with_write() probes freshly idle (<30s) connections and reconnects if killed server-side.
    admin
        .execute("select pg_terminate_backend($1, 5000)", &[&pid4])
        .unwrap();
    let pid5 = super::with_write(&pool, spawn_postgres::PostgresStore::backend_pid).unwrap();
    assert_ne!(pid5, pid4);
    assert_eq!(pool.stats(), (0, 1));

    // 6. PoolSlot::ensure_connected() probes aged idle slots directly (serve.rs open_store path).
    admin
        .execute("select pg_terminate_backend($1, 5000)", &[&pid5])
        .unwrap();
    pool.age_idle_for_test(Duration::from_mins(1));
    let mut slot = pool.acquire().unwrap();
    let pid6 = slot.ensure_connected().unwrap().backend_pid().unwrap();
    assert!(!slot.was_reused());
    assert_ne!(pid6, pid5);
    drop((slot, admin_store));
}

#[test]
fn ipc_crlf_line_cap_and_connection_ceiling_are_bounded() {
    let dir = short_uds_sock_dir("ipc-hardening");
    let sock = dir.join("ipc.sock");
    let urls = RoleUrls::from_explicit(
        "postgres://spawn_reader@127.0.0.1:1/spawn".into(),
        "postgres://spawn_human@127.0.0.1:1/spawn".into(),
        "postgres://spawn_node_gateway@127.0.0.1:1/spawn".into(),
    );
    let _srv = spawn_ipc_server(sock.clone(), urls, dir.join("cas"), None).unwrap();
    let mut raw = b"GET /".to_vec();
    raw.extend_from_slice(&vec![b'a'; 9000]);
    let (st, _, _) = exchange_raw(&sock, &raw);
    assert_eq!(st, 400);

    let admissions = Arc::new(super::admit::Admissions::default());
    let mut leases = Vec::new();
    for _ in 0..super::admit::MAX_IPC_CONNECTIONS {
        leases.push(super::admit::Admissions::connect(&admissions).expect("under cap"));
    }
    assert!(super::admit::Admissions::connect(&admissions).is_none());
    leases.pop();
    assert!(super::admit::Admissions::connect(&admissions).is_some());
}

#[test]
fn ipc_viewer_role_cannot_post_api_mutations() {
    let dir = short_uds_sock_dir("ipc-viewer");
    let sock = dir.join("ipc.sock");
    let urls = RoleUrls::from_explicit(
        "postgres://spawn_reader@127.0.0.1:1/spawn".into(),
        "postgres://spawn_human@127.0.0.1:1/spawn".into(),
        "postgres://spawn_node_gateway@127.0.0.1:1/spawn".into(),
    );
    let _srv = spawn_ipc_server(sock.clone(), urls, dir.join("cas"), None).unwrap();
    for path in ["/api/master/message", "/api/missions/1/pause"] {
        let raw = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nX-Spawn-Role: viewer\r\nIdempotency-Key: k1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        let (st, _, body) = exchange_raw(&sock, raw.as_bytes());
        assert_eq!(st, 403, "{path}: {}", String::from_utf8_lossy(&body));
    }
    let get = "GET /api/overview HTTP/1.1\r\nHost: localhost\r\nX-Spawn-Role: viewer\r\nConnection: close\r\n\r\n";
    let (st, _, _) = exchange_raw(&sock, get.as_bytes());
    assert_ne!(st, 403);
    let logout = "POST /api/auth/logout HTTP/1.1\r\nHost: localhost\r\nX-Spawn-Role: viewer\r\nIdempotency-Key: k1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    let (st, _, _) = exchange_raw(&sock, logout.as_bytes());
    assert_eq!(st, 404);
}

#[test]
fn ipc_principal_rejects_expired_viewer_tokens_and_unknown_roles() {
    use super::routes::ipc_agent_principal;
    use crate::serve::auth_token::AuthPrincipal;
    let req = |headers: Vec<(&str, &str)>| super::http::IpcRequest {
        method: "GET".into(),
        path: "/api/stream".into(),
        query: String::new(),
        headers: headers
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.into()))
            .collect(),
        idempotency_key: None,
        body: Vec::new(),
        close: false,
    };
    assert_eq!(
        ipc_agent_principal(&req(vec![])),
        Ok(AuthPrincipal::LocalOwner)
    );
    assert_eq!(
        ipc_agent_principal(&req(vec![("x-spawn-role", "admin")])),
        Ok(AuthPrincipal::LocalOwner)
    );
    assert!(ipc_agent_principal(&req(vec![("x-spawn-role", "root")])).is_err());
    assert_eq!(
        ipc_agent_principal(&req(vec![("x-spawn-role", "viewer")])),
        Ok(AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: i64::MAX
        })
    );
    assert_eq!(
        ipc_agent_principal(&req(vec![("x-spawn-role", "OWNER")])),
        Ok(AuthPrincipal::LocalOwner)
    );
    assert_eq!(
        ipc_agent_principal(&req(vec![("x-spawn-role", "Viewer")])),
        Ok(AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: i64::MAX
        })
    );
    assert_eq!(
        ipc_agent_principal(&req(vec![
            ("x-spawn-role", "owner"),
            ("x-spawn-viewer", " FALSE ")
        ])),
        Ok(AuthPrincipal::LocalOwner)
    );
    assert_eq!(
        ipc_agent_principal(&req(vec![
            ("x-spawn-role", "owner"),
            ("x-spawn-viewer", "True")
        ])),
        Ok(AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: i64::MAX
        })
    );
    let now = crate::serve::auth_token::current_epoch_secs().unwrap();
    let future = now + 3_600;
    let token = format!("Bearer sv1.{future}.sig");
    assert_eq!(
        ipc_agent_principal(&req(vec![("authorization", &token)])),
        Ok(AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: i64::try_from(future).unwrap() * 1_000
        })
    );
    for bad in [
        format!("Bearer sv1.{}.sig", now.saturating_sub(10)),
        "Bearer sv1.bad.sig".to_string(),
        format!("Bearer sv1.0{future}.sig"),
    ] {
        assert!(
            ipc_agent_principal(&req(vec![("authorization", &bad)])).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn ipc_streams_reject_unauthorized_principals_and_expired_deadlines() {
    use crate::serve::auth_token::StreamDeadline;
    use std::sync::atomic::AtomicBool;
    let dir = short_uds_sock_dir("ipc-stream-auth");
    let state = Arc::new(super::IpcState::with_test_wait_timeout(
        RoleUrls::from_explicit(
            "postgres://spawn_reader@127.0.0.1:1/spawn".into(),
            "postgres://spawn_human@127.0.0.1:1/spawn".into(),
            "postgres://spawn_node_gateway@127.0.0.1:1/spawn".into(),
        ),
        dir.join("cas"),
        None,
        Duration::ZERO,
    ));
    let shutdown = AtomicBool::new(false);
    let now = crate::serve::auth_token::current_epoch_secs().unwrap();
    for path in ["/ipc/v1/events", "/api/stream"] {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let req = super::http::IpcRequest {
            method: "GET".into(),
            path: path.into(),
            query: String::new(),
            headers: std::collections::BTreeMap::from([(
                "authorization".to_string(),
                format!("Bearer sv1.{}.sig", now.saturating_sub(10)),
            )]),
            idempotency_key: None,
            body: Vec::new(),
            close: false,
        };
        assert!(
            !super::routes::handle_connection_request(&req, &mut server, &state, &shutdown)
                .unwrap()
        );
        drop(server);
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 401"), "{path}: {resp:?}");
    }
    for ndjson in [false, true] {
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let expired = StreamDeadline::WallClock { expires_at_ms: 0 };
        if ndjson {
            super::events::serve_ndjson_events(server, "", &state, &shutdown, expired);
        } else {
            super::events::serve_api_sse(server, "", None, &state, &shutdown, expired);
        }
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 401"),
            "ndjson={ndjson}: {resp:?}"
        );
    }
    let slots = crate::serve::stream::SSE_SLOTS;
    let (mut probe, _peer) = UnixStream::pair().unwrap();
    let held: Vec<_> = (0..slots)
        .map(|_| super::events::acquire_stream_slot(&mut probe).unwrap())
        .collect();
    assert!(super::events::acquire_stream_slot(&mut probe).is_none());
    drop(held);
    assert!(super::events::acquire_stream_slot(&mut probe).is_some());
}

#[test]
fn replay_emits_stop_when_stream_deadline_expires() {
    use super::events::{EventTimedWriter, emit_ndjson_replay, emit_sse_replay};
    use crate::serve::auth_token::StreamDeadline;
    use crate::serve::stream::Frame;
    let deadline = StreamDeadline::WallClock { expires_at_ms: 0 };
    let (mut client, server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut writer = EventTimedWriter::new(server, Duration::from_millis(200));
    assert!(!emit_ndjson_replay(
        &mut writer,
        "{\"type\":\"ready\"}",
        &["{\"type\":\"event\"}".to_string()],
        1,
        deadline
    ));
    let frame = Frame {
        id: Some(1),
        event: "event".to_string(),
        data: "{}".to_string(),
    };
    assert!(!emit_sse_replay(&mut writer, &[Arc::new(frame)], deadline));
    drop(writer);
    let mut sent = Vec::new();
    let _ = client.read_to_end(&mut sent);
    assert!(sent.is_empty(), "expired replay emitted bytes: {sent:?}");
}
