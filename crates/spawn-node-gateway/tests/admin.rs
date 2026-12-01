//! The loopback admin bridge (`spawn_node_gateway::admin`): its bearer
//! token, its refusals (a digest mismatch, a path that is not an address),
//! the nodes' listener never serving `/internal/`, and the round trip an
//! integrator on another host makes: an artifact and the registry manifest
//! put, then fetched by a node as before; a node's result stored, read back
//! and reclaimed. The last test runs over a real ledger
//! (`SPAWN_TEST_DATABASE_URL`).

// Each test binary uses part of the shared helpers.
#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::{
    Harness, Reply, Req, boot_id, no_database, node_id, now_ms, read, send_to, signer, v,
};
use serde_json::json;
use spawn_node_gateway::admin::HEADER_ARTIFACT_SIZE;
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::result::ResultMeta;
use spawn_node_proto::{Method, NodeSigner};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{ConnectOptions, PostgresStore, RemoteJobKind, RemoteJobSpec};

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

#[test]
fn the_nodes_listener_never_serves_internal_routes() {
    for prefix in ["", "/gw"] {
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
        for target in [
            format!("{prefix}/internal/v1/artifacts/{digest}"),
            format!("{prefix}/internal/v1/registry-manifest"),
            format!("{prefix}/internal/v1/results/gate-1.1/log"),
            format!("{prefix}/internal"),
        ] {
            for method in ["GET", "HEAD", "PUT", "DELETE"] {
                let body: Option<&[u8]> = (method == "PUT").then_some(&content[..]);
                let reply = harness.send(method, &target, &bearer(TOKEN), body);
                assert_eq!(reply.status, 404, "{method} {target}");
                assert_eq!(reply.json()["error"], "not_found", "{method} {target}");
            }
            // Signed by the node, on a cache hit: still nothing.
            let signed = harness.get(&signer(), &target, 1, &[]);
            assert_eq!(signed.status, 404, "signed GET {target}");
        }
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
    let old = SystemTime::now() - Duration::from_secs(30 * 24 * 3600);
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
    assert!(
        modified > old + Duration::from_secs(3600),
        "mtime refreshed"
    );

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
