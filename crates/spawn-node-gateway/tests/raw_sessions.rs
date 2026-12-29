//! End-to-end PostgreSQL + gateway HTTP contract for `SRW1` source-encrypted
//! verbatim raw session archival (`POST /node/v1/raw-sessions/segments`).

#![allow(clippy::disallowed_methods)]

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use spawn_node_gateway::http::{Server, Timeouts};
use spawn_node_gateway::{Connector, Gateway, Settings, StagingLimits, spawn_with};
use spawn_node_proto::codec::sha256_hex;
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::raw_archive::{
    ArchivePublicKey, ArchiveSecretKey, FEATURE_RAW_ARCHIVE, RAW_SESSION_SEGMENTS_PATH,
    RawArtifactKind, RawSessionSegmentAnswer, RawSessionSegmentMeta, RawSourceKind, build_body,
    open, seal,
};
use spawn_node_proto::{Method, NodeSigner, SigningKey, VERSION};
use spawn_postgres::testing::{TestSchema, test_passfile};
use spawn_postgres::{ConnectOptions, PostgresStore, RawSessionFilter};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn primary_key() -> SigningKey {
    SigningKey::from_seed(&[0x11; 32]).unwrap()
}

fn node_signer() -> NodeSigner {
    let key = SigningKey::from_seed(&[0x22; 32]).unwrap();
    NodeSigner::new(key, "11111111111111111111111111111111").unwrap()
}

fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn send_signed(
    addr: SocketAddr,
    node: &NodeSigner,
    target: &str,
    seq: u64,
    signed_body: &[u8],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let env = node
        .sign(Method::Post, target, seq, now_ms(), signed_body)
        .unwrap();
    let mut stream = TcpStream::connect(addr).unwrap();
    let mut head = format!(
        "POST {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, val) in env.to_headers() {
        let _ = write!(head, "{name}: {val}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap();
        }
    }
    let mut resp = vec![0u8; content_len];
    reader.read_exact(&mut resp).unwrap();
    (status, resp)
}

fn start_gateway(schema: &TestSchema, public_key: &ArchivePublicKey) -> (Server, PathBuf) {
    let sep = if schema.url().contains('?') { '&' } else { '?' };
    let url = format!(
        "{}{sep}options=-csearch_path%3D{}",
        schema.url(),
        schema.name()
    );
    let gw_url = spawn_postgres::role_url_with_passfile(&url, "spawn_node_gateway", None).unwrap();
    let passfile = test_passfile();
    let connector: Connector = Arc::new(move || {
        PostgresStore::connect_with_options(
            &gw_url,
            &ConnectOptions {
                passfile: passfile.clone(),
                statement_timeout: None,
            },
        )
        .map_err(|e| e.to_string())
    });
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("spawn-raw-gw-{}-{seq}", std::process::id()));
    let (artifacts, results, raw_dir) = (
        root.join("artifacts"),
        root.join("results"),
        root.join("raw-sessions"),
    );
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::create_dir_all(&results).unwrap();
    let gw = Arc::new(
        Gateway::new(Settings {
            primary: primary_key(),
            cells: vec!["c0".to_string()],
            public_prefix: String::new(),
            artifacts,
            results,
            cas_dir: None,
            staging_limits: StagingLimits::default(),
            s3_offload: None,
            raw_archive_pubkey: Some(public_key.encode()),
            raw_sessions_dir: Some(raw_dir.clone()),
            clock: Arc::new(now_ms),
            connector,
            db_pool: spawn_node_gateway::DEFAULT_DB_POOL,
            db_acquire_ms: spawn_node_gateway::dbpool::DEFAULT_DB_ACQUIRE_MS,
        })
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = spawn_with(listener, &gw, 4, Timeouts::default()).unwrap();
    (server, raw_dir)
}

fn enroll_and_beat(addr: SocketAddr, owner: &PostgresStore, node: &NodeSigner) -> Ack {
    let token = EnrollToken::new([0x5a; 32], &primary_key().public_key());
    let token_sha = spawn_node_proto::codec::sha256(token.as_str().as_bytes());
    owner
        .node_enroll_token("n252-test", Some("c0"), &token_sha, 60_000)
        .unwrap();
    let spec_bytes = spawn_node_proto::json::to_vec(&json!({
        "v": 1, "name": "n252-test", "cell_id": "c0", "labels": ["linux", "x86_64"],
        "resources_total": {"cores": 8, "mem_mb": 16384, "disk_mb": 100_000},
        "capacities_total": {"gate_sandbox": 1}, "tmpfs_budget_mb": 4096,
        "holds": {}, "versions": {}
    }));
    let mut enroll_body = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{}\",\"spec\":",
        token.as_str(),
        node.key.public_key().to_b64u(),
    )
    .into_bytes();
    enroll_body.extend_from_slice(&spec_bytes);
    enroll_body.push(b'}');
    let (st, body) = send_signed(addr, node, "/node/v1/enroll", 0, &enroll_body, &enroll_body);
    assert_eq!(st, 200, "enroll: {:?}", String::from_utf8_lossy(&body));

    let beat_body = spawn_node_proto::json::to_vec(&json!({
        "v": 1, "cell_id": "c0", "state": "idle", "edge": "timer",
        "spec_sha256": sha256_hex(&spec_bytes),
        "capacities": {"gate_sandbox": {"free": 1, "total": 1}},
        "tmpfs_budget_mb": {"free": 4096, "total": 4096}
    }));
    let (st, body) = send_signed(addr, node, "/node/v1/heartbeat", 1, &beat_body, &beat_body);
    assert_eq!(st, 200, "beat: {:?}", String::from_utf8_lossy(&body));
    Ack::parse(&body).unwrap()
}

fn post_segment(
    addr: SocketAddr,
    node: &NodeSigner,
    seq: u64,
    meta: &RawSessionSegmentMeta,
    payload: &[u8],
) -> (u16, Vec<u8>) {
    let line = meta.to_bytes();
    let body = build_body(&line, payload);
    send_signed(addr, node, RAW_SESSION_SEGMENTS_PATH, seq, &line, &body)
}

fn assert_dedup_and_gzip_upload(
    addr: SocketAddr,
    node: &NodeSigner,
    secret_key: &ArchiveSecretKey,
    raw_dir: &std::path::Path,
    orig: (&[u8], &RawSessionSegmentMeta, &RawSessionSegmentAnswer),
) {
    let (plain, good_meta, orig_ans) = orig;
    let public_key = secret_key.public_key();
    // 4b. Re-sealed identical plaintext (different ephemeral key -> different object_key)
    //     must deduplicate to original storage_key and delete the redundant newly written blob.
    let resealed = seal(&public_key, plain).unwrap();
    assert_ne!(sha256_hex(&resealed), good_meta.ciphertext_sha256);
    let resealed_meta = RawSessionSegmentMeta {
        ciphertext_bytes: resealed.len() as u64,
        ciphertext_sha256: sha256_hex(&resealed),
        ..good_meta.clone()
    };
    let (st_re, re_body) = post_segment(addr, node, 5, &resealed_meta, &resealed);
    assert_eq!(
        st_re,
        200,
        "resealed dup: {}",
        String::from_utf8_lossy(&re_body)
    );
    let re_ans: RawSessionSegmentAnswer = serde_json::from_slice(&re_body).unwrap();
    assert!(re_ans.deduplicated);
    assert_eq!(re_ans.segment_id, orig_ans.segment_id);
    assert_eq!(re_ans.storage_key, orig_ans.storage_key);
    assert_eq!(
        count_files(raw_dir),
        1,
        "dedup hit with new object_key must delete redundant newly written blob"
    );

    // 4c. Gzip-compressed SRW1_FLAG_GZIP segment uploads, shrinks ciphertext, and decrypts verbatim.
    let gz_plain =
        b"{\"role\":\"assistant\",\"content\":\"repeat-for-gzip-e2e-verification-0123456789\"}\n"
            .repeat(16);
    let gz_sealed = seal(&public_key, &gz_plain).unwrap();
    assert_eq!(gz_sealed[4], spawn_node_proto::raw_archive::SRW1_FLAG_GZIP);
    assert!(gz_sealed.len() < gz_plain.len());
    let gz_meta = RawSessionSegmentMeta {
        session_key: "job:agent-1:native-gz".into(),
        logical_path: "jobs/agent-1/1/native-gz.jsonl".into(),
        plain_bytes: gz_plain.len() as u64,
        plain_sha256: sha256_hex(&gz_plain),
        ciphertext_bytes: gz_sealed.len() as u64,
        ciphertext_sha256: sha256_hex(&gz_sealed),
        ..good_meta.clone()
    };
    let (st_gz, gz_body) = post_segment(addr, node, 6, &gz_meta, &gz_sealed);
    assert_eq!(
        st_gz,
        200,
        "gzip upload: {}",
        String::from_utf8_lossy(&gz_body)
    );
    let gz_ans: RawSessionSegmentAnswer = serde_json::from_slice(&gz_body).unwrap();
    let gz_stored = std::fs::read(raw_dir.join(&gz_ans.storage_key)).unwrap();
    assert_eq!(open(secret_key, &gz_stored).unwrap(), gz_plain);
    assert_eq!(count_files(raw_dir), 2);
}

#[test]
fn raw_session_segment_srw1_e2e_and_fail_closed_plaintext_rejection() {
    let schema = TestSchema::new("raw_sessions_e2e");
    let owner = schema.store();
    let secret_key = ArchiveSecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    let (server, raw_dir) = start_gateway(&schema, &public_key);
    let addr = server.addr();
    let node = node_signer();

    // 1. Enroll + heartbeat advertises non-secret raw_archive_pubkey + feature flag.
    let ack = enroll_and_beat(addr, &owner, &node);
    assert_eq!(
        ack.raw_archive_pubkey.as_deref(),
        Some(public_key.encode().as_str())
    );
    assert_eq!(
        ack.features
            .as_ref()
            .and_then(|f| f.get(FEATURE_RAW_ARCHIVE)),
        Some(&1)
    );

    // 2. Fail-closed: plaintext upload pretending to be ciphertext MUST be refused with 400.
    let plain = b"{\"role\":\"user\",\"content\":\"sk-ant-verbatim-secret-do-not-drop\"}\n";
    let bad_meta = RawSessionSegmentMeta {
        v: VERSION,
        cell_id: "c0".into(),
        source_kind: RawSourceKind::SpawnRemoteJob,
        engine: "claude".into(),
        artifact_kind: RawArtifactKind::NativeTranscript,
        session_key: "job:agent-1:native".into(),
        logical_path: "jobs/agent-1/1/native.jsonl".into(),
        job_id: Some("agent-1".into()),
        lease_epoch: Some(1),
        spawn_session_id: Some("sess-1".into()),
        native_session_id: Some("native-1".into()),
        generation: 0,
        byte_offset: 0,
        plain_bytes: plain.len() as u64,
        plain_sha256: sha256_hex(plain),
        ciphertext_bytes: plain.len() as u64,
        ciphertext_sha256: sha256_hex(plain),
        recipient_key_id: public_key.key_id(),
        captured_at_ms: now_ms(),
    };
    assert_eq!(post_segment(addr, &node, 2, &bad_meta, plain).0, 400);

    // 3. Valid SRW1 upload -> 200 OK, stored immutably, indexed in PG, zero plaintext on disk.
    let sealed = seal(&public_key, plain).unwrap();
    let good_meta = RawSessionSegmentMeta {
        ciphertext_bytes: sealed.len() as u64,
        ciphertext_sha256: sha256_hex(&sealed),
        ..bad_meta
    };
    let (st, ok_body) = post_segment(addr, &node, 3, &good_meta, &sealed);
    assert_eq!(
        st,
        200,
        "sealed upload: {:?}",
        String::from_utf8_lossy(&ok_body)
    );
    let ans: RawSessionSegmentAnswer = serde_json::from_slice(&ok_body).unwrap();
    assert!(!ans.deduplicated);
    assert_eq!(ans.storage_backend, "local");

    // 4. Retry identical segment -> idempotent deduplicated=true, same segment_id.
    let (st_dup, dup_body) = post_segment(addr, &node, 4, &good_meta, &sealed);
    assert_eq!(st_dup, 200);
    let dup_ans: RawSessionSegmentAnswer = serde_json::from_slice(&dup_body).unwrap();
    assert!(dup_ans.deduplicated);
    assert_eq!(dup_ans.segment_id, ans.segment_id);

    assert_dedup_and_gzip_upload(
        addr,
        &node,
        &secret_key,
        &raw_dir,
        (plain, &good_meta, &ans),
    );

    // 5. Verify Owner query + stored ciphertext contains zero plaintext + decrypts byte-for-byte.
    let rows = owner
        .list_raw_session_segments(&RawSessionFilter {
            node_name: Some("n252-test"),
            job_id: Some("agent-1"),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows.len(), 2);
    let orig_row = rows.iter().find(|r| r.id == ans.segment_id).unwrap();
    let stored_bytes = std::fs::read(raw_dir.join(&orig_row.storage_key)).unwrap();
    assert!(!stored_bytes.windows(6).any(|w| w == b"sk-ant"));
    assert_eq!(open(&secret_key, &stored_bytes).unwrap().as_slice(), plain);

    // 6. Wrong recipient key_id -> fail-closed 400.
    let foreign_key = ArchiveSecretKey::generate().unwrap().public_key();
    let foreign_ct = seal(&foreign_key, plain).unwrap();
    let foreign_meta = RawSessionSegmentMeta {
        ciphertext_bytes: foreign_ct.len() as u64,
        ciphertext_sha256: sha256_hex(&foreign_ct),
        recipient_key_id: foreign_key.key_id(),
        ..good_meta
    };
    assert_eq!(
        post_segment(addr, &node, 7, &foreign_meta, &foreign_ct).0,
        400
    );

    drop(server);
    let _ = std::fs::remove_dir_all(raw_dir.parent().unwrap());
}

fn start_no_db_gateway(
    public_key: Option<&ArchivePublicKey>,
    raw_dir: Option<&std::path::Path>,
) -> (Server, Arc<Gateway>, PathBuf) {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("spawn-raww-gw-{}-{seq}", std::process::id()));
    let (artifacts, results) = (root.join("artifacts"), root.join("results"));
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::create_dir_all(&results).unwrap();
    let connector: Connector = Arc::new(|| Err("no database in this test".into()));
    let gw = Arc::new(
        Gateway::new(Settings {
            primary: primary_key(),
            cells: vec!["c0".to_string()],
            public_prefix: String::new(),
            artifacts,
            results,
            cas_dir: None,
            staging_limits: StagingLimits::default(),
            s3_offload: None,
            raw_archive_pubkey: public_key.map(ArchivePublicKey::encode),
            raw_sessions_dir: raw_dir.map(PathBuf::from),
            clock: Arc::new(now_ms),
            connector,
            db_pool: spawn_node_gateway::DEFAULT_DB_POOL,
            db_acquire_ms: spawn_node_gateway::dbpool::DEFAULT_DB_ACQUIRE_MS,
        })
        .unwrap(),
    );
    let node = node_signer();
    gw.keys()
        .insert(&node.node_id, node.key.public_key(), &node.boot_id);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = spawn_with(listener, &gw, 2, Timeouts::default()).unwrap();
    (server, gw, root)
}

fn count_files(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() { count_files(&path) } else { 1 }
        })
        .sum()
}

#[test]
fn raw_session_refused_without_recipient_key_or_backend_retains_blob_on_transient_ledger_error() {
    let plain = b"{\"role\":\"user\",\"content\":\"hello\"}\n";
    let secret_key = ArchiveSecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    let sealed = seal(&public_key, plain).unwrap();
    let meta = RawSessionSegmentMeta {
        v: VERSION,
        cell_id: "c0".into(),
        source_kind: RawSourceKind::SpawnRemoteJob,
        engine: "claude".into(),
        artifact_kind: RawArtifactKind::NativeTranscript,
        session_key: "job:agent-1:native".into(),
        logical_path: "jobs/agent-1/1/native.jsonl".into(),
        job_id: Some("agent-1".into()),
        lease_epoch: Some(1),
        spawn_session_id: Some("sess-1".into()),
        native_session_id: Some("native-1".into()),
        generation: 0,
        byte_offset: 0,
        plain_bytes: plain.len() as u64,
        plain_sha256: sha256_hex(plain),
        ciphertext_bytes: sealed.len() as u64,
        ciphertext_sha256: sha256_hex(&sealed),
        recipient_key_id: public_key.key_id(),
        captured_at_ms: now_ms(),
    };
    let node = node_signer();

    let no_key_dir = std::env::temp_dir().join(format!(
        "spawn-raw-nokey-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let (server, _gw, root) = start_no_db_gateway(None, Some(&no_key_dir));
    assert_eq!(post_segment(server.addr(), &node, 1, &meta, &sealed).0, 400);
    assert_eq!(count_files(&no_key_dir), 0);
    drop(server);
    let _ = std::fs::remove_dir_all(root);

    let (server, _gw, root) = start_no_db_gateway(Some(&public_key), None);
    assert_eq!(post_segment(server.addr(), &node, 1, &meta, &sealed).0, 400);
    drop(server);
    let _ = std::fs::remove_dir_all(root);

    let raw_dir = std::env::temp_dir().join(format!(
        "spawn-raw-cleanup-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let (server, _gw, root) = start_no_db_gateway(Some(&public_key), Some(&raw_dir));
    let (status, body) = post_segment(server.addr(), &node, 1, &meta, &sealed);
    assert_eq!(status, 503, "body: {}", String::from_utf8_lossy(&body));
    assert_eq!(
        count_files(&raw_dir),
        1,
        "a transient ledger error must not orphan-out the immutable segment blob"
    );
    drop(server);
    let _ = std::fs::remove_dir_all(raw_dir);
    let _ = std::fs::remove_dir_all(root);
}
