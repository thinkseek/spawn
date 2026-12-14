#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use serde_json::{Value, json};
use spawn_cas::{NS_ARTIFACTS, Store};
use spawn_postgres::PostgresStore;
use zeroize::Zeroizing;

use super::routes::{PgRole, PoolKind, canonical_ipc_routes};
use super::{
    PoolConfig, RoleConnPool, RoleUrls, ServePools, bind_uds, dispatch_ipc_with_pools_for_test,
    spawn_ipc_server, spawn_ipc_server_with_config, verify_peer_uid,
};

struct Scratch(PathBuf);
impl Scratch {
    fn new(_tag: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::fs::canonicalize("/tmp").unwrap_or_else(|_| std::env::temp_dir());
        for _ in 0..32 {
            let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = root.join(format!("sp-ipc-{}-{seq}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("create scratch {}: {e}", dir.display()),
            }
        }
        panic!("could not allocate IPC scratch");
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

    let dir = Scratch::new("bind");
    let sock = dir.0.join("nested").join("core.sock");
    let (listener, _lock, _, ()) = bind_uds(&sock, |_| Ok(())).unwrap();
    assert_eq!(
        std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(dir.0.join("nested"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let _cli = UnixStream::connect(&sock).unwrap();
    let (srv, _) = listener.accept().unwrap();
    verify_peer_uid(&srv).unwrap();

    let cas_root = dir.0.join("cas");
    let store = Store::open(&cas_root).unwrap();
    let digest = store
        .put_bytes(NS_ARTIFACTS, b"spawn-ipc-v1 cas bytes")
        .unwrap();
    let ipc_sock = dir.0.join("ipc.sock");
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
    let base_url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
    let schema = spawn_postgres::testing::TestSchema::new("ipc_matrix");
    let _store = PostgresStore::connect_in_schema_with_options(
        &base_url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let owner = format!("{base_url}{sep}options=-csearch_path%3D{}", &*schema);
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

    let dir = Scratch::new("pg");
    let sock = dir.0.join("pg.sock");
    let urls = RoleUrls::from_owner(&owner).unwrap();
    let cfg = PoolConfig {
        reads: 2,
        writes: 1,
        node: 1,
        events: 1,
        wait_timeout: Duration::from_secs(2),
    };
    let _srv =
        spawn_ipc_server_with_config(sock.clone(), urls, dir.0.join("cas"), None, cfg).unwrap();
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
