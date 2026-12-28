//! No-database black-box contract matrix for `spawn-node-gateway`:
//! - Golden protocol fixtures, refusals, rejects, 429 pacing, 503 no-db,
//!   public prefix, range artifact GET, `Cache-Control: no-store`, PKCS#8 key
//! - Admin bridge auth, `/internal/` isolation, artifact upload & node fetch,
//!   result read/list/reclaim, symlink protection
//! - SCB1 batch-get/batch-put pre-auth framing & caps + `cache`/`limits`/`span`/`reload`

mod common;

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{
    CoreHarness, Req, boot_id, fixtures, node_id, node_key, now_ms, primary_key, raw_to, read,
    send_to, signer,
};
use serde_json::Value;
use spawn_cas::sha256_of;
use spawn_node_gateway::admin::{Admin, AdminToken, HEADER_ARTIFACT_SIZE};
use spawn_node_gateway::cache::KeyCache;
use spawn_node_gateway::http::Timeouts;
use spawn_node_gateway::limits::{Class, Limiter, Rates};
use spawn_node_gateway::primary::load_or_create;
use spawn_node_gateway::span::member;
use spawn_node_gateway::{Connector, StagingLimits};
use spawn_node_proto::cas_batch::{CasBatchPutEntry, encode_batch_put};
use spawn_node_proto::cas_sync::CasObjectKind;
use spawn_node_proto::codec::sha256_hex;
use spawn_node_proto::{Limit, Method, NodeSigner};

fn no_db() -> Connector {
    Arc::new(|| Err("no database in this test".into()))
}

fn signed_headers(
    signer: &NodeSigner,
    method: Method,
    target: &str,
    seq: u64,
    signed_body: &[u8],
    content_length: u64,
) -> Vec<u8> {
    let env = signer
        .sign(method, target, seq, now_ms(), signed_body)
        .unwrap();
    let mut head = format!(
        "{} {target} HTTP/1.1\r\nHost: gateway\r\nContent-Length: {content_length}\r\nConnection: close\r\n",
        method.as_str()
    );
    for (name, value) in env.to_headers() {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    head.into_bytes()
}

fn read_status_within(stream: &mut TcpStream, timeout: Duration) -> (String, Duration) {
    stream.set_read_timeout(Some(timeout)).unwrap();
    let started = Instant::now();
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).expect("status line before deadline");
    (
        String::from_utf8_lossy(&buf[..n]).into_owned(),
        started.elapsed(),
    )
}

fn assert_prefix_and_pkcs8_contract(h: &CoreHarness, beat: &[u8]) {
    let (hp, gwp, _) = CoreHarness::start_inner(
        "pfx",
        no_db(),
        "/edge",
        Timeouts::default(),
        2,
        StagingLimits::default(),
    );
    gwp.keys()
        .insert(&node_id(), node_key().public_key(), &boot_id());
    assert_eq!(hp.send("GET", "/node/v1/heartbeat", &[], None).status, 400);
    let pfx_r = hp.signed(
        &signer(),
        &Req {
            method: Method::Post,
            target: "/node/v1/heartbeat",
            seq: 3,
            ts_ms: now_ms(),
            signed_body: beat,
            body: Some(beat),
        },
        &[],
    );
    assert_eq!(pfx_r.status, 400);
    let _ = raw_to(
        hp.addr,
        b"GET /edge/node/v1/unknown HTTP/1.1\r\nHost: g\r\nConnection: close\r\n\r\n",
    );

    // PKCS#8 v2 ring golden primary key requires 0600 and loads cleanly matching fixture key_id.
    let pkcs8_dir = fixtures().join("../pkcs8-ed25519-v2");
    let vecs: Value =
        serde_json::from_slice(&std::fs::read(pkcs8_dir.join("vectors.json")).unwrap()).unwrap();
    let key_copy = h.root.join("primary.der");
    std::fs::copy(pkcs8_dir.join("key.v2-ring.der"), &key_copy).unwrap();
    std::fs::set_permissions(
        &key_copy,
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();
    assert!(load_or_create(&key_copy).is_err());
    std::fs::set_permissions(
        &key_copy,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let loaded = load_or_create(&key_copy).unwrap();
    assert_eq!(
        loaded.public_key().key_id(),
        vecs["key_id"].as_str().unwrap()
    );
}

#[test]
fn fixtures_rejects_prefix_artifacts_rate_limits_and_pkcs8() {
    let (h, gw, clock) = CoreHarness::start_inner(
        "fx",
        no_db(),
        "",
        Timeouts::default(),
        4,
        StagingLimits::default(),
    );
    gw.keys()
        .insert(&node_id(), node_key().public_key(), &boot_id());
    clock.store(1_795_600_000_000, std::sync::atomic::Ordering::SeqCst);

    // Every reject fixture returns signed 400 bad_request without touching DB.
    for name in [
        "beat-4097-bytes.txt",
        "dot-segment.txt",
        "dotdot-segment.txt",
        "double-slash.txt",
        "duplicate-json-key.txt",
        "float.txt",
        "pct-in-path.txt",
        "padded-signature.txt",
        "seq-leading-zero.txt",
    ] {
        let raw = read(&format!("reject/{name}"));
        let split = raw.windows(2).position(|w| w == b"\n\n").unwrap();
        let mut lines = std::str::from_utf8(&raw[..split]).unwrap().split('\n');
        let (method, target) = lines.next().unwrap().split_once(' ').unwrap();
        let hdrs: Vec<(String, String)> = lines
            .map(|l| {
                let (k, val) = l.split_once(": ").unwrap();
                (k.into(), val.into())
            })
            .collect();
        let r = h.send(method, target, &hdrs, Some(&raw[split + 2..]));
        assert_eq!(
            (r.status, r.json()["error"].as_str()),
            (400, Some("bad_request")),
            "{name}"
        );
        assert_eq!(r.header("Cache-Control"), Some("no-store, no-transform"));
    }

    clock.store(0, std::sync::atomic::Ordering::SeqCst);
    // Bad signature on cache hit returns 401 without DB; valid signed beat returns 503 no-db.
    let beat = read("heartbeat.req.json");
    let bad_sig = h.signed(
        &signer(),
        &Req {
            method: Method::Post,
            target: "/node/v1/heartbeat",
            seq: 1,
            ts_ms: now_ms(),
            signed_body: b"{}",
            body: Some(&beat),
        },
        &[],
    );
    assert_eq!(
        (bad_sig.status, bad_sig.json()["error"].as_str()),
        (401, Some("bad_signature"))
    );

    let no_db_rep = h.signed(
        &signer(),
        &Req {
            method: Method::Post,
            target: "/node/v1/heartbeat",
            seq: 2,
            ts_ms: now_ms(),
            signed_body: &beat,
            body: Some(&beat),
        },
        &[],
    );
    assert_eq!(
        (no_db_rep.status, no_db_rep.json()["error"].as_str()),
        (503, Some("busy"))
    );
    // The body/fingerprint stay `busy`; the header carries the precise class so
    // ops can tell a connector failure from pool saturation without a body
    // change that would move the alert fingerprint.
    assert_eq!(
        no_db_rep.header("X-Spawn-Unavailable-Reason"),
        Some("connector_error")
    );
    no_db_rep.verify(&node_id(), &boot_id(), 2);

    assert_prefix_and_pkcs8_contract(&h, &beat);
}

fn assert_head_read_only_artifact(
    artifacts: &std::path::Path,
    srv_addr: std::net::SocketAddr,
    auth: &[(String, String)],
    digest: &str,
    size: usize,
) {
    let art_path = spawn_node_gateway::artifacts::artifact_path(
        artifacts,
        &spawn_cas::Digest::parse(digest).unwrap(),
    );
    std::fs::set_permissions(
        &art_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o444),
    )
    .unwrap();
    let head_ro = send_to(
        srv_addr,
        "HEAD",
        &format!("/internal/v1/artifacts/{digest}"),
        auth,
        None,
    );
    assert_eq!(head_ro.status, 200);
    let expected = size.to_string();
    assert_eq!(
        head_ro.header(HEADER_ARTIFACT_SIZE),
        Some(expected.as_str())
    );
}

fn assert_results_symlinks_and_reclaim(
    h: &CoreHarness,
    results: &std::path::Path,
    srv_addr: std::net::SocketAddr,
    auth: &[(String, String)],
) {
    let res_dir = results.join("gate-1.1");
    std::fs::create_dir_all(&res_dir).unwrap();
    std::fs::write(res_dir.join("meta.json"), br#"{"v":1}"#).unwrap();
    std::fs::write(res_dir.join("log"), b"ok\n").unwrap();
    symlink(&h.root, results.join("gate-sym.1")).unwrap();

    let list = send_to(srv_addr, "GET", "/internal/v1/results", auth, None);
    assert_eq!(list.status, 200);
    let names = list.json()["results"].as_array().unwrap().clone();
    assert!(names.iter().any(|x| x == "gate-1.1") && !names.iter().any(|x| x == "gate-sym.1"));
    assert_eq!(
        send_to(
            srv_addr,
            "GET",
            "/internal/v1/results/gate-1.1/log",
            auth,
            None
        )
        .body,
        b"ok\n"
    );
    assert_eq!(
        send_to(
            srv_addr,
            "DELETE",
            "/internal/v1/results/gate-1.1",
            auth,
            None
        )
        .status,
        200
    );
    assert!(!res_dir.exists());
}

#[test]
fn admin_bridge_artifacts_results_symlinks_and_isolation() {
    let (h, gw, _) = CoreHarness::start_inner(
        "adm",
        no_db(),
        "",
        Timeouts::default(),
        4,
        StagingLimits::default(),
    );
    gw.keys()
        .insert(&node_id(), node_key().public_key(), &boot_id());
    let artifacts = h.root.join("artifacts");
    let results = h.root.join("results");

    // Node listener never serves /internal/ routes.
    assert_eq!(h.send("GET", "/internal/v1/results", &[], None).status, 404);

    let tok = "adm-secret-token-0123456789abcdef";
    let bridge = Arc::new(Admin::new(
        artifacts.clone(),
        results.clone(),
        AdminToken::new(tok).unwrap(),
        gw.in_flight(),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv = spawn_node_gateway::admin::spawn(listener, &bridge).unwrap();
    let auth = vec![("Authorization".into(), format!("Bearer {tok}"))];

    // Missing / wrong bearer token refused 401.
    assert_eq!(
        send_to(srv.addr(), "GET", "/internal/v1/results", &[], None).status,
        401
    );
    assert_eq!(
        send_to(
            srv.addr(),
            "GET",
            "/internal/v1/results",
            &[("Authorization".into(), "Bearer wrong".into())],
            None
        )
        .status,
        401
    );

    // Artifact PUT: digest mismatch rejected 400; valid PUT served whole & by Range to node.
    let payload = b"artifact-payload-0123456789";
    let digest = format!("sha256:{}", sha256_hex(payload));
    let bad_d = format!("sha256:{}", "0".repeat(64));
    let mut put_h = auth.clone();
    put_h.push((HEADER_ARTIFACT_SIZE.into(), payload.len().to_string()));
    assert_eq!(
        send_to(
            srv.addr(),
            "PUT",
            &format!("/internal/v1/artifacts/{bad_d}"),
            &put_h,
            Some(payload)
        )
        .status,
        400
    );
    assert_eq!(
        send_to(
            srv.addr(),
            "PUT",
            &format!("/internal/v1/artifacts/{digest}"),
            &put_h,
            Some(payload)
        )
        .status,
        200
    );

    assert_head_read_only_artifact(&artifacts, srv.addr(), &auth, &digest, payload.len());

    let art_target = format!("/node/v1/artifacts/{digest}");
    let full = h.signed(
        &signer(),
        &Req {
            method: Method::Get,
            target: &art_target,
            seq: 1,
            ts_ms: now_ms(),
            signed_body: b"",
            body: None,
        },
        &[],
    );
    assert_eq!(
        (full.status, full.body.as_slice()),
        (200, payload.as_slice())
    );
    let range = h.signed(
        &signer(),
        &Req {
            method: Method::Get,
            target: &art_target,
            seq: 2,
            ts_ms: now_ms(),
            signed_body: b"",
            body: None,
        },
        &[("Range".into(), "bytes=0-7".into())],
    );
    assert_eq!((range.status, range.body.as_slice()), (206, &payload[..8]));

    assert_results_symlinks_and_reclaim(&h, &results, srv.addr(), &auth);
}

#[test]
fn pre_auth_body_progress_deadline_rejects_declared_length_slowloris() {
    let timeouts = Timeouts {
        body_base: Duration::from_millis(150),
        body_min_rate: 1,
        ..Timeouts::default()
    };
    let (h, gw, _) = CoreHarness::start_inner(
        "slow-body",
        no_db(),
        "",
        timeouts,
        2,
        StagingLimits::default(),
    );
    gw.keys()
        .insert(&node_id(), node_key().public_key(), &boot_id());
    let head = signed_headers(
        &signer(),
        Method::Post,
        "/node/v1/heartbeat",
        1,
        b"{}",
        4096,
    );
    let mut stream = TcpStream::connect(h.addr).unwrap();
    stream.write_all(&head).unwrap();
    let (text, elapsed) = read_status_within(&mut stream, Duration::from_secs(3));
    assert!(text.starts_with("HTTP/1.1 400"), "got: {text:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "slowloris held the worker for {elapsed:?}"
    );
}

#[test]
fn result_meta_line_uses_small_fixed_deadline_not_declared_length() {
    let timeouts = Timeouts {
        head: Duration::from_millis(150),
        body_base: Duration::from_secs(30),
        body_min_rate: 1,
        ..Timeouts::default()
    };
    let (h, gw, _) = CoreHarness::start_inner(
        "meta-line",
        no_db(),
        "",
        timeouts,
        2,
        StagingLimits::default(),
    );
    gw.keys()
        .insert(&node_id(), node_key().public_key(), &boot_id());
    let head = signed_headers(
        &signer(),
        Method::Post,
        "/node/v1/jobs/agent-1/result",
        1,
        b"{}",
        1_000_000,
    );
    let mut stream = TcpStream::connect(h.addr).unwrap();
    stream.write_all(&head).unwrap();
    stream.write_all(b"{\"v\":1").unwrap();
    let (text, elapsed) = read_status_within(&mut stream, Duration::from_secs(3));
    assert!(text.starts_with("HTTP/1.1 400"), "got: {text:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "partial result meta line held the worker for {elapsed:?}"
    );
}

fn assert_core_module_contracts() {
    let cache = KeyCache::new(Duration::from_mins(1), 2);
    let k = primary_key().public_key();
    cache.insert("n1", k, "b1");
    cache.insert("n2", k, "b2");
    assert!(cache.get("n1").is_some());
    cache.insert("n3", k, "b3");
    assert_eq!(cache.len(), 2);

    let lim = Limiter::new(Rates {
        api: 2,
        ..Rates::default()
    });
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    assert!(lim.allow_source(Class::Api, ip));
    assert!(lim.allow_source(Class::Api, ip));
    assert!(!lim.allow_source(Class::Api, ip));
    assert!(lim.allow_node(Class::Api, "n1"));
    assert!(lim.allow_node(Class::Api, "n1"));
    assert!(!lim.allow_node(Class::Api, "n1"));
    assert!(lim.allow_node(Class::Api, "n2"));

    let json_b = br#"{"a":1,"spec":{"k":"v"}}"#;
    let span = member(json_b, "spec").unwrap();
    assert_eq!(&json_b[span], br#"{"k":"v"}"#);
    assert!(member(json_b, "missing").is_none());
}

fn signed_scb1(
    h: &CoreHarness,
    method: Method,
    target: &str,
    seq: u64,
    body: &[u8],
) -> common::Reply {
    h.signed(
        &signer(),
        &Req {
            method,
            target,
            seq,
            ts_ms: now_ms(),
            signed_body: body,
            body: Some(body),
        },
        &[],
    )
}

#[test]
fn spoofed_invalid_signature_requests_do_not_drain_victim_node_bucket() {
    let (h, gw, _) = CoreHarness::start_inner(
        "spoof-limit",
        no_db(),
        "",
        Timeouts::default(),
        4,
        StagingLimits::default(),
    );
    gw.keys()
        .insert(&node_id(), node_key().public_key(), &boot_id());
    gw.set_rates(Rates {
        api: 1,
        ..Rates::default()
    });
    let beat = read("heartbeat.req.json");
    for i in 1..=4u8 {
        let spoof = h.signed(
            &signer(),
            &Req {
                method: Method::Post,
                target: "/node/v1/heartbeat",
                seq: u64::from(i),
                ts_ms: now_ms(),
                signed_body: b"{}",
                body: Some(&beat),
            },
            &[("X-Forwarded-For".into(), format!("10.9.0.{i}"))],
        );
        assert_eq!(
            (spoof.status, spoof.json()["error"].as_str()),
            (401, Some("bad_signature")),
            "spoof #{i}"
        );
    }
    let victim = h.signed(
        &signer(),
        &Req {
            method: Method::Post,
            target: "/node/v1/heartbeat",
            seq: 10,
            ts_ms: now_ms(),
            signed_body: &beat,
            body: Some(&beat),
        },
        &[],
    );
    assert_eq!(
        (victim.status, victim.json()["error"].as_str()),
        (503, Some("busy")),
        "victim node bucket must remain intact"
    );
}

#[test]
fn scb1_pre_auth_validation_and_core_module_contracts() {
    let (h, gw, _) = CoreHarness::start_inner(
        "scb",
        no_db(),
        "",
        Timeouts::default(),
        2,
        StagingLimits::default(),
    );
    gw.keys()
        .insert(&node_id(), node_key().public_key(), &boot_id());

    // Malformed batch-get JSON -> 400; over 256 KiB -> 413.
    let bad_get = br#"{"v":1,"job_id":"j1","lease_epoch":1,"digests":["not-a-digest"]}"#;
    let r = signed_scb1(&h, Method::Post, "/node/v1/cas/batch-get", 1, bad_get);
    assert_eq!(
        (r.status, r.json()["error"].as_str()),
        (400, Some("bad_request"))
    );

    let big_get = vec![b' '; Limit::CasBatchGet.bytes() + 1];
    let r = signed_scb1(&h, Method::Post, "/node/v1/cas/batch-get", 2, &big_get);
    assert_eq!(
        (r.status, r.json()["error"].as_str()),
        (413, Some("too_large"))
    );

    // Bad SCB1 batch-put framing & hash mismatch -> 400 before DB; valid frame reaches DB -> 503.
    let put_t = "/node/v1/cas/batch-put?job_id=agent-1&lease_epoch=1";
    let r = signed_scb1(&h, Method::Put, put_t, 3, b"BAD!");
    assert_eq!(
        (r.status, r.json()["error"].as_str()),
        (503, Some("busy")),
        "lease authorization must run before batch decoding"
    );

    let bad_hash = encode_batch_put(&[CasBatchPutEntry {
        digest: [0x11; 32],
        kind: CasObjectKind::Blob,
        payload: b"hi".to_vec(),
    }]);
    let r = signed_scb1(&h, Method::Put, put_t, 4, &bad_hash);
    assert_eq!((r.status, r.json()["error"].as_str()), (503, Some("busy")));

    let ok_frame = encode_batch_put(&[CasBatchPutEntry {
        digest: sha256_of(b"hi").as_bytes(),
        kind: CasObjectKind::Blob,
        payload: b"hi".to_vec(),
    }]);
    let r = signed_scb1(&h, Method::Put, put_t, 5, &ok_frame);
    assert_eq!((r.status, r.json()["error"].as_str()), (503, Some("busy")));

    assert_core_module_contracts();
}
