//! The loopback admin bridge (`spawn_node_gateway::admin`): its bearer
//! token, its refusals (a digest mismatch, a path that is not an address),
//! the nodes' listener never serving `/internal/`, and the round trip an
//! integrator on another host makes: an artifact and the registry manifest
//! put, then fetched by a node as before; a node's result stored, read back
//! and reclaimed. The last test runs over a real ledger
//! (`SPAWN_TEST_DATABASE_URL`).

mod common;

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::{
    CoreHarness, Reply, Req, boot_id, node_id, node_key, now_ms, read, send_to, signer, v,
};
use serde_json::json;
use spawn_node_gateway::admin::HEADER_ARTIFACT_SIZE;
use spawn_node_gateway::http::Timeouts;
use spawn_node_gateway::{Connector, Gateway, StagingLimits};
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::result::ResultMeta;
use spawn_node_proto::{Method, NodeSigner};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{ConnectOptions, PostgresStore, RemoteJobKind, RemoteJobSpec};

fn no_database() -> Connector {
    Arc::new(|| Err("no database in this test".to_string()))
}

struct Harness {
    inner: CoreHarness,
    gateway: Arc<Gateway>,
    artifacts: PathBuf,
    results: PathBuf,
}

impl std::ops::Deref for Harness {
    type Target = CoreHarness;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Harness {
    fn start(name: &str, connector: Connector) -> Self {
        Self::start_with_prefix(name, connector, "")
    }

    fn start_with_prefix(name: &str, connector: Connector, prefix: &str) -> Self {
        let (inner, gateway, _) = CoreHarness::start_inner(
            name,
            connector,
            prefix,
            Timeouts::default(),
            4,
            StagingLimits::default(),
        );
        let artifacts = inner.root.join("artifacts");
        let results = inner.root.join("results");
        Self {
            inner,
            gateway,
            artifacts,
            results,
        }
    }

    fn remember_node(&self) {
        self.gateway
            .keys()
            .insert(&node_id(), node_key().public_key(), &boot_id());
    }

    fn admin(&self, token: &str) -> SocketAddr {
        self.admin_server(token).addr()
    }

    fn admin_server(&self, token: &str) -> spawn_node_gateway::http::Server {
        let bridge = Arc::new(spawn_node_gateway::admin::Admin::new(
            self.artifacts.clone(),
            self.results.clone(),
            spawn_node_gateway::admin::AdminToken::new(token).unwrap(),
            self.gateway.in_flight(),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        spawn_node_gateway::admin::spawn(listener, &bridge).unwrap()
    }

    fn post(&self, signer: &NodeSigner, target: &str, seq: u64, body: &[u8]) -> Reply {
        self.signed(
            signer,
            &Req {
                method: Method::Post,
                target,
                seq,
                ts_ms: now_ms(),
                signed_body: body,
                body: Some(body),
            },
            &[],
        )
    }

    fn get(
        &self,
        signer: &NodeSigner,
        target: &str,
        seq: u64,
        extra: &[(String, String)],
    ) -> Reply {
        self.signed(
            signer,
            &Req {
                method: Method::Get,
                target,
                seq,
                ts_ms: now_ms(),
                signed_body: b"",
                body: None,
            },
            extra,
        )
    }
}

const TOKEN: &str = "admin-bridge-test-token-0123456789";

fn bearer(token: &str) -> Vec<(String, String)> {
    vec![("Authorization".to_string(), format!("Bearer {token}"))]
}

/// An admin request with the right token.
fn admin(addr: SocketAddr, method: &str, target: &str, body: Option<&[u8]>) -> Reply {
    send_to(addr, method, target, &bearer(TOKEN), body)
}

fn artifact_target(digest: &spawn_cas::Digest) -> String {
    format!("/internal/v1/artifacts/{digest}")
}

fn manifest_bytes(pack: &spawn_cas::Digest, size: usize) -> Vec<u8> {
    format!(
        r#"{{"registry":"{}","pack":{{"digest":"{pack}","size":{size}}}}}"#,
        "e".repeat(64)
    )
    .into_bytes()
}

/// A validly signed node request's headers (for `POST /node/v1/spec`,
/// which the node signer accepts), and its body.
fn signed_spec(seq: u64) -> (Vec<(String, String)>, Vec<u8>) {
    let body = read("spec.json");
    let envelope = signer()
        .sign(Method::Post, "/node/v1/spec", seq, now_ms(), &body)
        .unwrap();
    let headers = envelope
        .to_headers()
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
    (headers, body)
}

/// The nodes' listener never serves an admin route, whatever the spelling,
/// the method, the public prefix or a valid node signature (and a bearer
/// token besides): exact `/internal/` targets are a signed `404`, the near
/// misses a signed refusal; nothing reaches the ledger, nothing is read,
/// written or removed.
#[test]
fn the_nodes_listener_never_serves_internal_routes() {
    for prefix in ["", "/gw", "/internal"] {
        let harness = Harness::start_with_prefix(
            &format!("admin_public{}", prefix.len()),
            no_database(),
            prefix,
        );
        harness.remember_node();
        let content = b"an artifact on disk";
        let digest = spawn_cas::sha256_of(content);
        let dir = harness.artifacts.join("sha256").join(digest.shard());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(digest.hex()), content).unwrap();
        let result = harness.results.join("gate-1.1");
        std::fs::create_dir_all(&result).unwrap();
        std::fs::write(result.join("log"), b"a stored log").unwrap();

        let exact = [
            format!("{prefix}/internal/v1/artifacts/{digest}"),
            format!("{prefix}/internal/v1/registry-manifest"),
            format!("{prefix}/internal/v1/results/gate-1.1/log"),
            format!("{prefix}/internal/v1/results/gate-1.1"),
            format!("{prefix}/internal"),
        ];
        // Without the prefix: an admin route (`404`), unless the prefix is
        // `/internal` itself, which strips to another target (refused).
        let bare = "/internal/v1/results/gate-1.1".to_string();
        let near = [
            bare.clone(),
            format!("{prefix}//internal/v1/results/gate-1.1/log"),
            format!("{prefix}/./internal/v1/results/gate-1.1/log"),
            format!("{prefix}/%69nternal/v1/results/gate-1.1/log"),
            format!("{prefix}/INTERNAL/v1/results/gate-1.1/log"),
            format!("{prefix}/internal%2fv1/results/gate-1.1"),
        ];
        let mut seq = 1;
        let bare_exact = [bare];
        let bare = if prefix == "/internal" {
            &[][..]
        } else {
            &bare_exact[..]
        };
        for (targets, exact) in [(&exact[..], true), (bare, true), (&near[..], false)] {
            for target in targets {
                for method in ["POST", "GET", "HEAD", "PUT", "DELETE"] {
                    let (mut headers, body) = signed_spec(seq);
                    seq += 1;
                    headers.extend(bearer(TOKEN));
                    let body = matches!(method, "POST" | "PUT").then_some(body.as_slice());
                    let reply = send_to(harness.addr, method, target, &headers, body);
                    assert!(
                        reply.header("Spawn-Primary-Sig").is_some(),
                        "{method} {target}: the nodes' own signed refusal"
                    );
                    if exact {
                        assert_eq!(reply.status, 404, "{method} {target}");
                    } else {
                        assert!(
                            matches!(reply.status, 400 | 404),
                            "{method} {target}: {}",
                            reply.status
                        );
                    }
                    if method != "HEAD" {
                        assert!(
                            !String::from_utf8_lossy(&reply.body).contains("a stored log"),
                            "{method} {target}: nothing read"
                        );
                    }
                }
            }
        }
        assert_eq!(std::fs::read(result.join("log")).unwrap(), b"a stored log");
        assert_eq!(std::fs::read(dir.join(digest.hex())).unwrap(), content);
        assert!(!harness.artifacts.join("registry-manifest.json").exists());
        assert_eq!(harness.gateway.db_calls(), 0);
    }
}

#[test]
fn the_admin_bridge_needs_its_bearer_token() {
    let harness = Harness::start("admin_auth", no_database());
    let addr = harness.admin(TOKEN);
    assert!(addr.ip().is_loopback());
    let digest = spawn_cas::sha256_of(b"x");
    let wrong: Vec<Vec<(String, String)>> = vec![
        Vec::new(),
        bearer("admin-bridge-test-token-0123456780"),
        bearer(&format!("{TOKEN}0")),
        bearer(&TOKEN[..TOKEN.len() - 1]),
        vec![("Authorization".into(), format!("Basic {TOKEN}"))],
        vec![("Authorization".into(), TOKEN.to_string())],
        [bearer(TOKEN), bearer(TOKEN)].concat(),
    ];
    for headers in &wrong {
        for (method, target, body) in [
            ("HEAD", artifact_target(&digest), None),
            ("PUT", artifact_target(&digest), Some(&b"x"[..])),
            (
                "PUT",
                "/internal/v1/registry-manifest".to_string(),
                Some(&b"{}"[..]),
            ),
            ("GET", "/internal/v1/results/gate-1.1/log".to_string(), None),
            ("DELETE", "/internal/v1/results/gate-1.1".to_string(), None),
            ("GET", "/nowhere".to_string(), None),
        ] {
            let reply = send_to(addr, method, &target, headers, body);
            assert_eq!(reply.status, 401, "{method} {target} with {headers:?}");
            assert_eq!(reply.header("WWW-Authenticate"), Some("Bearer"));
            assert!(
                !String::from_utf8_lossy(&reply.body).contains(TOKEN),
                "the token is never echoed"
            );
        }
    }
    assert!(
        !harness.artifacts.join("sha256").exists(),
        "nothing written"
    );
    // The right token: an absent artifact, a route that does not exist.
    assert_eq!(
        admin(addr, "HEAD", &artifact_target(&digest), None).status,
        404
    );
    assert_eq!(admin(addr, "GET", "/nowhere", None).status, 404);
    assert_eq!(
        admin(addr, "POST", &artifact_target(&digest), Some(&b"x"[..])).status,
        405
    );
}

#[test]
fn uploads_must_hash_to_their_address_and_name_no_path() {
    let harness = Harness::start("admin_refusals", no_database());
    let addr = harness.admin(TOKEN);
    let content = b"the real bytes".to_vec();
    let digest = spawn_cas::sha256_of(&content);

    // Other bytes than the address names: refused, nothing kept.
    let mismatch = admin(
        addr,
        "PUT",
        &artifact_target(&digest),
        Some(&b"other bytes"[..]),
    );
    assert_eq!(mismatch.status, 400);
    assert_eq!(mismatch.json()["error"], "digest_mismatch");
    assert!(
        !harness
            .artifacts
            .join("sha256")
            .join(digest.shard())
            .join(digest.hex())
            .exists()
    );
    let scratch: Vec<_> = std::fs::read_dir(harness.artifacts.join(".tmp"))
        .unwrap()
        .collect();
    assert!(
        scratch.is_empty(),
        "the scratch file is removed: {scratch:?}"
    );

    // Targets that are not an address, or not a result's file.
    let upper = format!("sha256:{}", digest.hex().to_ascii_uppercase());
    for target in [
        "/internal/v1/artifacts/sha256:../../../etc/passwd".to_string(),
        "/internal/v1/artifacts/../results/gate-1.1".to_string(),
        "/internal/v1/artifacts/sha256%3A00".to_string(),
        format!("/internal/v1/artifacts/{upper}"),
        format!("/internal/v1/artifacts/blake3:{}", digest.hex()),
        format!("/internal/v1/artifacts/{digest}/x"),
        format!("/internal/v1/artifacts/{digest}?x=1"),
    ] {
        for (method, body) in [("PUT", Some(&content[..])), ("HEAD", None)] {
            let reply = admin(addr, method, &target, body);
            assert_eq!(reply.status, 400, "{method} {target}");
        }
    }
    for (method, target) in [
        ("GET", "/internal/v1/results/../gate-1.1/log"),
        ("GET", "/internal/v1/results/gate-1.1/../../etc/passwd"),
        ("GET", "/internal/v1/results/gate-1.1/log.part"),
        ("GET", "/internal/v1/results/gate-1.01/log"),
        ("GET", "/internal/v1/results/gate-1/log"),
        ("GET", "/internal/v1/results/gate-1.1"),
        ("DELETE", "/internal/v1/results/.."),
        ("DELETE", "/internal/v1/results/gate-1.1/log"),
        ("DELETE", "/internal/v1/results/gate-1"),
    ] {
        assert_eq!(
            admin(addr, method, target, None).status,
            400,
            "{method} {target}"
        );
    }

    // A body framed otherwise than by one Content-Length.
    let mut chunked = bearer(TOKEN);
    chunked.push(("Transfer-Encoding".into(), "chunked".into()));
    let reply = send_to(addr, "PUT", &artifact_target(&digest), &chunked, None);
    assert_eq!(reply.status, 400);
    assert_eq!(
        admin(addr, "PUT", &artifact_target(&digest), None).status,
        400,
        "no Content-Length"
    );
    // Too large to take, refused before any byte is read.
    let mut huge = bearer(TOKEN);
    huge.push((
        "Content-Length".into(),
        (spawn_node_gateway::admin::MAX_ARTIFACT + 1).to_string(),
    ));
    let reply = send_to(addr, "PUT", &artifact_target(&digest), &huge, None);
    assert_eq!(reply.status, 413);
    // A manifest that is not one: refused, never served.
    let bad = admin(
        addr,
        "PUT",
        "/internal/v1/registry-manifest",
        Some(&b"{\"crates\":[]}"[..]),
    );
    assert_eq!(bad.status, 400);
    assert_eq!(bad.json()["error"], "bad_manifest");
    assert!(!harness.artifacts.join("registry-manifest.json").exists());
}

/// One raw exchange: `head` written, then what the bridge sends until it
/// closes.
fn exchange(addr: SocketAddr, head: &str) -> String {
    use std::io::{Read as _, Write as _};
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).into_owned()
}

/// A `PUT` head with `Expect: 100-continue` and no body sent.
fn expecting(target: &str, token: &str, len: u64) -> String {
    format!(
        "PUT {target} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {token}\r\n\
         Content-Length: {len}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
    )
}

/// `Expect: 100-continue`: a refusal its head allows (the token, the size,
/// the address, a scratch file) comes at once, never after a `100
/// Continue`, and no body is waited for; an upload that passes them is told
/// to continue and then stored.
#[test]
fn a_put_expecting_100_continue_is_refused_at_once_or_told_to_continue() {
    use std::io::{Read as _, Write as _};
    let harness = Harness::start("admin_expect", no_database());
    let addr = harness.admin(TOKEN);
    let content = b"bytes sent only after 100 Continue".to_vec();
    let digest = spawn_cas::sha256_of(&content);
    let target = artifact_target(&digest);
    let big = spawn_node_gateway::admin::MAX_ARTIFACT;
    for (head, status) in [
        (
            expecting(&target, "a-wrong-token-of-enough-length", 1 << 30),
            401,
        ),
        (
            expecting("/internal/v1/artifacts/sha256:../../x", TOKEN, 1 << 30),
            400,
        ),
        (expecting(&target, TOKEN, big + 1), 413),
        (
            expecting("/internal/v1/registry-manifest", TOKEN, 2 * 1024 * 1024),
            413,
        ),
    ] {
        let started = std::time::Instant::now();
        let answer = exchange(addr, &head);
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status} ")),
            "{status}: {answer:?}"
        );
        assert!(!answer.contains("100 Continue"), "{answer:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "answered at once, no body waited for"
        );
    }

    // A scratch file that cannot be made: 503 before any 100 Continue.
    let broken = Harness::start("admin_expect_503", no_database());
    std::fs::write(broken.artifacts.join(".tmp"), b"not a directory").unwrap();
    let answer = exchange(broken.admin(TOKEN), &expecting(&target, TOKEN, 1 << 20));
    assert!(answer.starts_with("HTTP/1.1 503 "), "{answer:?}");
    assert!(!answer.contains("100 Continue"), "{answer:?}");

    // Accepted: 100 Continue first, then the body, then 200.
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(expecting(&target, TOKEN, content.len() as u64).as_bytes())
        .unwrap();
    let mut interim = Vec::new();
    let mut byte = [0_u8; 1];
    while !interim.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        interim.push(byte[0]);
    }
    assert_eq!(interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    stream.write_all(&content).unwrap();
    let mut rest = String::new();
    let _ = stream.read_to_string(&mut rest);
    assert!(rest.starts_with("HTTP/1.1 200 "), "{rest:?}");
    assert_eq!(
        std::fs::read(
            harness
                .artifacts
                .join("sha256")
                .join(digest.shard())
                .join(digest.hex())
        )
        .unwrap(),
        content
    );
}

/// Framing is checked on every route before anything is done: a body on a
/// route that takes none, a repeated `Content-Length`, a
/// `Transfer-Encoding`; a `HEAD` refusal carries no body.
#[test]
fn every_route_is_framed_unambiguously_before_it_acts() {
    let harness = Harness::start("admin_framing", no_database());
    let addr = harness.admin(TOKEN);
    let result = harness.results.join("gate-1.1");
    std::fs::create_dir_all(&result).unwrap();
    std::fs::write(result.join("log"), b"kept").unwrap();
    let with = |extra: &[(&str, &str)]| {
        let mut headers = bearer(TOKEN);
        headers.extend(
            extra
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        );
        headers
    };
    let deleted = send_to(
        addr,
        "DELETE",
        "/internal/v1/results/gate-1.1",
        &bearer(TOKEN),
        Some(&b"x"[..]),
    );
    assert_eq!(deleted.status, 400);
    assert_eq!(deleted.json()["error"], "unexpected_body");
    let twice = send_to(
        addr,
        "DELETE",
        "/internal/v1/results/gate-1.1",
        &with(&[("Content-Length", "0"), ("Content-Length", "0")]),
        None,
    );
    assert_eq!(twice.status, 400);
    let chunked = send_to(
        addr,
        "DELETE",
        "/internal/v1/results/gate-1.1",
        &with(&[("Transfer-Encoding", "chunked")]),
        None,
    );
    assert_eq!(chunked.status, 400);
    assert!(result.join("log").exists(), "nothing removed");

    let digest = spawn_cas::sha256_of(b"absent");
    let raw = exchange(
        addr,
        &format!(
            "HEAD {} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {TOKEN}\r\n\
             Connection: close\r\n\r\n",
            artifact_target(&digest)
        ),
    );
    assert!(raw.starts_with("HTTP/1.1 404 "), "{raw:?}");
    assert!(raw.ends_with("\r\n\r\n"), "no body after the head: {raw:?}");
}

/// A drain (SIGTERM) cuts off an upload still streaming before its
/// deadline: the scratch file goes, every worker ends within the grace.
#[test]
fn a_drain_cuts_off_an_upload_in_flight_and_leaves_no_scratch_file() {
    use std::io::Write as _;
    let harness = Harness::start("admin_drain", no_database());
    let server = harness.admin_server(TOKEN);
    let digest = spawn_cas::sha256_of(b"never whole");
    let mut stream = std::net::TcpStream::connect(server.addr()).unwrap();
    stream
        .write_all(
            format!(
                "PUT {} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {TOKEN}\r\n\
                 Content-Length: {}\r\n\r\n",
                artifact_target(&digest),
                64 * 1024 * 1024
            )
            .as_bytes(),
        )
        .unwrap();
    stream.write_all(&vec![7_u8; 1024 * 1024]).unwrap();
    let scratch = harness.artifacts.join(".tmp");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::fs::read_dir(&scratch).map_or(0, Iterator::count) == 0 {
        assert!(std::time::Instant::now() < deadline, "the upload began");
        std::thread::sleep(Duration::from_millis(20));
    }
    let started = std::time::Instant::now();
    let drained = std::thread::spawn(move || server.drain(Duration::from_secs(4)));
    assert!(
        drained.join().unwrap(),
        "every worker ended within the grace"
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    let left: Vec<_> = std::fs::read_dir(&scratch).unwrap().collect();
    assert!(left.is_empty(), "the scratch file is removed: {left:?}");
    drop(stream);
}

/// A result is removed only when no node is uploading it (`409`
/// otherwise); a symlink in the spool is never followed; a job id of the
/// full 128 bytes is served.
#[test]
fn results_are_removed_only_when_no_upload_holds_them_and_never_through_a_link() {
    let harness = Harness::start("admin_results_guard", no_database());
    let addr = harness.admin(TOKEN);
    let dir = harness.results.join("gate-1.1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("log"), b"log").unwrap();
    let in_flight = harness.gateway.in_flight();
    let held = in_flight.claim("gate-1.1").unwrap();
    let busy = admin(addr, "DELETE", "/internal/v1/results/gate-1.1", None);
    assert_eq!(busy.status, 409);
    assert_eq!(busy.json()["error"], "upload_in_flight");
    assert!(dir.exists());
    drop(held);
    assert_eq!(
        admin(addr, "DELETE", "/internal/v1/results/gate-1.1", None).status,
        200
    );
    assert!(!dir.exists());

    // A link where a result's directory would be: not read through, and a
    // delete takes the link alone.
    let outside = harness.artifacts.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("log"), b"elsewhere").unwrap();
    std::os::unix::fs::symlink(&outside, harness.results.join("gate-2.1")).unwrap();
    assert_eq!(
        admin(addr, "GET", "/internal/v1/results/gate-2.1/log", None).status,
        404
    );
    // A linked file inside a real result directory, too.
    let real = harness.results.join("gate-3.1");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(outside.join("log"), real.join("log")).unwrap();
    assert_eq!(
        admin(addr, "GET", "/internal/v1/results/gate-3.1/log", None).status,
        404
    );
    assert_eq!(
        admin(addr, "DELETE", "/internal/v1/results/gate-2.1", None).status,
        200
    );
    assert!(!harness.results.join("gate-2.1").exists());
    assert_eq!(std::fs::read(outside.join("log")).unwrap(), b"elsewhere");

    let longest = "j".repeat(128);
    let name = format!("{longest}.7");
    std::fs::create_dir_all(harness.results.join(&name)).unwrap();
    std::fs::write(harness.results.join(&name).join("meta.json"), b"{}").unwrap();
    let got = admin(
        addr,
        "GET",
        &format!("/internal/v1/results/{name}/meta.json"),
        None,
    );
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"{}");
}

/// An artifact and the manifest put through the bridge, then fetched by a
/// node exactly as when the files were written beside the gateway.
fn put_and_fetch(harness: &Harness, addr: SocketAddr, node: &NodeSigner, seq: u64) {
    let content: Vec<u8> = (0..300_000_u32).map(|n| (n % 253) as u8).collect();
    let digest = spawn_cas::sha256_of(&content);
    let target = artifact_target(&digest);
    assert_eq!(
        admin(addr, "HEAD", &target, None).status,
        404,
        "a miss first"
    );
    let put = admin(addr, "PUT", &target, Some(content.as_slice()));
    assert_eq!(put.status, 200, "{:?}", String::from_utf8_lossy(&put.body));
    assert_eq!(put.json()["digest"], digest.to_string().as_str());
    let path = harness
        .artifacts
        .join("sha256")
        .join(digest.shard())
        .join(digest.hex());
    assert_eq!(std::fs::read(&path).unwrap(), content);

    // A hit refreshes the mtime, as the integrator's own reuse does.
    let old = SystemTime::now() - Duration::from_hours(720);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let hit = admin(addr, "HEAD", &target, None);
    assert_eq!(hit.status, 200);
    assert_eq!(hit.header(HEADER_ARTIFACT_SIZE), Some("300000"));
    assert!(hit.body.is_empty());
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert!(modified > old + Duration::from_hours(1), "mtime refreshed");

    // The same bytes again: accepted, the file still whole.
    assert_eq!(
        admin(addr, "PUT", &target, Some(content.as_slice())).status,
        200
    );

    let fetched = harness.get(node, &spawn_node_proto::artifact_path(&digest), seq, &[]);
    assert_eq!(fetched.status, 200);
    assert_eq!(fetched.body, content, "the node receives the exact bytes");

    let manifest = manifest_bytes(&digest, content.len());
    let put = admin(
        addr,
        "PUT",
        "/internal/v1/registry-manifest",
        Some(manifest.as_slice()),
    );
    assert_eq!(put.status, 200, "{:?}", String::from_utf8_lossy(&put.body));
    assert_eq!(
        std::fs::read(harness.artifacts.join("registry-manifest.json")).unwrap(),
        manifest
    );
    let served = harness.get(node, "/node/v1/registry-manifest", seq + 1, &[]);
    assert_eq!(served.status, 200);
    served.verify(&node_id(), &boot_id(), seq + 1);
    let body = served.json();
    assert_eq!(body["registry"], "e".repeat(64).as_str());
    assert_eq!(body["pack"]["digest"], digest.to_string().as_str());
    assert_eq!(body["pack"]["size"], content.len());
}

#[test]
fn artifacts_and_the_manifest_put_through_the_bridge_reach_a_node() {
    let harness = Harness::start("admin_artifacts", no_database());
    harness.remember_node();
    let addr = harness.admin(TOKEN);
    put_and_fetch(&harness, addr, &signer(), 1);
    assert_eq!(harness.gateway.db_calls(), 0);
}

/// `meta.json` and `log` of `<job>.<epoch>` read back exactly, then the
/// directory reclaimed.
fn read_back_and_reclaim(harness: &Harness, addr: SocketAddr, job: &str, line: &[u8], log: &[u8]) {
    let name = format!("{job}.1");
    let meta = admin(
        addr,
        "GET",
        &format!("/internal/v1/results/{name}/meta.json"),
        None,
    );
    assert_eq!(meta.status, 200);
    assert_eq!(meta.body, line);
    let got = admin(
        addr,
        "GET",
        &format!("/internal/v1/results/{name}/log"),
        None,
    );
    assert_eq!(got.status, 200);
    assert_eq!(got.body, log);
    for absent in ["verdict", "bundle"] {
        let reply = admin(
            addr,
            "GET",
            &format!("/internal/v1/results/{name}/{absent}"),
            None,
        );
        assert_eq!(reply.status, 404, "{absent}");
    }
    assert_eq!(
        admin(
            addr,
            "GET",
            &format!("/internal/v1/results/{job}.2/log"),
            None
        )
        .status,
        404
    );
    let deleted = admin(
        addr,
        "DELETE",
        &format!("/internal/v1/results/{name}"),
        None,
    );
    assert_eq!(deleted.status, 200);
    assert!(!harness.results.join(&name).exists());
    assert_eq!(
        admin(
            addr,
            "GET",
            &format!("/internal/v1/results/{name}/log"),
            None
        )
        .status,
        404
    );
    assert_eq!(
        admin(
            addr,
            "DELETE",
            &format!("/internal/v1/results/{name}"),
            None
        )
        .status,
        404,
        "idempotent: gone already"
    );
}

#[test]
fn a_stored_result_is_read_back_and_reclaimed() {
    let harness = Harness::start("admin_results", no_database());
    let addr = harness.admin(TOKEN);
    let log = b"line one\nline two\n".to_vec();
    let (line, _) = result_body("gate-0123456789ab-k3x9q2ma", 1, &log);
    let dir = harness.results.join("gate-0123456789ab-k3x9q2ma.1");
    spawn_node_gateway::results::store(
        &dir,
        &line,
        log.len() as u64,
        &spawn_node_proto::codec::sha256_hex(&log),
        None,
        &mut &log[..],
    )
    .unwrap();
    read_back_and_reclaim(&harness, addr, "gate-0123456789ab-k3x9q2ma", &line, &log);
}

// ---- Over a real ledger. ----

const JOB: &str = "gate-0123456789ab-adm1n0rt";

fn schema_url(schema: &TestSchema) -> String {
    let url = schema.url();
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}options=-csearch_path%3D{}", schema.name())
}

fn token() -> EnrollToken {
    EnrollToken::from_file_contents(&String::from_utf8(read("enroll.token.txt")).unwrap()).unwrap()
}

fn enroll_body(spec: &[u8]) -> Vec<u8> {
    let mut body = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{}\",\"spec\":",
        token().as_str(),
        v("node_pubkey_b64u")
    )
    .into_bytes();
    body.extend_from_slice(spec);
    body.push(b'}');
    body
}

fn result_body(job_id: &str, epoch: u64, log: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let meta = ResultMeta {
        v: 1,
        job_id: job_id.to_string(),
        lease_epoch: epoch,
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        self_fenced: false,
        seconds: 3,
        verdict_raw: None,
        stdout_bytes: 0,
        log_bytes: log.len() as u64,
        log_sha256: spawn_node_proto::codec::sha256_hex(log),
        truncated: None,
        inputs: None,
        env: None,
        wrapper_error: None,
        agent_return: None,
        tmpfs_peak_mb: None,
    };
    let line = meta.to_bytes();
    let body = spawn_node_proto::result::build_body(&line, log);
    (line, body)
}

/// Enroll, beat, a job granted, an artifact and the manifest put through
/// the bridge and fetched by the node, its result posted, read back
/// through the bridge and reclaimed.
#[test]
fn the_bridge_round_trip_over_the_ledger() {
    let schema = TestSchema::new("gw_admin_round_trip");
    let owner = schema.store();
    let gateway_url =
        spawn_postgres::role_url_with_passfile(&schema_url(&schema), "spawn_node_gateway", None)
            .expect("the login's URL");
    let harness = Harness::start(
        "admin_round_trip",
        Arc::new(move || {
            PostgresStore::connect_with_options(&gateway_url, &ConnectOptions::default())
                .map_err(|error| error.to_string())
        }),
    );
    let addr = harness.admin(TOKEN);
    let node = signer();

    let token_sha: [u8; 32] = spawn_node_proto::codec::sha256(token().as_str().as_bytes());
    owner
        .node_enroll_token("n252", None, &token_sha, 600_000)
        .expect("a token");
    let enrolled = harness.post(
        &node,
        "/node/v1/enroll",
        0,
        &enroll_body(&read("spec.json")),
    );
    assert_eq!(enrolled.status, 200, "{}", enrolled.json());
    let first = harness.post(&node, "/node/v1/heartbeat", 1, v("beat_body").as_bytes());
    assert_eq!(first.status, 200, "{}", first.json());

    owner
        .remote_job_enqueue(&RemoteJobSpec {
            job_id: JOB.to_string(),
            kind: RemoteJobKind::Gate,
            cell_id: None,
            priority: None,
            judging_id: None,
            mission_id: None,
            task_id: None,
            spec: json!({"timeout_s": 600}),
            requires: BTreeMap::from([("pg".to_string(), "16".to_string())]),
            cost: BTreeMap::from([("gate_sandbox".to_string(), 1)]),
            base_commit: None,
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: None,
            required_labels: Vec::new(),
        })
        .unwrap();
    let granted = harness.post(&node, "/node/v1/heartbeat", 2, v("beat_body").as_bytes());
    assert_eq!(granted.status, 200);
    assert_eq!(Ack::parse(&granted.body).unwrap().grants.len(), 1);

    put_and_fetch(&harness, addr, &node, 3);

    let log: Vec<u8> = (0..200_000_u32).map(|n| (n % 241) as u8).collect();
    let (line, body) = result_body(JOB, 1, &log);
    let done = harness.signed(
        &node,
        &Req {
            method: Method::Post,
            target: &format!("/node/v1/jobs/{JOB}/result"),
            seq: 5,
            ts_ms: now_ms(),
            signed_body: &line,
            body: Some(body.as_slice()),
        },
        &[],
    );
    assert_eq!(done.status, 200, "{}", done.json());
    read_back_and_reclaim(&harness, addr, JOB, &line, &log);
}

/// An artifact's algorithm or shard directory that is a symlink is never
/// walked: `HEAD` is `404` and leaves what the link names untouched (its
/// mtime too), and a `PUT` writes nothing through it.
#[test]
fn a_symlinked_shard_directory_is_never_walked() {
    let harness = Harness::start("admin_shard_link", no_database());
    let addr = harness.admin(TOKEN);
    let content = b"behind a linked shard".to_vec();
    let digest = spawn_cas::sha256_of(&content);
    let outside = harness.results.join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    let target = outside.join(digest.hex());
    std::fs::write(&target, &content).unwrap();
    let old = SystemTime::now() - Duration::from_hours(720);
    std::fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let algo = harness.artifacts.join("sha256");
    std::fs::create_dir_all(&algo).unwrap();
    std::os::unix::fs::symlink(&outside, algo.join(digest.shard())).unwrap();

    assert_eq!(
        admin(addr, "HEAD", &artifact_target(&digest), None).status,
        404
    );
    assert!(
        std::fs::metadata(&target).unwrap().modified().unwrap() < old + Duration::from_mins(1),
        "the linked file's mtime is untouched"
    );
    let put = admin(
        addr,
        "PUT",
        &artifact_target(&digest),
        Some(content.as_slice()),
    );
    assert_eq!(put.status, 503, "{:?}", String::from_utf8_lossy(&put.body));
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        1,
        "nothing written through the link"
    );
    // The shard is checked before any scratch file or body: no scratch
    // file, and with `Expect: 100-continue`, a 503 at once, never told to
    // continue.
    let left: Vec<_> = std::fs::read_dir(harness.artifacts.join(".tmp"))
        .map(Iterator::collect)
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
    let answer = exchange(addr, &expecting(&artifact_target(&digest), TOKEN, 1 << 30));
    assert!(answer.starts_with("HTTP/1.1 503 "), "{answer:?}");
    assert!(!answer.contains("100 Continue"), "{answer:?}");

    // A linked algorithm directory, too.
    let other = Harness::start("admin_algo_link", no_database());
    let other_addr = other.admin(TOKEN);
    std::fs::create_dir_all(&other.artifacts).unwrap();
    std::os::unix::fs::symlink(
        harness.artifacts.join("sha256"),
        other.artifacts.join("sha256"),
    )
    .unwrap();
    assert_eq!(
        admin(other_addr, "HEAD", &artifact_target(&digest), None).status,
        404
    );
}

/// The artifacts' root or its `.tmp` that is a symlink is never walked
/// either: `HEAD` through a linked root is `404` and leaves the linked
/// file's mtime as it was; a `PUT` through a linked root or a linked
/// `.tmp` is refused and writes nothing where the link points.
#[test]
fn a_symlinked_artifacts_root_or_scratch_directory_is_never_walked() {
    let harness = Harness::start("admin_root_link", no_database());
    let addr = harness.admin(TOKEN);
    let content = b"behind a linked root".to_vec();
    let digest = spawn_cas::sha256_of(&content);
    let outside = harness.results.join("elsewhere-root");
    let shard = outside.join("sha256").join(digest.shard());
    std::fs::create_dir_all(&shard).unwrap();
    let target = shard.join(digest.hex());
    std::fs::write(&target, &content).unwrap();
    let old = SystemTime::now() - Duration::from_hours(720);
    std::fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let _ = std::fs::remove_dir_all(&harness.artifacts);
    std::os::unix::fs::symlink(&outside, &harness.artifacts).unwrap();

    assert_eq!(
        admin(addr, "HEAD", &artifact_target(&digest), None).status,
        404
    );
    assert!(
        std::fs::metadata(&target).unwrap().modified().unwrap() < old + Duration::from_mins(1),
        "the linked file's mtime is untouched"
    );
    let other = b"another artifact".to_vec();
    let put = admin(
        addr,
        "PUT",
        &artifact_target(&spawn_cas::sha256_of(&other)),
        Some(other.as_slice()),
    );
    assert_eq!(put.status, 503, "{:?}", String::from_utf8_lossy(&put.body));
    assert!(
        !outside.join(".tmp").exists(),
        "no scratch through the link"
    );

    // A linked `.tmp` under a real root.
    let linked = Harness::start("admin_tmp_link", no_database());
    let linked_addr = linked.admin(TOKEN);
    let away = linked.results.join("elsewhere-tmp");
    std::fs::create_dir_all(&away).unwrap();
    std::fs::create_dir_all(&linked.artifacts).unwrap();
    std::os::unix::fs::symlink(&away, linked.artifacts.join(".tmp")).unwrap();
    let put = admin(
        linked_addr,
        "PUT",
        &artifact_target(&spawn_cas::sha256_of(&other)),
        Some(other.as_slice()),
    );
    assert_eq!(put.status, 503, "{:?}", String::from_utf8_lossy(&put.body));
    assert_eq!(
        std::fs::read_dir(&away).unwrap().count(),
        0,
        "nothing written through the link"
    );
    assert!(spawn_node_gateway::admin::claim_scratch(&linked.artifacts).is_err());
    assert_eq!(std::fs::read_dir(&away).unwrap().count(), 0);
}

/// A public prefix of `/internal` is a prefix as any other: the nodes'
/// routes beneath it are served (stripped first), while `/internal/…`
/// beneath it is still never an admin route (`404`); a target without the
/// prefix is refused.
#[test]
fn a_public_prefix_of_internal_serves_the_nodes_routes_beneath_it() {
    let harness = Harness::start_with_prefix("admin_public_internal", no_database(), "/internal");
    harness.remember_node();
    let pack = spawn_cas::sha256_of(b"a pack");
    std::fs::write(
        harness.artifacts.join("registry-manifest.json"),
        manifest_bytes(&pack, 6),
    )
    .unwrap();
    let headers = |seq: u64| -> Vec<(String, String)> {
        signer()
            .sign(
                Method::Get,
                "/node/v1/registry-manifest",
                seq,
                now_ms(),
                b"",
            )
            .unwrap()
            .to_headers()
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    };
    let served = send_to(
        harness.addr,
        "GET",
        "/internal/node/v1/registry-manifest",
        &headers(1),
        None,
    );
    assert_eq!(
        served.status,
        200,
        "{}",
        String::from_utf8_lossy(&served.body)
    );
    for (seq, target, status) in [
        (2, "/internal/internal/v1/registry-manifest", 404),
        (3, "/internal/internal", 404),
        (4, "/node/v1/registry-manifest", 400),
    ] {
        let reply = send_to(harness.addr, "GET", target, &headers(seq), None);
        assert_eq!(reply.status, status, "{target}");
        assert!(reply.header("Spawn-Primary-Sig").is_some(), "{target}");
    }
}

/// The results' spool itself missing (or not a directory) is the
/// gateway's trouble, `503`, never a missing result: only a result missing
/// under a live spool is `404`, which the integrator takes as the node's.
#[test]
fn a_missing_results_spool_is_503_never_404() {
    let harness = Harness::start("admin_results_root", no_database());
    let addr = harness.admin(TOKEN);
    let log = "/internal/v1/results/gate-1.1/log";
    let result = "/internal/v1/results/gate-1.1";
    assert_eq!(admin(addr, "GET", log, None).status, 404, "a live spool");
    assert_eq!(admin(addr, "DELETE", result, None).status, 404);

    std::fs::remove_dir_all(&harness.results).unwrap();
    for (method, target) in [("GET", log), ("DELETE", result)] {
        let reply = admin(addr, method, target, None);
        assert_eq!(reply.status, 503, "{method} {target}: no spool");
        assert_eq!(reply.json()["error"], "io");
    }
    std::fs::write(&harness.results, b"not a directory").unwrap();
    for (method, target) in [("GET", log), ("DELETE", result)] {
        assert_eq!(
            admin(addr, method, target, None).status,
            503,
            "{method} {target}"
        );
    }
    std::fs::remove_file(&harness.results).unwrap();
    std::fs::create_dir_all(&harness.results).unwrap();
}

/// The stored results listed for the integrator's sweep: each result's
/// directory by name, sorted; a file, a symbolic link and a name that is
/// no result's left out (the link never followed); none when the spool is
/// empty. Only `GET`, with the token; a missing spool is `503`.
#[test]
fn the_stored_results_are_listed_by_name_and_never_through_a_link() {
    let harness = Harness::start("admin_results_list", no_database());
    let addr = harness.admin(TOKEN);
    let list = "/internal/v1/results";
    let empty = admin(addr, "GET", list, None);
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json(), json!({"results": [], "next_after": null}));
    for name in ["agent-b.2", "agent-a.1", "gate-1.3"] {
        std::fs::create_dir_all(harness.results.join(name)).unwrap();
    }
    std::fs::write(harness.results.join("agent-c.1"), b"a file").unwrap();
    std::fs::create_dir_all(harness.results.join("no result")).unwrap();
    let outside = harness.artifacts.join("outside");
    std::fs::create_dir_all(outside.join("agent-e.1")).unwrap();
    std::os::unix::fs::symlink(&outside, harness.results.join("agent-d.1")).unwrap();
    let listed = admin(addr, "GET", list, None);
    assert_eq!(listed.status, 200);
    assert_eq!(
        listed.json(),
        json!({"results": ["agent-a.1", "agent-b.2", "gate-1.3"], "next_after": null})
    );
    assert_eq!(admin(addr, "DELETE", list, None).status, 405);
    let wrong = send_to(addr, "GET", list, &bearer("another-token-0123456789"), None);
    assert_eq!(wrong.status, 401);
    std::fs::remove_dir_all(&harness.results).unwrap();
    let gone = admin(addr, "GET", list, None);
    assert_eq!(gone.status, 503);
    assert_eq!(gone.json()["error"], "io");
    std::fs::create_dir_all(&harness.results).unwrap();
}

/// The listing paged: `limit` names at most, those after `after`, and
/// `next_after` naming where the next page starts until none follow; a
/// client walking the pages sees every result once. A bad `after`, a
/// `limit` out of 1 to 1000 or any other query is `400`.
#[test]
fn the_stored_results_are_listed_a_page_at_a_time() {
    let harness = Harness::start("admin_results_pages", no_database());
    let addr = harness.admin(TOKEN);
    let stored = [
        "agent-a.1",
        "agent-b.1",
        "agent-b.2",
        "agent-c.4",
        "gate-1.3",
    ];
    for name in stored {
        std::fs::create_dir_all(harness.results.join(name)).unwrap();
    }
    let first = admin(addr, "GET", "/internal/v1/results?limit=2", None);
    assert_eq!(first.status, 200);
    assert_eq!(
        first.json(),
        json!({"results": ["agent-a.1", "agent-b.1"], "next_after": "agent-b.1"})
    );
    let mut walked = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..stored.len() {
        let target = after.as_ref().map_or_else(
            || "/internal/v1/results?limit=2".to_string(),
            |name| format!("/internal/v1/results?after={name}&limit=2"),
        );
        let page = admin(addr, "GET", &target, None);
        assert_eq!(page.status, 200, "{target}");
        let page = page.json();
        let names = page["results"].as_array().unwrap();
        assert!(names.len() <= 2, "{target}: {page}");
        walked.extend(names.iter().map(|name| name.as_str().unwrap().to_string()));
        after = page["next_after"].as_str().map(str::to_string);
        if after.is_none() {
            break;
        }
    }
    assert_eq!(after, None, "the walk ended");
    assert_eq!(walked, stored, "every result once, in order");
    assert_eq!(
        admin(addr, "GET", "/internal/v1/results?after=agent-b.1", None).json(),
        json!({"results": ["agent-b.2", "agent-c.4", "gate-1.3"], "next_after": null})
    );
    // A name no longer stored still starts a page: strictly greater.
    assert_eq!(
        admin(
            addr,
            "GET",
            "/internal/v1/results?after=agent-b.15&limit=1",
            None
        )
        .json(),
        json!({"results": ["agent-b.2"], "next_after": "agent-b.2"})
    );
    for (target, refused) in [
        ("/internal/v1/results?after=..", "bad_after"),
        ("/internal/v1/results?after=agent-a", "bad_after"),
        ("/internal/v1/results?after=a%2Fb.1", "bad_after"),
        ("/internal/v1/results?limit=0", "bad_limit"),
        ("/internal/v1/results?limit=1001", "bad_limit"),
        ("/internal/v1/results?limit=2&limit=3", "bad_query"),
        ("/internal/v1/results?sort=desc", "bad_query"),
    ] {
        let reply = admin(addr, "GET", target, None);
        assert_eq!(reply.status, 400, "{target}");
        assert_eq!(reply.json()["error"], refused, "{target}");
    }
    assert_eq!(
        admin(addr, "DELETE", "/internal/v1/results?limit=2", None).status,
        405
    );
}

fn mask_ws_client(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | opcode);
    if payload.len() <= 125 {
        out.push(0x80 | u8::try_from(payload.len()).unwrap());
    } else {
        out.push(0x80 | 0x7e);
        out.extend_from_slice(&(u16::try_from(payload.len()).unwrap()).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    out
}

fn read_ws_text_or_binary(stream: &mut std::net::TcpStream) -> (u8, Vec<u8>) {
    use std::io::Read as _;
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).unwrap();
    let op = hdr[0] & 0x0F;
    let len = match hdr[1] & 0x7F {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).unwrap();
            usize::from(u16::from_be_bytes(ext))
        }
        n => usize::from(n),
    };
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).unwrap();
    (op, buf)
}

fn sample_bridge_inventory_frame() -> spawn_node_proto::terminal_bridge::BridgeFrame {
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{TerminalLiveState, TerminalOrigin};
    use spawn_node_proto::terminal_bridge::{
        BridgeFrame, NodeTerminalSummary, TerminalInventoryPush,
    };
    use std::collections::BTreeMap;

    let mut labels = BTreeMap::new();
    labels.insert("spawn_owner".to_string(), "supervisor".to_string());
    labels.insert("spawn_terminal".to_string(), "t1".to_string());
    BridgeFrame::Inventory(TerminalInventoryPush {
        seq: 1,
        terminals: vec![NodeTerminalSummary {
            local: "t1".to_string(),
            name: Some("t1".to_string()),
            origin: TerminalOrigin::SpawnManaged {
                owner_session: "supervisor".to_string(),
                terminal_name: "t1".to_string(),
                workspace: None,
            },
            state: TerminalLiveState::Live { pid: Some(123) },
            cwd: "/ws".to_string(),
            title: "Claude".to_string(),
            argv: vec!["claude".to_string()],
            labels,
            cols: 80,
            rows: 24,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::Idle,
            session: None,
            telemetry: None,
            turn: 1,
            keep: true,
        }],
    })
}

fn connect_signed_node_ws(h: &Harness) -> std::net::TcpStream {
    use std::fmt::Write as _;
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use spawn_node_proto::terminal_bridge::{BRIDGE_WS_SUBPROTOCOL, verify_upgrade_response};

    let ws_key = BASE64.encode(b"0123456789abcdef");
    let envelope = signer()
        .sign(Method::Get, "/node/v1/terminal-bridge", 1, now_ms(), b"")
        .unwrap();
    let mut node_tcp = TcpStream::connect(h.addr).unwrap();
    node_tcp
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    node_tcp
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut req = format!(
        "GET /node/v1/terminal-bridge HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Protocol: {BRIDGE_WS_SUBPROTOCOL}\r\n",
        h.addr
    );
    for (k, v) in envelope.to_headers() {
        let _ = write!(req, "{k}: {v}\r\n");
    }
    req.push_str("\r\n");
    node_tcp.write_all(req.as_bytes()).unwrap();
    node_tcp.flush().unwrap();

    let mut head_buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let sep = loop {
        if let Some(pos) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = node_tcp.read(&mut tmp).unwrap();
        assert!(n > 0);
        head_buf.extend_from_slice(&tmp[..n]);
    };
    let head = std::str::from_utf8(&head_buf[..sep]).unwrap();
    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{head}"
    );
    assert!(head.contains("Sec-WebSocket-Protocol: spawn-node-bridge.v1"));
    let header_value = |name: &str| {
        head.lines().skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    };
    let primary_key = header_value("Spawn-Primary-Key").expect("Spawn-Primary-Key");
    let primary_sig = header_value("Spawn-Primary-Sig").expect("Spawn-Primary-Sig");
    let server_time = header_value("Spawn-Server-Time-Ms").expect("Spawn-Server-Time-Ms");
    let req_id = spawn_node_proto::response::RequestId {
        node_id: &envelope.node_id,
        boot_id: &envelope.boot_id,
        seq: envelope.seq,
    };
    verify_upgrade_response(
        &h.gateway.primary_key(),
        req_id,
        primary_key,
        primary_sig,
        server_time,
    )
    .expect("101 response signature verifies over Spawn-Server-Time-Ms");

    // Replaying the same (boot_id, seq) on GET /node/v1/terminal-bridge must fail with 409 replay.
    let mut dup_tcp = TcpStream::connect(h.addr).unwrap();
    dup_tcp
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    dup_tcp.write_all(req.as_bytes()).unwrap();
    let mut dup_buf = [0u8; 1024];
    let n = dup_tcp.read(&mut dup_buf).unwrap();
    let dup_head = String::from_utf8_lossy(&dup_buf[..n]);
    assert!(
        dup_head.starts_with("HTTP/1.1 409 "),
        "replayed seq must fail closed: {dup_head}"
    );
    assert!(
        dup_head.contains("\"replay\""),
        "replayed seq must report replay: {dup_head}"
    );
    node_tcp
}

fn spawn_mock_node_tcp_responder(mut node_tcp: std::net::TcpStream) -> std::thread::JoinHandle<()> {
    use std::io::Write as _;

    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{TerminalLiveState, TerminalOrigin};
    use spawn_node_proto::terminal_bridge::{
        BridgeAttachReady, BridgeFrame, BridgeRpcResponse, BridgeRpcResult, BridgeSnapshotResponse,
        RemoteRawSnapshot, WIRE_DATA, encode_binary_frame, encode_bridge_frame, parse_bridge_frame,
    };

    std::thread::spawn(move || {
        for _ in 0..3 {
            let (op, bytes) = read_ws_text_or_binary(&mut node_tcp);
            assert_eq!(op, 0x1);
            match parse_bridge_frame(&bytes).unwrap() {
                BridgeFrame::SnapshotReq(req) => {
                    let resp = BridgeFrame::SnapshotResp(Box::new(BridgeSnapshotResponse {
                        id: req.id,
                        snapshot: Some(RemoteRawSnapshot {
                            local: req.local,
                            origin: TerminalOrigin::SpawnManaged {
                                owner_session: "supervisor".to_string(),
                                terminal_name: "t1".to_string(),
                                workspace: None,
                            },
                            state: TerminalLiveState::Live { pid: Some(123) },
                            cols: 80,
                            rows: 24,
                            title: None,
                            raw_vt: Some("screen line\x1b[?9001l".to_string()),
                            raw_text: None,
                            how: None,
                            complete: true,
                            why: None,
                            osc_status: None,
                            agent: Some("claude".to_string()),
                            agent_status: AgentStatus::Idle,
                            turn: 1,
                        }),
                        error: None,
                    }));
                    node_tcp
                        .write_all(&mask_ws_client(0x1, &encode_bridge_frame(&resp).unwrap()))
                        .unwrap();
                }
                BridgeFrame::RpcReq(req) => {
                    let resp = BridgeFrame::RpcResp(BridgeRpcResponse {
                        id: req.id,
                        result: Some(BridgeRpcResult::Keys {
                            status: Some("idle".to_string()),
                            turn: 2,
                        }),
                        error: None,
                    });
                    node_tcp
                        .write_all(&mask_ws_client(0x1, &encode_bridge_frame(&resp).unwrap()))
                        .unwrap();
                }
                BridgeFrame::AttachOpen(open) => {
                    let ready = BridgeFrame::AttachReady(BridgeAttachReady {
                        stream_id: open.stream_id.clone(),
                        resize_notifications: true,
                        error: None,
                    });
                    node_tcp
                        .write_all(&mask_ws_client(0x1, &encode_bridge_frame(&ready).unwrap()))
                        .unwrap();
                    let bin = encode_binary_frame(&open.stream_id, WIRE_DATA, b"live!").unwrap();
                    node_tcp.write_all(&mask_ws_client(0x2, &bin)).unwrap();
                    let (op2, credit_bytes) = read_ws_text_or_binary(&mut node_tcp);
                    assert_eq!(op2, 0x1);
                    match parse_bridge_frame(&credit_bytes).unwrap() {
                        BridgeFrame::AttachCredit(c) => assert_eq!(c.bytes, 5),
                        other => panic!("expected AttachCredit, got {other:?}"),
                    }
                }
                other => panic!("unexpected WS request: {other:?}"),
            }
        }
    })
}

fn verify_admin_attach_relay_over_tcp(admin_addr: SocketAddr) {
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;

    use spawn_node_proto::terminal_bridge::{ADMIN_RELAY_SUBPROTOCOL, WIRE_CREDIT, WIRE_DATA};

    let mut relay = TcpStream::connect(admin_addr).unwrap();
    relay
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let upgrade_req = format!(
        "GET /internal/v1/terminals/orb/t1/attach?scope=spawn_managed_only&cols=80&rows=24 HTTP/1.1\r\nHost: {admin_addr}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: Upgrade\r\nUpgrade: {ADMIN_RELAY_SUBPROTOCOL}\r\n\r\n"
    );
    relay.write_all(upgrade_req.as_bytes()).unwrap();
    let mut admin_head = Vec::new();
    let mut rbuf = [0u8; 1024];
    let rsep = loop {
        if let Some(p) = admin_head.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = relay.read(&mut rbuf).unwrap();
        assert!(n > 0);
        admin_head.extend_from_slice(&rbuf[..n]);
    };
    let rhead_text = std::str::from_utf8(&admin_head[..rsep]).unwrap();
    assert!(
        rhead_text.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{rhead_text}"
    );
    assert!(rhead_text.contains("X-Herdr-Resize-Notifications: 1"));
    let mut wire_bytes = admin_head[rsep + 4..].to_vec();
    while wire_bytes.len() < 14 {
        let n = relay.read(&mut rbuf).unwrap();
        assert!(n > 0);
        wire_bytes.extend_from_slice(&rbuf[..n]);
    }
    assert_eq!(u32::from_le_bytes(wire_bytes[0..4].try_into().unwrap()), 1);
    assert_eq!(wire_bytes[4], WIRE_DATA);
    assert_eq!(u32::from_le_bytes(wire_bytes[5..9].try_into().unwrap()), 5);
    assert_eq!(&wire_bytes[9..14], b"live!");

    let mut credit_wire = Vec::new();
    credit_wire.extend_from_slice(&1u32.to_le_bytes());
    credit_wire.push(WIRE_CREDIT);
    credit_wire.extend_from_slice(&4u32.to_le_bytes());
    credit_wire.extend_from_slice(&5u32.to_le_bytes());
    relay.write_all(&credit_wire).unwrap();
}

#[test]
fn terminal_bridge_end_to_end_over_tcp_http101() {
    use std::io::Write as _;
    use std::net::TcpListener;

    use spawn_node_gateway::admin::{Admin, AdminToken, spawn as spawn_admin};
    use spawn_node_proto::terminal_bridge::{
        AdminRpcBody, BridgeRpcCommand, BridgeScope, encode_bridge_frame,
    };

    let h = Harness::start("terminal_bridge_tcp", no_database());
    h.gateway.keys().insert_with_name(
        &node_id(),
        common::node_key().public_key(),
        &boot_id(),
        Some("orb".to_string()),
    );
    let admin_bridge = Arc::new(Admin::with_bridge(
        h.artifacts.clone(),
        h.results.clone(),
        AdminToken::new(TOKEN).unwrap(),
        h.gateway.in_flight(),
        h.gateway.terminal_bridge(),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let admin_server = spawn_admin(listener, &admin_bridge).unwrap();
    let admin_addr = admin_server.addr();

    let mut node_tcp = connect_signed_node_ws(&h);
    let inv = sample_bridge_inventory_frame();
    node_tcp
        .write_all(&mask_ws_client(0x1, &encode_bridge_frame(&inv).unwrap()))
        .unwrap();
    node_tcp.flush().unwrap();

    let mut list_reply = None;
    for _ in 0..30 {
        let r = admin(
            admin_addr,
            "GET",
            "/internal/v1/terminals?scope=spawn_managed_only",
            None,
        );
        if r.status == 200
            && r.json()["terminals"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            list_reply = Some(r.json());
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        list_reply.expect("inventory indexed via WS")["terminals"][0]["address"],
        "orb/t1"
    );

    let node_thread = spawn_mock_node_tcp_responder(node_tcp);

    let snap = admin(
        admin_addr,
        "GET",
        "/internal/v1/terminals/orb/t1/snapshot?scope=spawn_managed_only",
        None,
    );
    assert_eq!(snap.status, 200);
    assert_eq!(snap.json()["local"], "t1");

    let rpc_body = serde_json::to_vec(&AdminRpcBody {
        scope: BridgeScope::All,
        command: BridgeRpcCommand::Keys {
            keys: vec!["Enter".to_string()],
        },
    })
    .unwrap();
    let rpc = admin(
        admin_addr,
        "POST",
        "/internal/v1/terminals/orb/t1/rpc",
        Some(&rpc_body),
    );
    assert_eq!(rpc.status, 200);
    assert_eq!(rpc.json()["turn"], 2);

    verify_admin_attach_relay_over_tcp(admin_addr);

    node_thread.join().unwrap();
    h.gateway.terminal_bridge().drain(Duration::from_secs(2));
    assert!(admin_server.drain(Duration::from_secs(2)));
}

fn sample_snapshot_frame(
    id: String,
    local: String,
    vt: &str,
) -> spawn_node_proto::terminal_bridge::BridgeFrame {
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{TerminalLiveState, TerminalOrigin};
    use spawn_node_proto::terminal_bridge::{
        BridgeFrame, BridgeSnapshotResponse, RemoteRawSnapshot,
    };

    BridgeFrame::SnapshotResp(Box::new(BridgeSnapshotResponse {
        id,
        snapshot: Some(RemoteRawSnapshot {
            local,
            origin: TerminalOrigin::SpawnManaged {
                owner_session: "supervisor".to_string(),
                terminal_name: "t1".to_string(),
                workspace: None,
            },
            state: TerminalLiveState::Live { pid: Some(123) },
            cols: 80,
            rows: 24,
            title: None,
            raw_vt: Some(vt.to_string()),
            raw_text: None,
            how: None,
            complete: true,
            why: None,
            osc_status: None,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::Idle,
            turn: 1,
        }),
        error: None,
    }))
}

fn spawn_wait_holding_mock_node(
    mut node_tcp: std::net::TcpStream,
    waits_seen_tx: std::sync::mpsc::Sender<()>,
    release_rx: std::sync::mpsc::Receiver<()>,
) -> std::thread::JoinHandle<()> {
    use std::io::Write as _;

    use spawn_node_gateway::admin::MAX_CONCURRENT_LONG_TERMINAL_WAITS;
    use spawn_node_proto::terminal_bridge::{
        BridgeFrame, BridgeRpcResponse, BridgeRpcResult, encode_bridge_frame, parse_bridge_frame,
    };

    std::thread::spawn(move || {
        let mut held_wait_ids = Vec::new();
        let mut snapshot_answered = false;
        while held_wait_ids.len() < MAX_CONCURRENT_LONG_TERMINAL_WAITS || !snapshot_answered {
            let (op, bytes) = read_ws_text_or_binary(&mut node_tcp);
            assert_eq!(op, 0x1);
            match parse_bridge_frame(&bytes).unwrap() {
                BridgeFrame::RpcReq(req) => {
                    held_wait_ids.push(req.id);
                    if held_wait_ids.len() == MAX_CONCURRENT_LONG_TERMINAL_WAITS {
                        waits_seen_tx.send(()).unwrap();
                    }
                }
                BridgeFrame::SnapshotReq(req) => {
                    let resp = sample_snapshot_frame(req.id, req.local, "fast snapshot\x1b[?9001l");
                    node_tcp
                        .write_all(&mask_ws_client(0x1, &encode_bridge_frame(&resp).unwrap()))
                        .unwrap();
                    snapshot_answered = true;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        release_rx.recv().unwrap();
        for id in held_wait_ids {
            let resp = BridgeFrame::RpcResp(BridgeRpcResponse {
                id,
                result: Some(BridgeRpcResult::Wait {
                    terminal: "orb/t1".to_string(),
                    reason: "status".to_string(),
                    ended: true,
                    exit_code: None,
                    signal: None,
                    from: None,
                    status: Some("idle".to_string()),
                    turn: 3,
                }),
                error: None,
            });
            node_tcp
                .write_all(&mask_ws_client(0x1, &encode_bridge_frame(&resp).unwrap()))
                .unwrap();
        }
    })
}

fn wait_for_admin_terminal(admin_addr: SocketAddr) {
    for _ in 0..30 {
        let r = admin(
            admin_addr,
            "GET",
            "/internal/v1/terminals?scope=spawn_managed_only",
            None,
        );
        if r.status == 200
            && r.json()["terminals"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("admin terminal inventory did not populate in time");
}

#[test]
fn concurrent_terminal_waits_do_not_starve_admin_or_fast_terminal_calls() {
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::mpsc;

    use spawn_node_gateway::admin::{
        Admin, AdminToken, MAX_CONCURRENT_LONG_TERMINAL_WAITS, spawn as spawn_admin,
    };
    use spawn_node_proto::terminal_bridge::{
        AdminRpcBody, BridgeRpcCommand, BridgeScope, encode_bridge_frame,
    };

    let h = Harness::start("terminal_wait_isolation", no_database());
    h.gateway.keys().insert_with_name(
        &node_id(),
        common::node_key().public_key(),
        &boot_id(),
        Some("orb".to_string()),
    );
    let admin_bridge = Arc::new(Admin::with_bridge(
        h.artifacts.clone(),
        h.results.clone(),
        AdminToken::new(TOKEN).unwrap(),
        h.gateway.in_flight(),
        h.gateway.terminal_bridge(),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let admin_server = spawn_admin(listener, &admin_bridge).unwrap();
    let admin_addr = admin_server.addr();

    let mut node_tcp = connect_signed_node_ws(&h);
    let inv = sample_bridge_inventory_frame();
    node_tcp
        .write_all(&mask_ws_client(0x1, &encode_bridge_frame(&inv).unwrap()))
        .unwrap();
    node_tcp.flush().unwrap();

    wait_for_admin_terminal(admin_addr);

    let (waits_seen_tx, waits_seen_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let node_thread = spawn_wait_holding_mock_node(node_tcp, waits_seen_tx, release_rx);

    let wait_body = serde_json::to_vec(&AdminRpcBody {
        scope: BridgeScope::All,
        command: BridgeRpcCommand::Wait {
            after_turn: None,
            output_contains: None,
            timeout_ms: 30_000,
        },
    })
    .unwrap();
    let mut wait_handles = Vec::new();
    for _ in 0..MAX_CONCURRENT_LONG_TERMINAL_WAITS {
        let body = wait_body.clone();
        wait_handles.push(std::thread::spawn(move || {
            admin(
                admin_addr,
                "POST",
                "/internal/v1/terminals/orb/t1/rpc",
                Some(&body),
            )
        }));
    }
    waits_seen_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("long wait slots filled");

    let overflow = admin(
        admin_addr,
        "POST",
        "/internal/v1/terminals/orb/t1/rpc",
        Some(&wait_body),
    );
    assert_eq!(overflow.status, 503);
    assert_eq!(overflow.json()["error"], "terminal_busy");

    let results = admin(admin_addr, "GET", "/internal/v1/results", None);
    assert_eq!(results.status, 200);
    let snap = admin(
        admin_addr,
        "GET",
        "/internal/v1/terminals/orb/t1/snapshot?scope=spawn_managed_only",
        None,
    );
    assert_eq!(snap.status, 200);
    assert_eq!(snap.json()["local"], "t1");

    release_tx.send(()).unwrap();
    for handle in wait_handles {
        let reply = handle.join().unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.json()["turn"], 3);
    }

    node_thread.join().unwrap();
    h.gateway.terminal_bridge().drain(Duration::from_secs(2));
    assert!(admin_server.drain(Duration::from_secs(2)));
}
