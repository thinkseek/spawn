//! Black-box wire contract matrix for `spawn-node-proto`:
//! - `testdata/node-protocol-v1/` golden vectors, refusals, rejects, tree hash, MANIFEST
//! - 32 KiB `Limit::Grant` & `SignedGrant` verification contract
//! - Envelope routing, caps, SCB1 batch routes, base64url & enroll token contracts
//! - Go `#34` CAS wire parity (`cas_sync`)
//! - `terminal_bridge` JSON/binary frames & HTTP 101 upgrade signatures
//! - `testdata/spawn-e2e-v2/` and `testdata/pkcs8-ed25519-v2/` cross-language fixtures

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use ring::signature::{ED25519, Ed25519KeyPair, UnparsedPublicKey};
use serde_json::Value;
use spawn_cas::{Digest, scenarios_sha256, tree_sha256_v1};
use spawn_core::agent_events::{
    DiscoveryConfidence, SessionAttachment, SessionDiscoveryMethod, SessionDiscoveryStatus,
    SessionFileFormat, TerminalTelemetrySummary,
};
use spawn_core::port::AgentStatus;
use spawn_core::tui::{TerminalLiveState, TerminalOrigin};
use spawn_node_proto::cas_sync::{
    CAS_HAVE_MAX_DIGESTS, CAS_HAVE_PATH, CAS_MAX_OBJECT_BYTES, CasHaveRequest, CasObjectKind,
    CasObjectPutResponse, CasObjectQuery, CheckpointRequest, CheckpointResponse, cas_object_path,
    check_sha256_digest, checkpoint_path,
};
use spawn_node_proto::codec::{EMPTY_SHA256, b64u, hex, sha256_hex, unb64u, unhex};
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::envelope::{NodeSigner, is_clock_skewed, request_signing_input};
use spawn_node_proto::grant::{
    AgentInputs, AgentWorkspace, ArtifactRole, ArtifactUrl, GateInputs, Grant, GrantInputs,
    JobKind, NODE_OWNED_ENV, SignedGrant, grant_signing_input,
};
use spawn_node_proto::heartbeat::{
    Ack, Beat, FEATURE_USAGE_REPORT, GuardianBeat, GuardianFallbackReason, MAX_BATTERY_PCT,
    MAX_CPU_PCT_TENTHS, MAX_RELEASE_ASSETS, MAX_REMAINING_MINS, NEXT_BEAT_IDLE_MS, PowerTelemetry,
    Release, Upgrade, UpgradeState,
};
use spawn_node_proto::json::OrderedMap;
use spawn_node_proto::response::{RefusalBody, RequestId, sign_response, verify_response};
use spawn_node_proto::result::{ResultMeta, build_body};
use spawn_node_proto::spec::{Holds, NodeSpec, spec_sha256};
use spawn_node_proto::terminal_bridge::{
    ATTACH_MODE_INTERACTIVE, BridgeAttachMode, BridgeAttachOpen, BridgeFrame, BridgeRpcCommand,
    BridgeRpcRequest, BridgeRpcResponse, BridgeRpcResult, BridgeScope, GUARDIAN_RPC_LOCAL,
    NodeTerminalSummary, TerminalInventoryPush, WIRE_DATA, WIRE_RESIZE, decode_binary_frame,
    encode_binary_frame, encode_bridge_frame, is_safe_local_terminal, parse_bridge_frame,
    verify_upgrade_response,
};
use spawn_node_proto::{
    Error, Limit, Method, Reaction, Refusal, SigningKey, VERSION, Verb, artifact_path,
    check_request, check_target, strip_public_prefix,
};

fn testdata(sub: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(sub)
}
fn read_td(sub: &str, name: &str) -> Vec<u8> {
    std::fs::read(testdata(sub).join(name)).unwrap_or_else(|e| panic!("{sub}/{name}: {e}"))
}
fn json_td(sub: &str, name: &str) -> Value {
    serde_json::from_slice(&read_td(sub, name)).unwrap()
}
fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("{key} not str"))
}
fn seed32(v: &Value, key: &str) -> [u8; 32] {
    unhex(s(v, key), 64).unwrap().try_into().unwrap()
}
fn sha_dig(ch: &str) -> String {
    format!("sha256:{}", ch.repeat(64))
}
fn find_hdr<'a, K: AsRef<str>>(hdrs: &'a [(K, String)], name: &str) -> Option<&'a str> {
    hdrs.iter()
        .find(|(k, _)| k.as_ref().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn check_manifest(sub: &str) {
    fn walk(root: &Path, prefix: &str, out: &mut Vec<String>) {
        for e in std::fs::read_dir(root.join(prefix)).unwrap() {
            let e = e.unwrap();
            let name = format!("{prefix}{}", e.file_name().into_string().unwrap());
            if e.file_type().unwrap().is_dir() {
                walk(root, &format!("{name}/"), out);
            } else if name != "MANIFEST.sha256" {
                out.push(name);
            }
        }
    }
    let root = testdata(sub);
    let manifest = std::fs::read_to_string(root.join("MANIFEST.sha256")).unwrap();
    let mut files = Vec::new();
    walk(&root, "", &mut files);
    files.sort();
    let mut expected = String::new();
    for f in &files {
        writeln!(expected, "{}  {f}", sha256_hex(&read_td(sub, f))).unwrap();
    }
    assert_eq!(manifest, expected, "{sub} MANIFEST mismatch");
}

fn parse_raw_req(bytes: &[u8]) -> (String, String, Vec<(String, String)>, Vec<u8>) {
    let split = bytes.windows(2).position(|w| w == b"\n\n").unwrap();
    let mut lines = std::str::from_utf8(&bytes[..split]).unwrap().split('\n');
    let (method, target) = lines.next().unwrap().split_once(' ').unwrap();
    let headers = lines
        .map(|l| {
            let (k, v) = l.split_once(": ").unwrap();
            (k.to_string(), v.to_string())
        })
        .collect();
    (
        method.into(),
        target.into(),
        headers,
        bytes[split + 2..].to_vec(),
    )
}

struct KLen(usize);
impl KeyType for KLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn verify_p6_artifact_grant_result_tree(
    v: &Value,
    node: &SigningKey,
    primary: &SigningKey,
    signer: &NodeSigner,
) {
    let (m, t, hdrs, body) = parse_raw_req(&read_td("node-protocol-v1", "artifact.get.txt"));
    assert_eq!(
        (m.as_str(), t.as_str(), EMPTY_SHA256),
        ("GET", s(v, "artifact_path"), s(v, "empty_sha256"))
    );
    assert_eq!(
        artifact_path(&Digest::parse(t.rsplit('/').next().unwrap()).unwrap()),
        t
    );
    check_request(&m, &t, |k| find_hdr(&hdrs, k), &body)
        .unwrap()
        .verify(&node.public_key())
        .unwrap();

    let grant_b = read_td("node-protocol-v1", "grant.json");
    let sg = SignedGrant::sign(primary, &grant_b);
    assert_eq!(sg.sig, s(v, "grant_sig"));
    assert_eq!(
        grant_signing_input(&grant_b),
        format!("spawn-node-grant-v1\n{}\n", s(v, "grant_sha256")).into_bytes()
    );
    assert_eq!(
        sg.open(&primary.public_key(), s(v, "node_id"), 1_795_600_000_120)
            .unwrap()
            .1
            .to_bytes(),
        grant_b
    );

    let (meta_b, log_b) = (
        read_td("node-protocol-v1", "result.meta.json"),
        read_td("node-protocol-v1", "result.log"),
    );
    ResultMeta::parse(&meta_b)
        .unwrap()
        .check_log(&log_b)
        .unwrap();
    let rbody = build_body(&meta_b, &log_b);
    let rpath = "/node/v1/jobs/gate-0123456789ab-k3x9q2ma/result";
    let rh = signer
        .sign(Method::Post, rpath, 4, 1_795_600_300_000, &meta_b)
        .unwrap()
        .to_headers();
    assert_eq!(rh[4].1, s(v, "result_sig"));
    let rchk = check_request("POST", rpath, |k| find_hdr(&rh, k), &rbody).unwrap();
    assert_eq!((rchk.signed_body, rchk.log), (&meta_b[..], &log_b[..]));

    let tree_dir = testdata("node-protocol-v1").join("tree");
    assert_eq!(
        tree_sha256_v1(&tree_dir, &[]).unwrap(),
        s(v, "tree_sha256_v1")
    );
    assert_eq!(
        scenarios_sha256(&tree_dir).as_deref(),
        Some(s(v, "tree_sha256_v1"))
    );
}

#[test]
fn p6_golden_vectors_spec_beat_ack_grant_result_and_tree() {
    let v = json_td("node-protocol-v1", "vectors.json");
    let node = SigningKey::from_seed(&seed32(&v, "node_seed_hex")).unwrap();
    let primary = SigningKey::from_seed(&seed32(&v, "primary_seed_hex")).unwrap();
    let signer = NodeSigner::new(
        SigningKey::from_seed(&seed32(&v, "node_seed_hex")).unwrap(),
        s(&v, "boot_id"),
    )
    .unwrap();
    assert_eq!(
        (
            node.public_key().to_b64u().as_str(),
            node.public_key().key_id().as_str()
        ),
        (s(&v, "node_pubkey_b64u"), s(&v, "node_id"))
    );
    assert_eq!(
        (
            primary.public_key().to_b64u().as_str(),
            primary.public_key().key_id().as_str()
        ),
        (s(&v, "primary_pubkey_b64u"), s(&v, "primary_key_id"))
    );

    let spec_b = read_td("node-protocol-v1", "spec.json");
    assert_eq!(spec_sha256(&spec_b), s(&v, "spec_sha256"));
    assert_eq!(
        signer
            .sign(Method::Post, "/node/v1/spec", 2, 1_795_600_000_500, &spec_b)
            .unwrap()
            .to_headers()[4]
            .1,
        s(&v, "spec_sig")
    );
    assert_eq!(NodeSpec::parse(&spec_b).unwrap().to_bytes(), spec_b);

    let beat_b = read_td("node-protocol-v1", "heartbeat.req.json");
    let beat_in = request_signing_input(
        Method::Post,
        "/node/v1/heartbeat",
        &signer.node_id,
        &signer.boot_id,
        1,
        1_795_600_000_000,
        &beat_b,
    );
    assert_eq!(
        (
            sha256_hex(&beat_in).as_str(),
            node.sign_b64u(&beat_in).as_str()
        ),
        (s(&v, "beat_signing_input_sha256"), s(&v, "beat_sig"))
    );
    let bh = signer
        .sign(
            Method::Post,
            "/node/v1/heartbeat",
            1,
            1_795_600_000_000,
            &beat_b,
        )
        .unwrap()
        .to_headers();
    let checked =
        check_request("POST", "/node/v1/heartbeat", |k| find_hdr(&bh, k), &beat_b).unwrap();
    checked.verify(&node.public_key()).unwrap();
    assert_eq!(
        checked.verify(&primary.public_key()).unwrap_err().refusal(),
        Refusal::BadSignature
    );

    let ack_b = read_td("node-protocol-v1", "heartbeat.resp.json");
    let req_id = RequestId {
        node_id: s(&v, "node_id"),
        boot_id: s(&v, "boot_id"),
        seq: 1,
    };
    let sig = sign_response(&primary, 200, req_id, 1_795_600_000_120, &ack_b);
    assert_eq!(sig.sig, s(&v, "ack_sig"));
    assert_eq!(
        verify_response(
            &primary.public_key(),
            200,
            req_id,
            &sig.primary_key,
            &sig.sig,
            &ack_b
        ),
        Ok(1_795_600_000_120)
    );
    assert_eq!(
        verify_response(
            &primary.public_key(),
            409,
            req_id,
            &sig.primary_key,
            &sig.sig,
            &ack_b
        ),
        Err(Error::Signature)
    );
    assert_eq!(Ack::parse(&ack_b).unwrap().next_beat_ms, NEXT_BEAT_IDLE_MS);
    verify_p6_artifact_grant_result_tree(&v, &node, &primary, &signer);
}

#[test]
fn p6_manifests_enroll_pin_refusals_and_reject_fixtures() {
    for sub in ["node-protocol-v1", "spawn-e2e-v2", "pkcs8-ed25519-v2"] {
        check_manifest(sub);
    }
    let v = json_td("node-protocol-v1", "vectors.json");
    let primary = SigningKey::from_seed(&seed32(&v, "primary_seed_hex")).unwrap();
    let tok = EnrollToken::parse(s(&v, "enroll_token")).unwrap();
    assert_eq!(tok.sha256(), s(&v, "enroll_token_sha256"));
    assert_eq!(
        tok.accept_primary(s(&v, "primary_pubkey_b64u")).unwrap(),
        primary.public_key()
    );
    assert_eq!(
        tok.accept_primary(s(&v, "node_pubkey_b64u")),
        Err(Error::PinMismatch)
    );
    assert!(!format!("{tok:?}").contains(&b64u(tok.secret())));
    let mut pin = *tok.pin();
    pin[15] ^= 1;
    let mutated = EnrollToken::parse(&format!(
        "{}.{}",
        tok.as_str().rsplit_once('.').unwrap().0,
        b64u(&pin)
    ))
    .unwrap();
    assert_eq!(
        mutated.accept_primary(s(&v, "primary_pubkey_b64u")),
        Err(Error::PinMismatch)
    );

    let rows = json_td("node-protocol-v1", "refusals.json");
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), Refusal::ALL.len());
    let mut seen = BTreeSet::new();
    for row in rows {
        let st = u16::try_from(row["status"].as_u64().unwrap()).unwrap();
        let ref_ = Refusal::from_wire(st, s(row, "error")).unwrap();
        seen.insert(format!("{ref_:?}"));
        let ts = row["server_time_ms"].as_u64().unwrap();
        let b = RefusalBody::new(ref_, ts).to_bytes();
        assert_eq!(b, s(row, "body").as_bytes());
        let rq = RequestId {
            node_id: s(row, "node_id"),
            boot_id: s(row, "boot_id"),
            seq: row["seq"].as_u64().unwrap(),
        };
        assert_eq!(
            sign_response(&primary, st, rq, ts, &b).sig,
            s(row, "primary_sig")
        );
        let _: Reaction = ref_.reaction();
    }
    assert_eq!(seen.len(), Refusal::ALL.len());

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
        let (m, t, hdrs, body) =
            parse_raw_req(&read_td("node-protocol-v1", &format!("reject/{name}")));
        let err = check_request(&m, &t, |k| find_hdr(&hdrs, k), &body).expect_err(name);
        assert_eq!(err.refusal(), Refusal::BadRequest, "{name}");
    }
}

fn verify_agent_context_pack(key: &SigningKey, node_id: &str) {
    let pack = sha_dig("c");
    let mk_agent = |named: Option<&str>, carried: &str| Grant {
        v: 1,
        job_id: "agent-0123456789ab-k3x9q2ma".into(),
        lease_epoch: 1,
        node_id: node_id.into(),
        kind: JobKind::Agent,
        expires_ms: 1_000,
        attempt: Some(1),
        cost: None,
        timeout_s: Some(600),
        inputs: Some(GrantInputs::Agent(AgentInputs {
            structured_driver: false,
            driver_kind: None,
            session_id: None,
            engine: "claude".into(),
            terminal: None,
            workspace: Some(AgentWorkspace {
                repo: "spawn".into(),
                base: "a".repeat(40),
            }),
            working_dir: None,
            prompt_mode: None,
            initial_prompt: Some("Do it.".into()),
            resume_native_session_id: None,
            model: None,
            execution_profile: None,
            turn_timeout_s: None,
            herdr_session: None,
            context_digest: named.map(str::to_string),
            native_resume: None,
        })),
        env: None,
        requires: None,
        artifact_urls: Some(vec![ArtifactUrl {
            role: ArtifactRole::ContextPack,
            digest: carried.into(),
            size: 2048,
            url: format!("/node/v1/artifacts/{carried}"),
        }]),
    };
    let good_a = mk_agent(Some(&pack), &pack);
    assert_eq!(
        SignedGrant::sign(key, &good_a.to_bytes())
            .open(&key.public_key(), node_id, 0)
            .unwrap()
            .1,
        good_a
    );
    let wrong_d = sha_dig("d");
    for bad in [mk_agent(Some(&pack), &wrong_d), mk_agent(None, &pack)] {
        assert_eq!(
            SignedGrant::sign(key, &bad.to_bytes())
                .open(&key.public_key(), node_id, 0)
                .unwrap_err(),
            Error::Grant("context_pack")
        );
    }
}

#[test]
fn grant_32kib_limit_env_urls_and_context_pack_contract() {
    const NODE: &str = "56475aa75463474c0285df5dbf2bcab73da651358839e9b77481b2eab107708c";
    let key = SigningKey::from_seed(&[7; 32]).unwrap();
    let other = SigningKey::from_seed(&[8; 32]).unwrap();
    let dig_e = sha_dig("e");
    let mk_grant = || Grant {
        v: 1,
        job_id: "gate-0123456789ab-k3x9q2ma".into(),
        lease_epoch: 1,
        node_id: NODE.into(),
        kind: JobKind::Gate,
        expires_ms: 1_000,
        attempt: Some(1),
        cost: Some([("gate_sandbox", 1)].into_iter().collect()),
        timeout_s: Some(7200),
        inputs: Some(GrantInputs::Gate(GateInputs {
            repo: "spawn".into(),
            base: "a".repeat(40),
            candidate: "b".repeat(40),
            controller: "c".repeat(40),
            scenarios_sha256: "d".repeat(64),
            scenario: None,
        })),
        env: Some([("SPAWN_GATE_JOBS", "8".into())].into_iter().collect()),
        requires: Some(Holds {
            pg: Some("16".into()),
            ..Holds::default()
        }),
        artifact_urls: Some(vec![ArtifactUrl {
            role: ArtifactRole::DeltaBundle,
            digest: dig_e.clone(),
            size: 128,
            url: format!("/node/v1/artifacts/{dig_e}"),
        }]),
    };

    let g = mk_grant();
    let signed = SignedGrant::sign(&key, &g.to_bytes());
    assert_eq!(signed.open(&key.public_key(), NODE, 999).unwrap().1, g);
    assert_eq!(
        signed.open(&key.public_key(), NODE, 1_000).unwrap_err(),
        Error::Grant("expired")
    );
    assert_eq!(
        signed
            .open(&key.public_key(), &"0".repeat(64), 0)
            .unwrap_err(),
        Error::Grant("node_id is not this node's")
    );
    assert_eq!(
        signed.open(&other.public_key(), NODE, 0).unwrap_err(),
        Error::Signature
    );

    assert_eq!(Limit::Grant.bytes(), 32 * 1024);
    let mut big = mk_grant();
    big.env = Some(
        [("SPAWN_GATE_JOBS", "x".repeat(33_000))]
            .into_iter()
            .collect(),
    );
    let big_signed = SignedGrant::sign(&key, &big.to_bytes());
    assert!(matches!(
        big_signed.open(&other.public_key(), NODE, 0),
        Err(Error::TooLarge {
            limit: Limit::Grant,
            ..
        })
    ));
    assert_eq!(
        SignedGrant {
            grant: "A".into(),
            sig: big_signed.sig
        }
        .bytes(),
        Err(Error::Base64)
    );

    assert!(NODE_OWNED_ENV.contains(&"SPAWN_TEST_DATABASE_URL"));
    for name in NODE_OWNED_ENV {
        let mut bad = mk_grant();
        bad.env = Some([(name, "x".into())].into_iter().collect());
        assert_eq!(
            SignedGrant::sign(&key, &bad.to_bytes())
                .open(&key.public_key(), NODE, 0)
                .unwrap_err(),
            Error::ForbiddenEnv(name.into())
        );
    }
    for url in ["http://x/y", "/node/v1/../x", "relative"] {
        let mut bad = mk_grant();
        bad.artifact_urls.as_mut().unwrap()[0].url = url.into();
        assert_eq!(bad.validate(), Err(Error::Grant("artifact url")));
    }
    verify_agent_context_pack(&key, NODE);
}

fn verify_cas_go_parity_and_heartbeat(da: &str) {
    let get = format!("/node/v1/cas/objects/{da}?job_id=job-0001&lease_epoch=12");
    assert_eq!(
        (CAS_HAVE_PATH, checkpoint_path("job-0001").as_str()),
        ("/node/v1/cas/have", "/node/v1/jobs/job-0001/checkpoint")
    );
    assert_eq!(
        cas_object_path(da, "job-0001", 12, CasObjectKind::ChunkIndex),
        format!("{get}&kind=chunk_index")
    );
    assert!(matches!(
        Verb::route(Method::Get, &get),
        Ok(Verb::CasObjectGet { .. })
    ));
    assert!(
        Verb::route(Method::Get, &format!("{get}&kind=chunk_index")).is_err()
            && Verb::route(Method::Put, &get).is_err()
    );
    assert!(CasObjectQuery::parse_get(Some("lease_epoch=12&job_id=job-0001")).is_ok());

    let have_json = format!(r#"{{"job_id":"job-0001","lease_epoch":12,"digests":["{da}"]}}"#);
    assert_eq!(
        serde_json::to_vec(&CasHaveRequest::parse(have_json.as_bytes()).unwrap()).unwrap(),
        have_json.as_bytes()
    );
    let ckpt_json = format!(
        r#"{{"lease_epoch":12,"turn_seq":3,"snapshot":"{da}","source_event_id":"event-3","idempotency_key":"key-3"}}"#
    );
    assert_eq!(
        serde_json::to_vec(
            &CheckpointRequest::parse_for_job(ckpt_json.as_bytes(), "job-0001").unwrap()
        )
        .unwrap(),
        ckpt_json.as_bytes()
    );
    for bad_key in [
        "",
        "event\n1",
        " event-1",
        "event-1\u{3000}",
        "event\u{0080}1",
    ] {
        let j = serde_json::to_vec(&serde_json::json!({"lease_epoch":7,"turn_seq":1,"snapshot":da,"source_event_id":bad_key,"idempotency_key":"k"})).unwrap();
        assert!(
            CheckpointRequest::parse_for_job(&j, "job-0001").is_err(),
            "{bad_key:?}"
        );
    }
    let put_ack = CasObjectPutResponse {
        v: VERSION,
        digest: da.into(),
        stored: true,
        bytes: 123,
        server_time_ms: 9,
    };
    assert_eq!(
        CasObjectPutResponse::parse(&serde_json::to_vec(&put_ack).unwrap()).unwrap(),
        put_ack
    );
    let ckpt_ack = CheckpointResponse {
        v: VERSION,
        job_id: "j".into(),
        lease_epoch: 1,
        turn_seq: 1,
        snapshot: da.into(),
        tree_digest: sha_dig("c"),
        recorded_at_ms: 9,
        dedup: false,
        server_time_ms: 9,
    };
    assert!(check_sha256_digest(&ckpt_ack.tree_digest).is_ok());
    const {
        assert!(CAS_MAX_OBJECT_BYTES == 4 * 1024 * 1024);
        assert!(CAS_HAVE_MAX_DIGESTS >= 1024);
    }
}

#[test]
fn envelope_routes_cas_go_parity_and_heartbeat_extensions() {
    let b64 = b64u(&[0xff; 32]);
    assert_eq!(unb64u(&b64, 32).unwrap(), vec![0xff; 32]);
    assert!(unb64u(&format!("{b64}="), 32).is_err() && unb64u("AB", 1).is_err());
    assert_eq!(
        strip_public_prefix("/x/node/v1/spec", "/x"),
        Some("/node/v1/spec")
    );
    assert_eq!(strip_public_prefix("/xy/node/v1/spec", "/x"), None);
    assert!(!is_clock_skewed(1_000_000, 1_120_000) && is_clock_skewed(1_000_000, 1_120_001));
    for bad in [
        "/node/v1/",
        "/node/v2/heartbeat",
        "/node/v1/a/../spec",
        "/node/v1/a?b/c",
        "/node/v1/a#b",
    ] {
        assert_eq!(check_target(bad), Err(Error::Target), "{bad}");
    }
    assert_eq!(
        Verb::route(Method::Post, "/node/v1/agent-events").unwrap(),
        Verb::AgentEvents
    );
    assert_eq!(
        Verb::route(Method::Post, "/node/v1/cas/batch-get").unwrap(),
        Verb::CasBatchGet
    );
    assert!(
        Verb::route(
            Method::Put,
            "/node/v1/cas/batch-put?lease_epoch=2&job_id=agent-1"
        )
        .is_ok()
    );
    assert!(
        Verb::route(
            Method::Put,
            "/node/v1/cas/batch-put?job_id=agent-1&lease_epoch=2&kind=blob"
        )
        .is_err()
    );

    let da = sha_dig("a");
    verify_cas_go_parity_and_heartbeat(&da);

    let mut beat = Beat::parse(&read_td("node-protocol-v1", "heartbeat.req.json")).unwrap();
    beat.cpu_pct_tenths = Some(MAX_CPU_PCT_TENTHS);
    beat.power = Some(PowerTelemetry {
        on_ac: false,
        battery_pct: Some(MAX_BATTERY_PCT),
        charging: false,
        remaining_mins: Some(MAX_REMAINING_MINS),
    });
    beat.upgrade = Some(Upgrade {
        seq: 1,
        state: UpgradeState::Upgrading,
        build_sha: "0123456789abcdef".into(),
        reason: None,
    });
    assert_eq!(Beat::parse(&beat.to_bytes().unwrap()).unwrap(), beat);
    let mut bad_p = serde_json::from_slice::<Value>(&beat.to_bytes().unwrap()).unwrap();
    bad_p["power"]["battery_pct"] = serde_json::json!(101);
    assert_eq!(
        Beat::parse(bad_p.to_string().as_bytes()).unwrap_err(),
        Error::Body("power.battery_pct")
    );
    let mut bad_cpu = serde_json::from_slice::<Value>(&beat.to_bytes().unwrap()).unwrap();
    bad_cpu["cpu_pct_tenths"] = serde_json::json!(1001);
    assert_eq!(
        Beat::parse(bad_cpu.to_string().as_bytes()).unwrap_err(),
        Error::Body("cpu_pct_tenths")
    );
}

#[test]
fn ack_release_and_raw_archive_field_roundtrip() {
    let da = sha_dig("a");
    let rel = Release {
        seq: 1,
        tag: "v1.0.0".into(),
        build_sha: "0123456789abcdef".into(),
        assets: OrderedMap(vec![("linux/amd64".into(), da.clone())]),
    };
    rel.validate().unwrap();
    let mut too_many = rel.clone();
    too_many.assets = OrderedMap(
        (0..=MAX_RELEASE_ASSETS)
            .map(|i| (format!("linux/a{i}"), da.clone()))
            .collect(),
    );
    assert!(too_many.validate().is_err());
    let ack = Ack {
        v: VERSION,
        server_time_ms: 1,
        next_beat_ms: 1000,
        lease_ttl_s: 90,
        need_spec: false,
        need_sync: Holds::default(),
        renewed: vec![],
        fenced: vec![],
        acked_results: vec![],
        grants: vec![],
        drain: false,
        release: Some(rel),
        features: Some(BTreeMap::from([(FEATURE_USAGE_REPORT.into(), 1)])),
        gate_toolchain: None,
        raw_archive_pubkey: None,
    };
    assert_eq!(Ack::parse(&ack.to_bytes()).unwrap(), ack);
}

fn verify_e2e_v2_and_pkcs8() {
    let ev = json_td("spawn-e2e-v2", "vectors.json");
    let sk = SigningKey::from_seed(&seed32(&ev, "sender_ed25519_seed_hex")).unwrap();
    let (req_e, req_hdr) = (&ev["request_envelope"], s(&ev, "request_signing_input"));
    assert_eq!(sk.sign_b64u(req_hdr.as_bytes()), s(req_e, "sig"));
    let shared = unhex(s(&ev, "shared_secret_hex"), 64).unwrap();
    let salt = unb64u(s(req_e, "salt"), 32).unwrap();
    let nonce: [u8; 12] = unb64u(s(req_e, "req_nonce"), 12)
        .unwrap()
        .try_into()
        .unwrap();
    let mut rk = [0u8; 32];
    Salt::new(HKDF_SHA256, &salt)
        .extract(&shared)
        .expand(
            &[format!("spawn-e2e-v2:request\n{req_hdr}").as_bytes()],
            KLen(32),
        )
        .unwrap()
        .fill(&mut rk)
        .unwrap();
    assert_eq!(hex(&rk), s(&ev, "request_key_hex"));
    let mut ct = s(&ev, "request_plaintext").as_bytes().to_vec();
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &rk).unwrap())
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(req_hdr.as_bytes()),
            &mut ct,
        )
        .unwrap();
    assert_eq!(b64u(&ct), s(req_e, "ct"));

    let pv = json_td("pkcs8-ed25519-v2", "vectors.json");
    let pk = SigningKey::from_seed(&seed32(&pv, "seed_hex")).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(&read_td("pkcs8-ed25519-v2", "key.v2-ring.der")).unwrap();
    let msg = s(&pv, "message").as_bytes();
    assert_eq!(b64u(pair.sign(msg).as_ref()), s(&pv, "signature_b64u"));
    UnparsedPublicKey::new(&ED25519, &pk.public_key().0)
        .verify(msg, pair.sign(msg).as_ref())
        .unwrap();
    for item in json_td("pkcs8-ed25519-v2", "reject.json")
        .as_array()
        .unwrap()
    {
        assert!(
            Ed25519KeyPair::from_pkcs8(&URL_SAFE_NO_PAD.decode(s(item, "der_b64u")).unwrap())
                .is_err()
        );
    }
}

#[test]
fn terminal_bridge_and_e2e_v2_pkcs8_contracts() {
    let inv = BridgeFrame::Inventory(TerminalInventoryPush {
        seq: 1,
        terminals: vec![NodeTerminalSummary {
            structured_driver: false,
            driver_kind: None,
            local: "t1".into(),
            name: Some("t1".into()),
            origin: TerminalOrigin::External {},
            state: TerminalLiveState::Live { pid: Some(42) },
            cwd: "/ws".into(),
            title: "Claude".into(),
            argv: vec!["claude".into()],
            labels: BTreeMap::new(),
            cols: 120,
            rows: 40,
            agent: Some("claude".into()),
            agent_status: AgentStatus::Idle,
            agent_phase: None,
            current_activity: Some("Running cargo check".into()),
            screen_preview: Some(vec![
                "❯ cargo check --workspace".into(),
                "   Compiling spawn-cli v0.1.0".into(),
            ]),
            session: None,
            telemetry: None,
            turn: 1,
            keep: true,
        }],
    });
    assert_eq!(
        parse_bridge_frame(&encode_bridge_frame(&inv).unwrap()).unwrap(),
        inv
    );
    let rpc = BridgeFrame::RpcReq(BridgeRpcRequest {
        id: "r1".into(),
        local: "t1".into(),
        scope: BridgeScope::SpawnManagedOnly,
        command: BridgeRpcCommand::Keys {
            keys: vec!["ctrl+c".into()],
        },
    });
    assert_eq!(
        parse_bridge_frame(&encode_bridge_frame(&rpc).unwrap()).unwrap(),
        rpc
    );
    assert!(!is_safe_local_terminal("../t1") && is_safe_local_terminal("spawn-sup_1.a"));
    assert!(parse_bridge_frame(br#"{"kind":"ping","ts_ms":1.5}"#).is_err());
    assert!(parse_bridge_frame(br#"{"kind":"ping","ts_ms":1,"ts_ms":2}"#).is_err());

    let legacy = parse_bridge_frame(br#"{"kind":"attach_open","stream_id":"a1","local":"t1","scope":"all","cols":80,"rows":24}"#).unwrap();
    assert!(
        matches!(legacy, BridgeFrame::AttachOpen(ref o) if o.attach_mode() == BridgeAttachMode::Observe)
    );
    let inter = BridgeFrame::AttachOpen(BridgeAttachOpen {
        stream_id: "a2".into(),
        local: "t1".into(),
        scope: BridgeScope::All,
        cols: 80,
        rows: 24,
        mode: Some(ATTACH_MODE_INTERACTIVE.into()),
    });
    assert!(
        matches!(parse_bridge_frame(&encode_bridge_frame(&inter).unwrap()).unwrap(), BridgeFrame::AttachOpen(o) if o.attach_mode().is_interactive())
    );
    assert!(parse_bridge_frame(br#"{"kind":"attach_open","stream_id":"a3","local":"t1","scope":"all","cols":80,"rows":24,"mode":"rw"}"#).is_err());

    let bin = encode_binary_frame("s1", WIRE_DATA, b"hi").unwrap();
    assert_eq!(bin, vec![1, 2, b's', b'1', 0, b'h', b'i']);
    assert_eq!(decode_binary_frame(&bin).unwrap().payload, b"hi");
    assert!(encode_binary_frame("s1", WIRE_RESIZE, &[120, 0]).is_err());

    let primary = SigningKey::from_seed(&[9; 32]).unwrap();
    let req = RequestId {
        node_id: &"a".repeat(64),
        boot_id: &"b".repeat(32),
        seq: 42,
    };
    let sig = sign_response(&primary, 101, req, 1_700_000_000_123, &[]);
    assert_eq!(
        verify_upgrade_response(
            &primary.public_key(),
            req,
            &sig.primary_key,
            &sig.sig,
            "1700000000123"
        )
        .unwrap(),
        1_700_000_000_123
    );
    assert!(
        verify_upgrade_response(
            &primary.public_key(),
            req,
            &sig.primary_key,
            &sig.sig,
            "1700000000124"
        )
        .is_err()
    );
    verify_e2e_v2_and_pkcs8();
}

#[test]
fn guardian_wire_protocol_and_activity_adversarial_contracts() {
    let ensure_req = BridgeFrame::RpcReq(BridgeRpcRequest {
        id: "g1".into(),
        local: GUARDIAN_RPC_LOCAL.into(),
        scope: BridgeScope::All,
        command: BridgeRpcCommand::EnsureGuardian {},
    });
    let encoded_req = encode_bridge_frame(&ensure_req).unwrap();
    assert_eq!(parse_bridge_frame(&encoded_req).unwrap(), ensure_req);
    assert!(
        String::from_utf8_lossy(&encoded_req).contains(r#""method":"guardian.ensure""#),
        "wire tag must serialize as guardian.ensure"
    );
    // Adversarial: deny_unknown_fields on EnsureGuardian command & result.
    assert!(
        parse_bridge_frame(
            br#"{"kind":"rpc_req","id":"g2","local":"_guardian","scope":"all","command":{"method":"guardian.ensure","extra":1}}"#
        )
        .is_err()
    );
    assert!(
        parse_bridge_frame(
            br#"{"kind":"rpc_req","id":"g3","local":"_guardian","scope":"all","command":{"method":"terminal.keys","keys":["Enter"]}}"#
        )
        .is_err(),
        "_guardian local must be rejected for non-guardian commands"
    );

    let ensure_resp = BridgeFrame::RpcResp(BridgeRpcResponse {
        id: "g1".into(),
        result: Some(BridgeRpcResult::EnsureGuardian {
            terminal: "guardian-n252".into(),
            status: "live".into(),
            engine: Some("agy".into()),
            model: Some("gemini-helium-low".into()),
            fallback: true,
            fallback_reason: Some(GuardianFallbackReason::RateLimited),
        }),
        error: None,
    });
    let encoded_resp = encode_bridge_frame(&ensure_resp).unwrap();
    assert_eq!(parse_bridge_frame(&encoded_resp).unwrap(), ensure_resp);
    assert!(
        parse_bridge_frame(
            br#"{"kind":"rpc_resp","id":"g1","result":{"method":"guardian.ensure","terminal":"guardian-n252","status":"live","fallback_reason":"rate_limited"}}"#
        )
        .is_err(),
        "fallback_reason requires fallback=true or status=degraded"
    );
    assert!(
        parse_bridge_frame(
            br#"{"kind":"rpc_resp","id":"g1","result":{"method":"guardian.ensure","terminal":"guardian-n252","status":"running","unknown":true}}"#
        )
        .is_err()
    );
    assert!(
        parse_bridge_frame(
            br#"{"kind":"rpc_resp","id":"g1","result":{"method":"guardian.ensure","terminal":"../bad","status":"running"}}"#
        )
        .is_err()
    );

    // Wire compatibility: omitted current_activity parses cleanly; NUL or >120 chars fails.
    let legacy_inv = br#"{"kind":"inventory","seq":1,"terminals":[{"local":"t1","origin":{"kind":"external"},"state":{"state":"live","pid":1},"cols":80,"rows":24,"agent_status":"idle"}]}"#;
    let BridgeFrame::Inventory(parsed_legacy) = parse_bridge_frame(legacy_inv).unwrap() else {
        panic!("expected inventory");
    };
    assert_eq!(parsed_legacy.terminals[0].current_activity, None);

    let mut overlong = parsed_legacy.terminals[0].clone();
    overlong.current_activity = Some("a".repeat(121));
    assert!(overlong.validate().is_err());
    overlong.current_activity = Some("ok\0bad".into());
    assert!(overlong.validate().is_err());
    overlong.current_activity = Some("构建验证中".repeat(24)); // 120 Unicode chars
    assert!(overlong.validate().is_ok());

    // Beat optional guardian block round-trip + validation.
    guardian_failover_beat_adversarial_contracts();
}

fn guardian_failover_beat_adversarial_contracts() {
    let mut beat = Beat::parse(&read_td("node-protocol-v1", "heartbeat.req.json")).unwrap();
    beat.guardian = Some(GuardianBeat {
        enabled: true,
        state: "live".into(),
        mode: Some("resident".into()),
        agent_id: Some("agent_guardian_n252".into()),
        session_id: Some("session_guardian_n252".into()),
        terminal_local: Some("guardian-n252".into()),
        engine: Some("agy".into()),
        model: Some("gemini-helium-low".into()),
        primary_engine: Some("claude".into()),
        primary_model: Some("claude-sonnet-4".into()),
        fallback: true,
        fallback_reason: Some(GuardianFallbackReason::RateLimited),
        switches: Some(1),
        pool_size: Some(3),
        healthy_candidates: Some(2),
        candidates: vec![
            "claude/claude-sonnet-4".into(),
            "agy/gemini-helium-low".into(),
        ],
        pid: Some(4242),
        restarts: 1,
        last_error: None,
        activity: Some("Monitoring n252 health".into()),
        screen_preview: Some(vec!["❯ ready".into()]),
        updated_at_ms: Some(1_795_600_000_000),
    });
    assert_eq!(Beat::parse(&beat.to_bytes().unwrap()).unwrap(), beat);
    beat.guardian.as_mut().unwrap().terminal_local = Some("../evil".into());
    assert_eq!(
        beat.validate().unwrap_err(),
        Error::Body("guardian.terminal_local")
    );
    let base_g = beat.guardian.clone().unwrap();
    let mut bad = base_g.clone();
    bad.terminal_local = Some("guardian-n252".into());
    bad.fallback = false;
    bad.state = "live".into();
    assert_eq!(
        bad.validate().unwrap_err(),
        Error::Body("guardian.fallback_reason")
    );
    let mut bad_pool = base_g.clone();
    bad_pool.terminal_local = Some("guardian-n252".into());
    bad_pool.healthy_candidates = Some(4);
    assert_eq!(
        bad_pool.validate().unwrap_err(),
        Error::Body("guardian.pool")
    );
    let mut bad_cand = base_g.clone();
    bad_cand.terminal_local = Some("guardian-n252".into());
    bad_cand.candidates = vec!["bad\ncand".into()];
    assert_eq!(
        bad_cand.validate().unwrap_err(),
        Error::Body("guardian.candidates")
    );
    let mut bad_prev_len = base_g.clone();
    bad_prev_len.terminal_local = Some("guardian-n252".into());
    bad_prev_len.screen_preview = Some((0..9).map(|i| format!("l{i}")).collect());
    assert_eq!(
        bad_prev_len.validate().unwrap_err(),
        Error::Body("guardian.screen_preview")
    );
    let mut ok_prev_96 = base_g.clone();
    ok_prev_96.terminal_local = Some("guardian-n252".into());
    ok_prev_96.screen_preview = Some(vec!["x".repeat(96)]);
    assert!(ok_prev_96.validate().is_ok());
    let mut bad_prev_chars = base_g.clone();
    bad_prev_chars.terminal_local = Some("guardian-n252".into());
    bad_prev_chars.screen_preview = Some(vec!["x".repeat(97)]);
    assert_eq!(
        bad_prev_chars.validate().unwrap_err(),
        Error::Body("guardian.screen_preview")
    );
    let mut bad_prev_nul = base_g.clone();
    bad_prev_nul.terminal_local = Some("guardian-n252".into());
    bad_prev_nul.screen_preview = Some(vec!["ok\0bad".into()]);
    assert_eq!(
        bad_prev_nul.validate().unwrap_err(),
        Error::Body("guardian.screen_preview")
    );
    let mut omitted = base_g;
    omitted.terminal_local = Some("guardian-n252".into());
    omitted.screen_preview = None;
    let encoded = serde_json::to_string(&omitted).unwrap();
    assert!(!encoded.contains("screen_preview"));
    assert!(omitted.validate().is_ok());
}

#[test]
fn screen_preview_inventory_bounds_and_compat() {
    let legacy = parse_bridge_frame(
        br#"{"kind":"inventory","seq":2,"terminals":[{"local":"t2","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"agent_status":"idle"}]}"#,
    )
    .unwrap();
    assert!(matches!(
        legacy,
        BridgeFrame::Inventory(ref push) if push.terminals[0].screen_preview.is_none()
    ));

    let bad_lines = format!(
        r#"{{"kind":"inventory","seq":3,"terminals":[{{"local":"t3","origin":{{"kind":"external"}},"state":{{"state":"live","pid":7}},"cols":80,"rows":24,"agent_status":"idle","screen_preview":[{}]}}]}}"#,
        (0..9)
            .map(|i| format!(r#""line {i}""#))
            .collect::<Vec<_>>()
            .join(",")
    );
    assert!(parse_bridge_frame(bad_lines.as_bytes()).is_err());

    let long_line = "x".repeat(121);
    let bad_chars = format!(
        r#"{{"kind":"inventory","seq":4,"terminals":[{{"local":"t4","origin":{{"kind":"external"}},"state":{{"state":"live","pid":7}},"cols":80,"rows":24,"agent_status":"idle","screen_preview":["{long_line}"]}}]}}"#
    );
    assert!(parse_bridge_frame(bad_chars.as_bytes()).is_err());

    assert!(
        parse_bridge_frame(
            br#"{"kind":"inventory","seq":5,"terminals":[{"local":"t5","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"agent_status":"idle","screen_preview":["ok\u0000bad"]}]}"#
        )
        .is_err()
    );
}

#[test]
fn inventory_rejects_control_chars_in_title_activity_and_preview() {
    for field in [
        r#"{"kind":"inventory","seq":6,"terminals":[{"local":"t6","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"agent_status":"idle","title":"\u001b]52;c;AAAA\u0007"}]}"#,
        r#"{"kind":"inventory","seq":6,"terminals":[{"local":"t6","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"agent_status":"idle","current_activity":"x\u009b"}]}"#,
        r#"{"kind":"inventory","seq":6,"terminals":[{"local":"t6","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"agent_status":"idle","screen_preview":["ok\u009b"]}]}"#,
        r#"{"kind":"inventory","seq":6,"terminals":[{"local":"t6","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"agent_status":"idle","screen_preview":["ok\u001b[31m"]}]}"#,
    ] {
        assert!(parse_bridge_frame(field.as_bytes()).is_err(), "{field}");
    }
    assert!(
        parse_bridge_frame(
            br#"{"kind":"inventory","seq":7,"terminals":[{"local":"t7","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"agent_status":"idle","title":"Claude","current_activity":"Running","screen_preview":["ok"]}]}"#
        )
        .is_ok()
    );
}

#[test]
fn gate_toolchain_beat_wire_contract() {
    use spawn_node_proto::heartbeat::{
        GateToolchainBeat, GateToolchainReason, GateToolchainState, MAX_GATE_TOOLCHAIN_ATTEMPTS,
    };

    let raw_beat = read_td("node-protocol-v1", "heartbeat.req.json");
    let mut beat = Beat::parse(&raw_beat).unwrap();
    assert!(beat.gate_toolchain.is_none());
    assert!(!String::from_utf8_lossy(&beat.to_bytes().unwrap()).contains("gate_toolchain"));

    let sha = "e0076ff19ecf8c98659784ca06346e84dbf2007f4be5e9eba61f8bb04a8085ec".to_string();
    let probe = "1111111111111111111111111111111111111111111111111111111111111111".to_string();

    beat.gate_toolchain = Some(GateToolchainBeat {
        version: Some("v1-20261216".into()),
        sha256: Some(sha),
        state: GateToolchainState::Ready,
        seq: Some(3),
        probe_sha256: Some(probe),
        reason: None,
        attempts: 0,
    });
    assert_eq!(Beat::parse(&beat.to_bytes().unwrap()).unwrap(), beat);

    beat.gate_toolchain = Some(GateToolchainBeat {
        version: None,
        sha256: None,
        state: GateToolchainState::Failed,
        seq: Some(3),
        probe_sha256: None,
        reason: Some(GateToolchainReason::ProbeFailed),
        attempts: 2,
    });
    assert_eq!(Beat::parse(&beat.to_bytes().unwrap()).unwrap(), beat);

    beat.gate_toolchain.as_mut().unwrap().reason = None;
    assert_eq!(
        beat.validate().unwrap_err(),
        Error::Body("gate_toolchain.reason")
    );
    beat.gate_toolchain.as_mut().unwrap().reason = Some(GateToolchainReason::DriftDetected);
    beat.gate_toolchain.as_mut().unwrap().attempts = MAX_GATE_TOOLCHAIN_ATTEMPTS + 1;
    assert_eq!(
        beat.validate().unwrap_err(),
        Error::Body("gate_toolchain.attempts")
    );
    beat.gate_toolchain.as_mut().unwrap().attempts = 1;
    beat.gate_toolchain.as_mut().unwrap().sha256 = Some("not-hex".into());
    assert_eq!(
        beat.validate().unwrap_err(),
        Error::Body("gate_toolchain.sha256")
    );
}

#[test]
fn gate_toolchain_ack_offer_wire_contract() {
    use spawn_node_proto::heartbeat::{GateToolchainOffer, MAX_GATE_TOOLCHAIN_SIZE};

    let raw_ack = read_td("node-protocol-v1", "heartbeat.resp.json");
    let mut ack = Ack::parse(&raw_ack).unwrap();
    assert!(ack.gate_toolchain.is_none());
    assert!(!String::from_utf8_lossy(&ack.to_bytes()).contains("gate_toolchain"));

    let offer = GateToolchainOffer {
        seq: 4,
        version: "v1-20261216".into(),
        url: "https://github.com/thinkseek/spawn-gate/releases/download/toolchain-v1/bundle.tar.gz"
            .into(),
        sha256: "e0076ff19ecf8c98659784ca06346e84dbf2007f4be5e9eba61f8bb04a8085ec".into(),
        size: 409_025_030,
    };
    ack.gate_toolchain = Some(offer.clone());
    assert_eq!(Ack::parse(&ack.to_bytes()).unwrap(), ack);

    let cases = [
        (
            GateToolchainOffer {
                seq: 0,
                ..offer.clone()
            },
            "gate_toolchain.seq",
        ),
        (
            GateToolchainOffer {
                version: "bad/ver".into(),
                ..offer.clone()
            },
            "gate_toolchain.version",
        ),
        (
            GateToolchainOffer {
                url: "ftp://example.com/a.tar.gz".into(),
                ..offer.clone()
            },
            "gate_toolchain.url",
        ),
        (
            GateToolchainOffer {
                url: "https://example.com/a b.tar.gz".into(),
                ..offer.clone()
            },
            "gate_toolchain.url",
        ),
        (
            GateToolchainOffer {
                url: "https:///no-host".into(),
                ..offer.clone()
            },
            "gate_toolchain.url",
        ),
        (
            GateToolchainOffer {
                size: 0,
                ..offer.clone()
            },
            "gate_toolchain.size",
        ),
        (
            GateToolchainOffer {
                size: MAX_GATE_TOOLCHAIN_SIZE + 1,
                ..offer
            },
            "gate_toolchain.size",
        ),
    ];
    for (bad, expected) in cases {
        assert_eq!(bad.validate().unwrap_err(), Error::Body(expected));
    }
}

#[test]
fn structured_runtime_and_legacy_golden_frames() {
    use serde_json::json;
    let roundtrip = |v: Value| {
        let f = parse_bridge_frame(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&f).unwrap(), v);
        assert_eq!(
            parse_bridge_frame(&encode_bridge_frame(&f).unwrap()).unwrap(),
            f
        );
    };
    roundtrip(json!({"kind":"inventory","seq":1,"terminals":[]}));
    roundtrip(json!({"kind":"ping","ts_ms":9}));
    roundtrip(json!({"type":"turn.steer","session_id":"s","turn_id":"t","msg_id":"m","text":"x"}));
    roundtrip(json!({"type":"turn.followup","session_id":"s","msg_id":"m","text":"x"}));
    roundtrip(json!({"type":"turn.interrupt","session_id":"s","turn_id":"t","reason":"stop"}));
    roundtrip(
        json!({"type":"mcp.response","session_id":"s","call_id":"c","ok":true,"result":{},"error":null}),
    );
    roundtrip(
        json!({"type":"mcp.response","session_id":"s","call_id":"c","ok":false,"result":null,"error":"denied"}),
    );
    for disposition in ["steered", "queued", "interrupted", "rejected"] {
        roundtrip(
            json!({"type":"turn.ack","session_id":"s","msg_id":"m","disposition":disposition,"reason":null}),
        );
    }
    for kind in [
        "assistant_delta",
        "assistant_message",
        "tool_call",
        "tool_result",
        "reasoning",
        "blocked",
        "completed",
        "failed",
    ] {
        roundtrip(
            json!({"type":"turn.item","session_id":"s","turn_id":"t","seq":1,"ts_ms":0,
            "item":{"kind":kind,"text":"x","tool_name":"tool","call_id":"c","payload":{}}}),
        );
    }
    for tool in [
        "spawn_report",
        "spawn_delegate_task",
        "spawn_wait",
        "spawn_read_thread",
    ] {
        roundtrip(
            json!({"type":"mcp.request","session_id":"s","call_id":"c","tool":tool,"arguments":{}}),
        );
    }
    for invalid in [
        json!({"type":"turn.ack","session_id":"s","msg_id":"m","disposition":"busy"}),
        json!({"type":"turn.item","session_id":"s","turn_id":"t","seq":1,"ts_ms":0,"item":{"kind":"shell"}}),
        json!({"type":"mcp.request","session_id":"s","call_id":"c","tool":"exec","arguments":{}}),
        json!({"type":"mcp.response","session_id":"s","call_id":"c","ok":true,"result":{},"error":"oops"}),
        json!({"type":"turn.followup","session_id":"s","msg_id":"","text":"oops"}),
    ] {
        assert!(parse_bridge_frame(&serde_json::to_vec(&invalid).unwrap()).is_err());
    }
}

#[test]
fn t3_respond_request_and_snapshot_t3_json_contracts() {
    use std::collections::BTreeMap;
    let req = BridgeFrame::RpcReq(BridgeRpcRequest {
        id: "r1".into(),
        local: "proc-abc123".into(),
        scope: BridgeScope::All,
        command: BridgeRpcCommand::RespondRequest {
            request_id: "req-42".into(),
            decision: Some("accept".into()),
            feedback: Some("ok".into()),
            answers: BTreeMap::new(),
        },
    });
    let enc = encode_bridge_frame(&req).unwrap();
    assert_eq!(parse_bridge_frame(&enc).unwrap(), req);
    assert!(String::from_utf8_lossy(&enc).contains(r#""method":"terminal.respond""#));

    // Reject empty decision+answers or empty request_id.
    assert!(
        parse_bridge_frame(
            br#"{"kind":"rpc_req","id":"r2","local":"proc-abc123","scope":"all","command":{"method":"terminal.respond","request_id":"req-42"}}"#
        )
        .is_err()
    );
    assert!(
        parse_bridge_frame(
            br#"{"kind":"rpc_req","id":"r3","local":"proc-abc123","scope":"all","command":{"method":"terminal.respond","request_id":"","decision":"accept"}}"#
        )
        .is_err()
    );

    let resp = BridgeFrame::RpcResp(BridgeRpcResponse {
        id: "r1".into(),
        result: Some(BridgeRpcResult::RespondRequest {
            request_id: "req-42".into(),
            outcome: "responded".into(),
        }),
        error: None,
    });
    let enc_resp = encode_bridge_frame(&resp).unwrap();
    assert_eq!(parse_bridge_frame(&enc_resp).unwrap(), resp);
}

#[test]
fn discovered_terminal_metadata_redacts_embedded_secrets() {
    let secret = "sk-ant-0123456789abcdef";
    let url = "https://user:pw-secret@example.com/ws";
    let mut labels = BTreeMap::new();
    labels.insert("spawn.carrier".into(), format!("Bearer tok-{secret}"));
    labels.insert(format!("{secret}.key"), "value".into());
    let summary = NodeTerminalSummary {
        structured_driver: false,
        driver_kind: Some(format!("pty {secret}")),
        local: "t1".into(),
        name: Some(format!("name {secret}")),
        origin: TerminalOrigin::SpawnManaged {
            owner_session: format!("owner {secret}"),
            terminal_name: "t1".into(),
            workspace: Some(format!("ws {url}")),
        },
        state: TerminalLiveState::Exited {
            cause: spawn_core::tui::ExitCause::Lost {
                reason: Some(format!("lost {secret}")),
            },
        },
        cwd: format!("/home/u/{secret}"),
        title: format!("title {secret}"),
        argv: vec!["claude".into(), format!("--api-key={secret}"), url.into()],
        labels,
        cols: 80,
        rows: 24,
        agent: Some(format!("claude {secret}")),
        agent_status: AgentStatus::Idle,
        agent_phase: None,
        current_activity: Some(format!("act {secret}")),
        screen_preview: Some(vec![format!("screen {secret}")]),
        session: Some(SessionAttachment {
            path: format!("/tmp/{secret}/session.jsonl"),
            format: SessionFileFormat::GenericJsonl,
            method: SessionDiscoveryMethod::ProcessOpenFd,
            confidence: DiscoveryConfidence::ExactFd,
            native_session_id: Some(secret.to_string()),
            cwd: Some(format!("{url} {secret}")),
        }),
        telemetry: Some(TerminalTelemetrySummary {
            process_count: 2,
            child_count: 1,
            total_rss_kib: 1024,
            active_command: Some(format!("curl {url} {secret}")),
            discovery_status: SessionDiscoveryStatus::ReadFailed {
                reason: format!("denied {secret}"),
            },
            session_bytes: Some(10),
            session_mtime_ms: Some(20),
        }),
        turn: 0,
        keep: false,
    };
    assert!(summary.validate().is_ok());
    let discovered = summary.to_discovered("n1");
    let encoded = serde_json::to_string(&discovered).unwrap();
    assert!(encoded.contains("[redacted]"), "{encoded}");
    for leaked in [secret, "pw-secret"] {
        assert!(!encoded.contains(leaked), "leaked {leaked:?}: {encoded}");
    }
}

#[test]
fn agent_phase_seven_states_and_summary_backwards_compat() {
    use spawn_node_proto::terminal_bridge::AgentPhase;

    let cases = [
        (AgentPhase::Working, "working", "working"),
        (AgentPhase::WaitingInput, "waiting_input", "blocked"),
        (AgentPhase::WaitingApproval, "waiting_approval", "blocked"),
        (AgentPhase::RateLimited, "rate_limited", "blocked"),
        (AgentPhase::Idle, "idle", "idle"),
        (AgentPhase::Error, "error", "unknown"),
        (AgentPhase::Unknown, "unknown", "unknown"),
    ];
    for (phase, wire, legacy) in cases {
        let encoded = serde_json::to_string(&phase).unwrap();
        assert_eq!(encoded, format!(r#""{wire}""#));
        let decoded: AgentPhase = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, phase);
        assert_eq!(phase.compat_legacy_status(), legacy);
    }

    // Closed enum rejects unknown phase names.
    for bad in [r#""blocked""#, r#""paused""#, r#""running""#, r#""""#] {
        assert!(
            serde_json::from_str::<AgentPhase>(bad).is_err(),
            "accepted {bad}"
        );
    }

    // Legacy NodeTerminalSummary without agent_phase deserializes to None and omits field on re-encode.
    let legacy_json = br#"{"kind":"inventory","seq":7,"terminals":[{"local":"t1","origin":{"kind":"external"},"state":{"state":"live","pid":1},"cols":80,"rows":24,"agent_status":"blocked"}]}"#;
    let parsed = parse_bridge_frame(legacy_json).unwrap();
    let BridgeFrame::Inventory(inv) = parsed else {
        panic!("expected inventory frame");
    };
    assert_eq!(inv.terminals.len(), 1);
    assert_eq!(inv.terminals[0].agent_phase, None);
    let reencoded =
        String::from_utf8(encode_bridge_frame(&BridgeFrame::Inventory(inv.clone())).unwrap())
            .unwrap();
    assert!(
        !reencoded.contains("agent_phase"),
        "legacy summary must omit agent_phase: {reencoded}"
    );
    assert_eq!(inv.terminals[0].to_discovered("n1").agent_phase, None);

    // Upgraded NodeTerminalSummary with agent_phase round-trips and propagates into DiscoveredTerminal.
    let mut upgraded = inv.terminals[0].clone();
    upgraded.agent_phase = Some(AgentPhase::WaitingApproval);
    let upgraded_frame = BridgeFrame::Inventory(TerminalInventoryPush {
        seq: 8,
        terminals: vec![upgraded.clone()],
    });
    let enc = encode_bridge_frame(&upgraded_frame).unwrap();
    assert!(String::from_utf8_lossy(&enc).contains(r#""agent_phase":"waiting_approval""#));
    assert_eq!(parse_bridge_frame(&enc).unwrap(), upgraded_frame);
    assert_eq!(
        upgraded.to_discovered("n1").agent_phase,
        Some(AgentPhase::WaitingApproval)
    );
}

#[test]
fn respond_answer_value_single_multi_and_validation_bounds() {
    use spawn_core::tui::TuiAction;
    use spawn_node_proto::terminal_bridge::RespondAnswerValue;

    // Single serializes as plain JSON string (100% legacy compatible); Multi serializes as JSON array.
    let mut answers = BTreeMap::new();
    answers.insert("q_single".into(), RespondAnswerValue::Single("yes".into()));
    answers.insert(
        "q_multi".into(),
        RespondAnswerValue::Multi(vec!["alpha\nline2".into(), "beta".into()]),
    );
    let frame = BridgeFrame::RpcReq(BridgeRpcRequest {
        id: "r10".into(),
        local: "proc-abc".into(),
        scope: BridgeScope::All,
        command: BridgeRpcCommand::RespondRequest {
            request_id: "req-multi".into(),
            decision: None,
            feedback: None,
            answers: answers.clone(),
        },
    });
    let enc = encode_bridge_frame(&frame).unwrap();
    let enc_str = String::from_utf8_lossy(&enc);
    assert!(enc_str.contains(r#""q_single":"yes""#), "{enc_str}");
    assert!(
        enc_str.contains(r#""q_multi":["alpha\nline2","beta"]"#),
        "{enc_str}"
    );
    assert_eq!(parse_bridge_frame(&enc).unwrap(), frame);

    // TuiAction::RespondRequest accepts both legacy string and typed array answers.
    let action_json = r#"{"action":"respond_request","request_id":"req-multi","answers":{"q1":"one","q2":["a","b"]}}"#;
    let action: TuiAction = serde_json::from_str(action_json).unwrap();
    assert_eq!(
        action,
        TuiAction::RespondRequest {
            request_id: "req-multi".into(),
            decision: None,
            feedback: None,
            answers: BTreeMap::from([
                ("q1".into(), RespondAnswerValue::Single("one".into())),
                (
                    "q2".into(),
                    RespondAnswerValue::Multi(vec!["a".into(), "b".into()]),
                ),
            ]),
        }
    );
}

#[test]
fn respond_answer_value_validation_bounds() {
    use spawn_node_proto::terminal_bridge::{
        MAX_RESPOND_ANSWER_CHARS, MAX_RESPOND_ANSWER_ITEMS, RespondAnswerValue,
    };

    // Boundary checks: exact max items (32) and exact max chars (4096) succeed.
    let max_items_cmd = BridgeRpcCommand::RespondRequest {
        request_id: "req-ok-items".into(),
        decision: None,
        feedback: None,
        answers: BTreeMap::from([(
            "q".into(),
            RespondAnswerValue::Multi(vec!["x".into(); MAX_RESPOND_ANSWER_ITEMS]),
        )]),
    };
    assert!(max_items_cmd.validate().is_ok());

    let max_chars_cmd = BridgeRpcCommand::RespondRequest {
        request_id: "req-ok-chars".into(),
        decision: None,
        feedback: None,
        answers: BTreeMap::from([(
            "q".into(),
            RespondAnswerValue::Single("a".repeat(MAX_RESPOND_ANSWER_CHARS)),
        )]),
    };
    assert!(max_chars_cmd.validate().is_ok());

    // Reject >32 multi items, >4096 total chars (single or combined multi), and NUL in key/single/multi.
    let invalid_answers: Vec<BTreeMap<String, RespondAnswerValue>> = vec![
        BTreeMap::from([(
            "q".into(),
            RespondAnswerValue::Multi(vec!["x".into(); MAX_RESPOND_ANSWER_ITEMS + 1]),
        )]),
        BTreeMap::from([(
            "q".into(),
            RespondAnswerValue::Single("a".repeat(MAX_RESPOND_ANSWER_CHARS + 1)),
        )]),
        BTreeMap::from([(
            "q".into(),
            RespondAnswerValue::Multi(vec![
                "a".repeat(MAX_RESPOND_ANSWER_CHARS / 2 + 1),
                "b".repeat(MAX_RESPOND_ANSWER_CHARS / 2),
            ]),
        )]),
        BTreeMap::from([("bad\0key".into(), RespondAnswerValue::Single("ok".into()))]),
        BTreeMap::from([("q".into(), RespondAnswerValue::Single("bad\0val".into()))]),
        BTreeMap::from([(
            "q".into(),
            RespondAnswerValue::Multi(vec!["ok".into(), "bad\0item".into()]),
        )]),
    ];
    for bad in invalid_answers {
        let cmd = BridgeRpcCommand::RespondRequest {
            request_id: "req-bad".into(),
            decision: None,
            feedback: None,
            answers: bad,
        };
        assert!(
            cmd.validate().is_err(),
            "expected validation failure for {cmd:?}"
        );
    }
}
