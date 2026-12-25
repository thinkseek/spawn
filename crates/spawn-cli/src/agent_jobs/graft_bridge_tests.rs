use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine as _;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_core::authority::FencingVerdict;
use spawn_core::node_proto::result::AgentReturn;
use spawn_postgres::RemoteAgentCompleted;

use super::{
    MirrorInput, REVISION_EPOCH_STRIDE, deliver_to_graft, encode_hex, fencing_epoch,
    missing_base_summary, missing_prerequisite_oids, prerequisite_missing, sign_change_cob,
    utc_rfc3339,
};
use crate::integrate::remote::{
    GRAFT_CONFIG_ENV, GraftEndpoint, parse_graft_repo_slug, parse_graft_url,
    parse_loopback_http_url,
};

fn sample_job() -> RemoteAgentCompleted {
    RemoteAgentCompleted {
        job_id: "job-boot-42".to_string(),
        lease_epoch: 7,
        task_id: Some(108),
        node: "n252".to_string(),
    }
}

fn sample_return(bundle: &[u8]) -> AgentReturn {
    AgentReturn {
        base: "a".repeat(40),
        head: "b".repeat(40),
        bundle_bytes: bundle.len() as u64,
        bundle_sha256: encode_hex(&Sha256::digest(bundle)),
        report: "implemented feature".to_string(),
    }
}

#[test]
fn parse_graft_url_enforces_loopback_only() {
    assert_eq!(
        parse_loopback_http_url("http://127.0.0.1:8420/", GRAFT_CONFIG_ENV)
            .unwrap()
            .port(),
        8420
    );
    assert_eq!(
        parse_loopback_http_url("http://[::1]:9000", GRAFT_CONFIG_ENV)
            .unwrap()
            .port(),
        9000
    );
    assert!(parse_loopback_http_url("https://127.0.0.1:8420", GRAFT_CONFIG_ENV).is_err());
    assert!(parse_loopback_http_url("http://10.0.0.2:8420", GRAFT_CONFIG_ENV).is_err());
    assert!(parse_loopback_http_url("http://127.0.0.1:0", GRAFT_CONFIG_ENV).is_err());

    assert_eq!(
        parse_graft_url("https://graft.nwverse.internal/", GRAFT_CONFIG_ENV).unwrap(),
        GraftEndpoint::Https("https://graft.nwverse.internal".to_string())
    );
    assert_eq!(
        parse_graft_url("https://graft.nwverse.internal:8443/v1", GRAFT_CONFIG_ENV).unwrap(),
        GraftEndpoint::Https("https://graft.nwverse.internal:8443/v1".to_string())
    );
    assert!(matches!(
        parse_graft_url("http://127.0.0.1:8420/", GRAFT_CONFIG_ENV).unwrap(),
        GraftEndpoint::LoopbackHttp(addr) if addr.port() == 8420
    ));
    for bad in [
        "http://graft.nwverse.internal",
        "http://10.0.0.2:8420",
        "https://user:pass@graft.nwverse.internal",
        "https://graft.nwverse.internal?a=b",
        "https://graft.nwverse.internal#frag",
        "https://graft.nwverse.internal/a/../b",
        "https://graft.nwverse.internal:0",
        "https://:8443",
        "ftp://graft.nwverse.internal",
    ] {
        assert!(
            parse_graft_url(bad, GRAFT_CONFIG_ENV).is_err(),
            "expected parse_graft_url rejection for {bad}"
        );
    }
}

#[test]
fn resolve_repo_slug_handles_https_http_ssh_and_rejects_local_or_traversal() {
    assert_eq!(
        parse_graft_repo_slug("https://github.com/nwverse/persona.git").unwrap(),
        ("nwverse".to_string(), "persona".to_string())
    );
    assert_eq!(
        parse_graft_repo_slug("http://127.0.0.1:8420/nwverse/persona.git").unwrap(),
        ("nwverse".to_string(), "persona".to_string())
    );
    assert_eq!(
        parse_graft_repo_slug("git@github.com:thinkseek/graft.git").unwrap(),
        ("thinkseek".to_string(), "graft".to_string())
    );
    assert!(parse_graft_repo_slug("/tmp/local-bare").is_err());
    assert!(parse_graft_repo_slug("https://github.com/../evil").is_err());
}

#[test]
fn sign_change_cob_produces_verifiable_ed25519_canonical_wire() {
    let seed_hex = "11".repeat(32);
    let job = sample_job();
    let returned = sample_return(b"bundle-bytes");
    let input = MirrorInput {
        source: "https://github.com/nwverse/persona.git",
        task_id: 108,
        task_revisions: 0,
        job: &job,
        actor: "agent-alpha",
        title: "add decentralized bridge",
        returned: &returned,
        bundle_path: None,
    };
    let cob = sign_change_cob(&seed_hex, "nwverse", "persona", &input, 7).unwrap();
    assert_eq!(cob["version"], 1);
    assert_eq!(cob["kind"], "change");
    assert_eq!(cob["repo"], "nwverse/persona");
    assert_eq!(cob["id"], "spawn-108");
    assert_eq!(cob["seq"], 7);
    let payload_hash = encode_hex(&Sha256::digest(
        serde_json::to_vec(&cob["payload"]).unwrap(),
    ));
    let pub_hex = cob["author_pub_key"].as_str().unwrap();
    let ts = cob["timestamp"].as_str().unwrap();
    let sig_hex = cob["signature"].as_str().unwrap();
    let msg =
        format!("graft:cob:v1|1|change|nwverse/persona|spawn-108|7|{pub_hex}|{ts}|{payload_hash}");
    let decode = |s: &str| -> Vec<u8> {
        s.as_bytes()
            .chunks_exact(2)
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect()
    };
    UnparsedPublicKey::new(&ED25519, &decode(pub_hex))
        .verify(msg.as_bytes(), &decode(sig_hex))
        .expect("Ed25519 canonical COB signature must verify");
    assert_eq!(utc_rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    assert_eq!(
        utc_rfc3339(UNIX_EPOCH + Duration::from_secs(1_734_512_401)),
        "2024-12-18T09:00:01Z"
    );
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_mock_ingest_server() -> (std::net::SocketAddr, thread::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        let mut expected_total = None;
        loop {
            let n = stream.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if expected_total.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let headers = String::from_utf8_lossy(&buf[..pos]);
                let cl = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                expected_total = Some(pos + 4 + cl);
            }
            if expected_total.is_some_and(|need| buf.len() >= need) {
                break;
            }
        }
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let headers = String::from_utf8_lossy(&buf[..split]).to_string();
        let body: Value = serde_json::from_slice(&buf[split + 4..]).unwrap();
        let resp_body = json!({
            "fencing_verdict": {"kind": "accepted"},
            "change": {
                "number": 42,
                "mergeability": {"kind": "clean"},
                "touched_paths": ["crates/spawn-cli/src/agent_jobs.rs"]
            },
            "cob_ref": "refs/graft/cob/change/spawn-108"
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{resp_body}\r\n0\r\n\r\n",
            resp_body.len()
        );
        stream.write_all(resp.as_bytes()).unwrap();
        (headers, body)
    });
    (addr, handle)
}

#[test]
fn deliver_to_graft_posts_exact_spawn_wire_and_handles_chunked_response() {
    let scratch = spawn_host::Scratch::new("graft-bridge");
    let bundle_bytes = b"# v2 git bundle\nfake-pack-payload\n";
    let bundle_path = scratch.path().join("agent.bundle");
    std::fs::write(&bundle_path, bundle_bytes).unwrap();

    let (addr, server) = spawn_mock_ingest_server();
    let cfg_path = scratch.path().join("spawn-graft.json");
    std::fs::write(
        &cfg_path,
        json!({
            "url": format!("http://{addr}"),
            "token": "secret-graft-bearer-token-012345",
            "signing_key": "22".repeat(32),
            "repos": {
                "nwverse/persona": "mirror"
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let job = sample_job();
    let returned = sample_return(bundle_bytes);
    let input = MirrorInput {
        source: "https://github.com/nwverse/persona.git",
        task_id: 108,
        task_revisions: 0,
        job: &job,
        actor: "agent-alpha",
        title: "wire spawn bundle ingest",
        returned: &returned,
        bundle_path: Some(&bundle_path),
    };
    let env_map = HashMap::from([(GRAFT_CONFIG_ENV, cfg_path.display().to_string())]);
    let lookup = |k: &str| env_map.get(k).cloned();

    // Global blast-radius safety: unlisted repos default to "off" and never hit Graft.
    let unrelated = MirrorInput {
        source: "https://github.com/thinkseek/spawn.git",
        ..input
    };
    assert_eq!(deliver_to_graft(&lookup, &unrelated).unwrap(), None);
    let local_bare = MirrorInput {
        source: "/tmp/local-bare-repo",
        ..input
    };
    assert_eq!(deliver_to_graft(&lookup, &local_bare).unwrap(), None);

    let res = deliver_to_graft(&lookup, &input).unwrap().unwrap();
    let (headers, body) = server.join().unwrap();

    assert!(headers.starts_with("POST /api/v1/spawn/repos/nwverse/persona/ingest-bundle HTTP/1.1"));
    assert!(headers.contains("Authorization: Bearer secret-graft-bearer-token-012345\r\n"));
    assert_eq!(body["owner"], "nwverse");
    assert_eq!(body["name"], "persona");
    assert_eq!(body["task_id"], "108");
    assert_eq!(body["authority"]["node_id"], "n252");
    assert_eq!(body["authority"]["boot_id"], "job-boot-42");
    assert_eq!(body["authority"]["lease_epoch"], 7);
    assert_eq!(body["bundle_sha256"], returned.bundle_sha256);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(body["bundle_base64"].as_str().unwrap())
            .unwrap(),
        bundle_bytes
    );
    assert_eq!(body["signed_change"]["kind"], "change");
    assert_eq!(res.fencing_verdict, FencingVerdict::Accepted {});
    assert_eq!(res.change["number"], 42);
    assert_eq!(res.change["mergeability"]["kind"], "clean");
    assert_eq!(
        res.change["touched_paths"],
        json!(["crates/spawn-cli/src/agent_jobs.rs"])
    );
    assert_eq!(res.cob_ref, "refs/graft/cob/change/spawn-108");

    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(deliver_to_graft(&lookup, &input).is_err());

    let empty = |_k: &str| None;
    assert_eq!(deliver_to_graft(&empty, &input).unwrap(), None);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MockCall {
    method: String,
    path: String,
}

/// Scripted ingest behaviour for the multi-request mock Graft server.
#[derive(Clone, Copy)]
enum IngestScript {
    /// Every ingest succeeds immediately.
    Ok,
    /// First ingest reports a missing prerequisite; the retry succeeds.
    PrerequisiteOnce,
    /// Every ingest reports the same missing prerequisite.
    PrerequisiteAlways,
    /// A non-prerequisite HTTP 400 (bundle mismatch).
    Mismatch400,
    /// HTTP 500 from Graft.
    Server500,
    /// Prerequisite 400 followed by a failing refresh endpoint.
    Sync500,
}

struct MockGraft {
    addr: SocketAddr,
    calls: Arc<Mutex<Vec<MockCall>>>,
    ingest_bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    ingest_count: Arc<Mutex<u32>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockGraft {
    fn spawn(script: IngestScript, detail_mode: Option<&'static str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ingest_bodies = Arc::new(Mutex::new(Vec::new()));
        let ingest_count = Arc::new(Mutex::new(0_u32));
        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = thread::spawn({
            let calls = Arc::clone(&calls);
            let ingest_bodies = Arc::clone(&ingest_bodies);
            let ingest_count = Arc::clone(&ingest_count);
            let shutdown = Arc::clone(&shutdown);
            move || {
                while !shutdown.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    handle_connection(
                        &mut stream,
                        script,
                        detail_mode,
                        &calls,
                        &ingest_bodies,
                        &ingest_count,
                    );
                }
            }
        });
        Self {
            addr,
            calls,
            ingest_bodies,
            ingest_count,
            shutdown,
            handle: Some(handle),
        }
    }

    fn calls(&self) -> Vec<MockCall> {
        self.calls.lock().unwrap().clone()
    }

    fn ingest_count(&self) -> u32 {
        *self.ingest_count.lock().unwrap()
    }

    fn ingest_bodies(&self) -> Vec<Value> {
        self.ingest_bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| serde_json::from_slice(b).unwrap())
            .collect()
    }
}

impl Drop for MockGraft {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Unblock the accept() call so the server thread can observe shutdown.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut expected_total: Option<usize> = None;
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if expected_total.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let headers = String::from_utf8_lossy(&buf[..pos]);
            let content_length = headers
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            expected_total = Some(pos + 4 + content_length);
        }
        if expected_total.is_some_and(|need| buf.len() >= need) {
            break;
        }
    }
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&buf[..split]).to_string();
    let body = buf[split + 4..].to_vec();
    let request_line = headers.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    Some((method, path, body))
}

fn http_error(status: u16, error: &str) -> (u16, &'static str, String) {
    let reason = match status {
        400 => "Bad Request",
        500 => "Internal Server Error",
        _ => "Error",
    };
    (status, reason, json!({ "error": error }).to_string())
}

fn ingest_success_response() -> (u16, &'static str, String) {
    (
        200,
        "OK",
        json!({
            "fencing_verdict": {"kind": "accepted"},
            "change": {
                "number": 42,
                "mergeability": {"kind": "clean"},
                "touched_paths": ["crates/spawn-cli/src/agent_jobs.rs"]
            },
            "cob_ref": "refs/graft/cob/change/spawn-108"
        })
        .to_string(),
    )
}

/// Mirrors Graft's real `git bundle unbundle` failure: git's stderr is wrapped
/// in the JSON `error` string with escaped newlines and the missing 40-hex OID.
fn prerequisite_failure_response() -> (u16, &'static str, String) {
    let missing = "c".repeat(40);
    let error = format!(
        "internal error: git bundle unbundle failed: Repository lacks these \
         prerequisite commits:\nerror: {missing}\n"
    );
    http_error(400, &error)
}

fn handle_connection(
    stream: &mut TcpStream,
    script: IngestScript,
    detail_mode: Option<&'static str>,
    calls: &Mutex<Vec<MockCall>>,
    ingest_bodies: &Mutex<Vec<Vec<u8>>>,
    ingest_count: &Mutex<u32>,
) {
    let Some((method, path, body)) = read_http_request(stream) else {
        return;
    };
    calls.lock().unwrap().push(MockCall {
        method: method.clone(),
        path: path.clone(),
    });
    let (status, reason, response_body) = if path.ends_with("/ingest-bundle") {
        let attempt = {
            let mut count = ingest_count.lock().unwrap();
            *count += 1;
            *count
        };
        ingest_bodies.lock().unwrap().push(body);
        let prerequisite = matches!(
            script,
            IngestScript::PrerequisiteAlways | IngestScript::Sync500
        ) || (matches!(script, IngestScript::PrerequisiteOnce) && attempt == 1);
        if prerequisite {
            prerequisite_failure_response()
        } else {
            match script {
                IngestScript::Mismatch400 => {
                    http_error(400, "bundle sha256 mismatch: want 0123456789abcdef")
                }
                IngestScript::Server500 => {
                    http_error(500, "internal error: storage backend failure")
                }
                _ => ingest_success_response(),
            }
        }
    } else if path.ends_with("/shadow/sync") || path.ends_with("/peer/sync") {
        if matches!(script, IngestScript::Sync500) {
            http_error(500, "internal error: upstream fetch failed")
        } else {
            (200, "OK", "{}".to_string())
        }
    } else if path.ends_with("/leases") {
        (200, "OK", "{}".to_string())
    } else if method == "GET" && path == "/api/v1/repos/nwverse/persona" {
        match detail_mode {
            Some(mode) => (200, "OK", json!({ "mode": mode }).to_string()),
            None => http_error(500, "internal error: repo detail unavailable"),
        }
    } else {
        http_error(404, "not found")
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
        response_body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

fn write_graft_config(dir: &Path, addr: SocketAddr, repo_mode: &str) -> PathBuf {
    let cfg_path = dir.join("spawn-graft.json");
    std::fs::write(
        &cfg_path,
        json!({
            "url": format!("http://{addr}"),
            "token": "secret-graft-bearer-token-012345",
            "repos": { "nwverse/persona": repo_mode }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    cfg_path
}

fn bridge_input<'a>(
    job: &'a RemoteAgentCompleted,
    returned: &'a AgentReturn,
    bundle_path: &'a Path,
) -> MirrorInput<'a> {
    MirrorInput {
        source: "https://github.com/nwverse/persona.git",
        task_id: 108,
        task_revisions: 0,
        job,
        actor: "agent-alpha",
        title: "wire spawn bundle ingest",
        returned,
        bundle_path: Some(bundle_path),
    }
}

fn config_lookup(cfg_path: &Path) -> impl Fn(&str) -> Option<String> {
    let env_map = HashMap::from([(GRAFT_CONFIG_ENV, cfg_path.display().to_string())]);
    move |key: &str| env_map.get(key).cloned()
}

#[test]
fn prerequisite_detection_and_missing_oid_extraction() {
    assert!(prerequisite_missing(
        "HTTP 400: {\"error\":\"Repository lacks these prerequisite commits\"}"
    ));
    assert!(prerequisite_missing(
        "HTTP 400: The bundle requires this ref"
    ));
    assert!(!prerequisite_missing(
        "HTTP 400: bundle sha256 mismatch: want deadbeef"
    ));

    let missing = "c".repeat(40);
    // Escaped newlines as they appear inside Graft's JSON error string.
    let error = format!(
        "HTTP 400: {{\"error\":\"unbundle failed: Repository lacks these \
         prerequisite commits:\\nerror: {missing}\\n\"}}"
    );
    assert_eq!(missing_prerequisite_oids(&error), vec![missing.clone()]);

    let job = sample_job();
    let returned = sample_return(b"bundle");
    let input = MirrorInput {
        source: "https://github.com/nwverse/persona.git",
        task_id: 108,
        task_revisions: 0,
        job: &job,
        actor: "agent-alpha",
        title: "t",
        returned: &returned,
        bundle_path: None,
    };
    let summary = missing_base_summary(&input, &error);
    assert!(summary.contains(&returned.base));
    assert!(summary.contains(&missing));
}

#[test]
fn prerequisite_missing_refreshes_mirror_and_retries_identical_ingest() {
    let scratch = spawn_host::Scratch::new("graft-bridge-retry");
    let bundle_bytes = b"# v2 git bundle\nfake-pack-payload\n";
    let bundle_path = scratch.path().join("agent.bundle");
    std::fs::write(&bundle_path, bundle_bytes).unwrap();

    let server = MockGraft::spawn(IngestScript::PrerequisiteOnce, Some("shadow_read_only"));
    let cfg_path = write_graft_config(scratch.path(), server.addr, "mirror");
    let lookup = config_lookup(&cfg_path);

    let job = sample_job();
    let returned = sample_return(bundle_bytes);
    let input = bridge_input(&job, &returned, &bundle_path);

    let resp = deliver_to_graft(&lookup, &input)
        .expect("refresh + retry should recover")
        .expect("repo configured for mirroring");
    assert_eq!(resp.change["number"], 42);

    let calls = server.calls();
    let paths: Vec<&str> = calls.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "/api/v1/spawn/repos/nwverse/persona/ingest-bundle",
            "/api/v1/repos/nwverse/persona",
            "/api/v1/repos/nwverse/persona/shadow/sync",
            "/api/v1/spawn/repos/nwverse/persona/ingest-bundle",
            "/api/v1/repos/nwverse/persona/leases",
        ]
    );
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[1].method, "GET");
    assert_eq!(calls[2].method, "POST");
    assert_eq!(server.ingest_count(), 2, "exactly one retry");

    // The retry is the same idempotent bundle request.
    let bodies = server.ingest_bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(bodies[0]["base_oid"], returned.base);
    assert_eq!(bodies[0]["head_oid"], returned.head);
}

#[test]
fn refresh_endpoint_follows_graft_mode_with_config_fallback() {
    // (Graft detail mode, Spawn-side configured mode, expected sync suffix)
    let cases: [(Option<&'static str>, &str, &str); 5] = [
        // Graft's own mode wins over the possibly stale Spawn config.
        (Some("primary"), "mirror", "peer/sync"),
        (Some("shadow_read_only"), "primary", "shadow/sync"),
        (Some("shadow_write_through"), "mirror", "shadow/sync"),
        // Detail unavailable: fall back to the Spawn config mode.
        (None, "primary", "peer/sync"),
        (None, "mirror", "shadow/sync"),
    ];
    for (detail_mode, configured_mode, expected_suffix) in cases {
        let scratch = spawn_host::Scratch::new("graft-bridge-mode");
        let bundle_path = scratch.path().join("agent.bundle");
        std::fs::write(&bundle_path, b"# v2 git bundle\npayload\n").unwrap();

        let server = MockGraft::spawn(IngestScript::PrerequisiteOnce, detail_mode);
        let cfg_path = write_graft_config(scratch.path(), server.addr, configured_mode);
        let lookup = config_lookup(&cfg_path);

        let job = sample_job();
        let returned = sample_return(b"# v2 git bundle\npayload\n");
        let input = bridge_input(&job, &returned, &bundle_path);

        let resp = deliver_to_graft(&lookup, &input)
            .expect("refresh + retry should recover")
            .expect("repo configured for mirroring");
        assert_eq!(resp.change["number"], 42);

        let calls = server.calls();
        let sync_calls: Vec<&MockCall> =
            calls.iter().filter(|c| c.path.ends_with("/sync")).collect();
        assert_eq!(
            sync_calls.len(),
            1,
            "detail={detail_mode:?} config={configured_mode}: expected one refresh"
        );
        assert!(
            sync_calls[0].path.ends_with(expected_suffix),
            "detail={detail_mode:?} config={configured_mode}: got {}",
            sync_calls[0].path
        );
        assert_eq!(server.ingest_count(), 2);
    }
}

#[test]
fn non_prerequisite_400_and_500_fail_without_refresh_or_retry() {
    for script in [IngestScript::Mismatch400, IngestScript::Server500] {
        let scratch = spawn_host::Scratch::new("graft-bridge-no-retry");
        let bundle_path = scratch.path().join("agent.bundle");
        std::fs::write(&bundle_path, b"bundle-bytes").unwrap();

        let server = MockGraft::spawn(script, Some("primary"));
        let cfg_path = write_graft_config(scratch.path(), server.addr, "primary");
        let lookup = config_lookup(&cfg_path);

        let job = sample_job();
        let returned = sample_return(b"bundle-bytes");
        let input = bridge_input(&job, &returned, &bundle_path);

        let error =
            deliver_to_graft(&lookup, &input).expect_err("non-prerequisite failures must surface");
        assert!(error.starts_with("HTTP "), "error was {error}");
        assert!(!error.contains("sync"), "no refresh should run: {error}");
        assert_eq!(server.ingest_count(), 1, "no unbounded retry");
        assert!(
            server.calls().iter().all(|c| !c.path.contains("/sync")),
            "no sync endpoint should be called"
        );
    }
}

#[test]
fn persistent_prerequisite_failure_is_bounded_and_reports_missing_base() {
    let scratch = spawn_host::Scratch::new("graft-bridge-persistent");
    let bundle_path = scratch.path().join("agent.bundle");
    std::fs::write(&bundle_path, b"bundle-bytes").unwrap();

    let server = MockGraft::spawn(IngestScript::PrerequisiteAlways, Some("shadow_read_only"));
    let cfg_path = write_graft_config(scratch.path(), server.addr, "mirror");
    let lookup = config_lookup(&cfg_path);

    let job = sample_job();
    let returned = sample_return(b"bundle-bytes");
    let input = bridge_input(&job, &returned, &bundle_path);

    let error = deliver_to_graft(&lookup, &input).expect_err("must fail after one retry");
    let missing = "c".repeat(40);
    assert!(error.contains(&returned.base), "base reported: {error}");
    assert!(error.contains(&missing), "missing OID reported: {error}");
    assert!(
        error.contains("still absent after shadow sync refresh and one retry"),
        "retry outcome reported: {error}"
    );
    assert_eq!(server.ingest_count(), 2, "at most one retry");
    let calls = server.calls();
    assert_eq!(
        calls.iter().filter(|c| c.path.ends_with("/sync")).count(),
        1,
        "exactly one refresh"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.path.ends_with("/ingest-bundle"))
            .count(),
        2
    );
}

#[test]
fn failed_refresh_surfaces_missing_base_and_refresh_error() {
    let scratch = spawn_host::Scratch::new("graft-bridge-sync-fail");
    let bundle_path = scratch.path().join("agent.bundle");
    std::fs::write(&bundle_path, b"bundle-bytes").unwrap();

    let server = MockGraft::spawn(IngestScript::Sync500, Some("shadow_read_only"));
    let cfg_path = write_graft_config(scratch.path(), server.addr, "mirror");
    let lookup = config_lookup(&cfg_path);

    let job = sample_job();
    let returned = sample_return(b"bundle-bytes");
    let input = bridge_input(&job, &returned, &bundle_path);

    let error = deliver_to_graft(&lookup, &input).expect_err("refresh failure must surface");
    assert!(error.contains(&returned.base), "base reported: {error}");
    assert!(
        error.contains("refresh via /shadow/sync failed"),
        "refresh failure reported: {error}"
    );
    assert!(
        error.contains("upstream fetch failed"),
        "upstream error kept: {error}"
    );
    assert_eq!(
        server.ingest_count(),
        1,
        "no ingest retry when refresh fails"
    );
}

#[test]
fn base_present_mirrors_on_first_attempt_without_refresh() {
    let scratch = spawn_host::Scratch::new("graft-bridge-first");
    let bundle_path = scratch.path().join("agent.bundle");
    std::fs::write(&bundle_path, b"# v2 git bundle\npayload\n").unwrap();

    let server = MockGraft::spawn(IngestScript::Ok, Some("primary"));
    let cfg_path = write_graft_config(scratch.path(), server.addr, "primary");
    let lookup = config_lookup(&cfg_path);

    let job = sample_job();
    let returned = sample_return(b"# v2 git bundle\npayload\n");
    let input = bridge_input(&job, &returned, &bundle_path);

    let resp = deliver_to_graft(&lookup, &input)
        .expect("first attempt should succeed")
        .expect("repo configured for mirroring");
    assert_eq!(resp.change["number"], 42);

    let calls = server.calls();
    assert_eq!(calls.len(), 2, "ingest plus best-effort lease only");
    assert!(calls[0].path.ends_with("/ingest-bundle"));
    assert!(calls[1].path.ends_with("/leases"));
    assert_eq!(server.ingest_count(), 1);
}

fn run_test_git(cwd: &Path, args: &[&str]) -> String {
    let out = spawn_host::test_git_command()
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn seed_live_graft_repo(
    scratch_root: &Path,
    addr: &str,
    git_url: &str,
    bearer_token: &str,
) -> (std::path::PathBuf, std::path::PathBuf, AgentReturn) {
    let create_body = br#"{"owner":"nwverse","name":"spawn-e2e","default_branch":"main"}"#;
    let create_req = format!(
        "POST /api/v1/repos HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {bearer_token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        create_body.len()
    );
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.write_all(create_req.as_bytes()).unwrap();
    s.write_all(create_body).unwrap();
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    assert!(resp.contains("201"), "create repo failed: {resp}");

    let seed = [0x33_u8; 32];
    let seed_hex = encode_hex(&seed);
    let kp = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    let pub_hex = encode_hex(kp.public_key().as_ref());
    let cfg_path = scratch_root.join("spawn-graft.json");
    std::fs::write(
        &cfg_path,
        json!({
            "url": format!("http://{addr}"),
            "token": bearer_token,
            "signing_key": seed_hex,
            "default_mode": "off",
            "repos": {"nwverse/spawn-e2e": "mirror"}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let work = scratch_root.join("work");
    std::fs::create_dir_all(work.join(".graft")).unwrap();
    run_test_git(&work, &["init", "-b", "main"]);
    run_test_git(&work, &["config", "user.name", "spawn-e2e"]);
    run_test_git(&work, &["config", "user.email", "e2e@localhost"]);
    std::fs::write(
        work.join(".graft/delegates.json"),
        json!({
            "version": 1,
            "quorum": 1,
            "sequencer_pub_key": pub_hex,
            "delegates": [{"id": "spawn-rust", "pub_key": pub_hex, "roles": ["delegate", "sequencer", "attester"]}]
        })
        .to_string(),
    )
    .unwrap();
    run_test_git(&work, &["add", "."]);
    run_test_git(&work, &["commit", "-m", "base delegates"]);
    let base_oid = run_test_git(&work, &["rev-parse", "HEAD"]);
    run_test_git(&work, &["remote", "add", "origin", git_url]);
    let push_out = spawn_host::test_git_command()
        .current_dir(&work)
        .args(["push", "-u", "origin", "main"])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Bearer {bearer_token}"),
        )
        .output()
        .unwrap();
    assert!(
        push_out.status.success(),
        "push main failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    run_test_git(&work, &["checkout", "-b", "task-108"]);
    std::fs::write(work.join("hello.txt"), "rust spawn -> graft\n").unwrap();
    run_test_git(&work, &["add", "hello.txt"]);
    run_test_git(&work, &["commit", "-m", "worker deliverable"]);
    let head_oid = run_test_git(&work, &["rev-parse", "HEAD"]);
    let bundle_path = scratch_root.join("task-108.bundle");
    run_test_git(
        &work,
        &[
            "bundle",
            "create",
            bundle_path.to_str().unwrap(),
            &format!("{base_oid}..HEAD"),
        ],
    );
    let bundle_bytes = std::fs::read(&bundle_path).unwrap();
    let returned = AgentReturn {
        base: base_oid,
        head: head_oid,
        bundle_bytes: bundle_bytes.len() as u64,
        bundle_sha256: encode_hex(&Sha256::digest(&bundle_bytes)),
        report: "cross-language proof".to_string(),
    };
    (cfg_path, bundle_path, returned)
}

#[test]
fn live_graftd_cross_language_bundle_and_cob_ingest_if_installed() {
    let graftd_bin = Path::new("/data01/graft/bin/graftd");
    if !graftd_bin.is_file() {
        return;
    }
    let scratch = spawn_host::Scratch::new("graft-live-e2e");
    let home_dir = scratch.path().join("graft-home");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let addr = format!("127.0.0.1:{port}");

    let init_out = Command::new(graftd_bin)
        .args(["init", "--home"])
        .arg(&home_dir)
        .args(["--listen", &addr])
        .output()
        .expect("run graftd init");
    assert!(
        init_out.status.success(),
        "graftd init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let init_cfg: Value = serde_json::from_str(
        &std::fs::read_to_string(home_dir.join("config/spawn-graft.json")).unwrap(),
    )
    .unwrap();
    let spawn_token = init_cfg["token"].as_str().unwrap().to_string();

    let child = Command::new(graftd_bin)
        .env("GRAFT_HOME", &home_dir)
        .env_remove("GRAFT_AUTH_MODE")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn graftd");
    let _guard = ChildGuard(child);

    let mut ready = false;
    for _ in 0..40 {
        if std::net::TcpStream::connect(&addr).is_ok() {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(ready, "graftd failed to listen on {addr}");

    let git_url = format!("http://{addr}/nwverse/spawn-e2e.git");
    let (cfg_path, bundle_path, returned) =
        seed_live_graft_repo(scratch.path(), &addr, &git_url, &spawn_token);

    let job = sample_job();
    let input = MirrorInput {
        source: &git_url,
        task_id: 108,
        task_revisions: 0,
        job: &job,
        actor: "spawn-rust",
        title: "live cross-language ingest",
        returned: &returned,
        bundle_path: Some(&bundle_path),
    };
    let env_map = HashMap::from([(GRAFT_CONFIG_ENV, cfg_path.display().to_string())]);
    let lookup = |k: &str| env_map.get(k).cloned();

    let res = deliver_to_graft(&lookup, &input).unwrap().unwrap();
    assert_eq!(res.fencing_verdict, FencingVerdict::Accepted {});
    assert_eq!(res.change["mergeability"]["kind"], "clean");
    assert_eq!(res.change["touched_paths"], json!(["hello.txt"]));
    assert_eq!(res.cob_ref, "refs/graft/cob/change/spawn-108");

    let stale_job = RemoteAgentCompleted {
        lease_epoch: 6,
        ..sample_job()
    };
    let stale_input = MirrorInput {
        job: &stale_job,
        ..input
    };
    let stale_err = deliver_to_graft(&lookup, &stale_input).unwrap_err();
    assert!(
        stale_err.contains("HTTP 409"),
        "expected HTTP 409, got {stale_err}"
    );
}

#[test]
fn fencing_epoch_advances_monotonically_across_task_revisions_and_lease_retries() {
    assert_eq!(fencing_epoch(0, 7), 7);
    assert_eq!(fencing_epoch(0, 0), 1);
    assert_eq!(fencing_epoch(-3, 2), 2);
    let rev0_retried = fencing_epoch(0, 3);
    let rev1_fresh = fencing_epoch(1, 1);
    let rev2_fresh = fencing_epoch(2, 1);
    assert_eq!(rev1_fresh, REVISION_EPOCH_STRIDE + 1);
    assert!(rev1_fresh > rev0_retried);
    assert!(rev2_fresh > rev1_fresh);
    assert!(fencing_epoch(1, 2) > rev1_fresh);
}
