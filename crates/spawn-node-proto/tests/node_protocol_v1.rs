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
    Ack, Beat, FEATURE_USAGE_REPORT, MAX_BATTERY_PCT, MAX_RELEASE_ASSETS, MAX_REMAINING_MINS,
    NEXT_BEAT_IDLE_MS, PowerTelemetry, Release, Upgrade, UpgradeState,
};
use spawn_node_proto::json::OrderedMap;
use spawn_node_proto::response::{RefusalBody, RequestId, sign_response, verify_response};
use spawn_node_proto::result::{ResultMeta, build_body};
use spawn_node_proto::spec::{Holds, NodeSpec, spec_sha256};
use spawn_node_proto::terminal_bridge::{
    ATTACH_MODE_INTERACTIVE, BridgeAttachMode, BridgeAttachOpen, BridgeFrame, BridgeRpcCommand,
    BridgeRpcRequest, BridgeScope, NodeTerminalSummary, TerminalInventoryPush, WIRE_DATA,
    WIRE_RESIZE, decode_binary_frame, encode_binary_frame, encode_bridge_frame,
    is_safe_local_terminal, parse_bridge_frame, verify_upgrade_response,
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
    let digest = Digest::parse(t.rsplit('/').next().unwrap()).unwrap();
    assert_eq!(artifact_path(&digest), t);
    check_request(
        &m,
        &t,
        |k| {
            hdrs.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(k))
                .map(|(_, x)| x.as_str())
        },
        &body,
    )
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

    let meta_b = read_td("node-protocol-v1", "result.meta.json");
    let log_b = read_td("node-protocol-v1", "result.log");
    ResultMeta::parse(&meta_b)
        .unwrap()
        .check_log(&log_b)
        .unwrap();
    let rbody = build_body(&meta_b, &log_b);
    let rh = signer
        .sign(
            Method::Post,
            "/node/v1/jobs/gate-0123456789ab-k3x9q2ma/result",
            4,
            1_795_600_300_000,
            &meta_b,
        )
        .unwrap()
        .to_headers();
    assert_eq!(rh[4].1, s(v, "result_sig"));
    let rchk = check_request(
        "POST",
        "/node/v1/jobs/gate-0123456789ab-k3x9q2ma/result",
        |k| rh.iter().find(|(n, _)| *n == k).map(|(_, x)| x.as_str()),
        &rbody,
    )
    .unwrap();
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
    assert_eq!(node.public_key().to_b64u(), s(&v, "node_pubkey_b64u"));
    assert_eq!(node.public_key().key_id(), s(&v, "node_id"));
    assert_eq!(primary.public_key().to_b64u(), s(&v, "primary_pubkey_b64u"));
    assert_eq!(primary.public_key().key_id(), s(&v, "primary_key_id"));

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
    assert_eq!(sha256_hex(&beat_in), s(&v, "beat_signing_input_sha256"));
    assert_eq!(node.sign_b64u(&beat_in), s(&v, "beat_sig"));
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
    let checked = check_request(
        "POST",
        "/node/v1/heartbeat",
        |k| bh.iter().find(|(n, _)| *n == k).map(|(_, x)| x.as_str()),
        &beat_b,
    )
    .unwrap();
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
        let b = RefusalBody::new(ref_, row["server_time_ms"].as_u64().unwrap()).to_bytes();
        assert_eq!(b, s(row, "body").as_bytes());
        let rq = RequestId {
            node_id: s(row, "node_id"),
            boot_id: s(row, "boot_id"),
            seq: row["seq"].as_u64().unwrap(),
        };
        assert_eq!(
            sign_response(
                &primary,
                st,
                rq,
                row["server_time_ms"].as_u64().unwrap(),
                &b
            )
            .sig,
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
        let err = check_request(
            &m,
            &t,
            |k| {
                hdrs.iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(k))
                    .map(|(_, x)| x.as_str())
            },
            &body,
        )
        .expect_err(name);
        assert_eq!(err.refusal(), Refusal::BadRequest, "{name}");
    }
}

fn verify_agent_context_pack(key: &SigningKey, node_id: &str) {
    let pack = format!("sha256:{}", "c".repeat(64));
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
    let wrong_d = format!("sha256:{}", "d".repeat(64));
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
            digest: format!("sha256:{}", "e".repeat(64)),
            size: 128,
            url: format!("/node/v1/artifacts/sha256:{}", "e".repeat(64)),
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
    let dc = format!("sha256:{}", "c".repeat(64));
    let get = format!("/node/v1/cas/objects/{da}?job_id=job-0001&lease_epoch=12");
    assert_eq!(CAS_HAVE_PATH, "/node/v1/cas/have");
    assert_eq!(
        checkpoint_path("job-0001"),
        "/node/v1/jobs/job-0001/checkpoint"
    );
    assert_eq!(
        cas_object_path(da, "job-0001", 12, CasObjectKind::ChunkIndex),
        format!("{get}&kind=chunk_index")
    );
    assert!(matches!(
        Verb::route(Method::Get, &get),
        Ok(Verb::CasObjectGet { .. })
    ));
    assert!(Verb::route(Method::Get, &format!("{get}&kind=chunk_index")).is_err());
    assert!(Verb::route(Method::Put, &get).is_err());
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
        tree_digest: dc,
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
    // Strict base64url + prefix + clock skew + target grammar + SCB1 batch routes.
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

    // Go #34 CAS wire parity.
    let da = format!("sha256:{}", "a".repeat(64));
    verify_cas_go_parity_and_heartbeat(&da);

    // Heartbeat power, upgrade, release, and ack features.
    let mut beat = Beat::parse(&read_td("node-protocol-v1", "heartbeat.req.json")).unwrap();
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
    };
    assert_eq!(Ack::parse(&ack.to_bytes()).unwrap(), ack);
}

fn verify_e2e_v2_and_pkcs8() {
    let ev = json_td("spawn-e2e-v2", "vectors.json");
    let sk = SigningKey::from_seed(&seed32(&ev, "sender_ed25519_seed_hex")).unwrap();
    let req_e = &ev["request_envelope"];
    let req_hdr = s(&ev, "request_signing_input");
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
    let v2_ring = read_td("pkcs8-ed25519-v2", "key.v2-ring.der");
    let pair = Ed25519KeyPair::from_pkcs8(&v2_ring).unwrap();
    let msg = s(&pv, "message").as_bytes();
    assert_eq!(b64u(pair.sign(msg).as_ref()), s(&pv, "signature_b64u"));
    UnparsedPublicKey::new(&ED25519, &pk.public_key().0)
        .verify(msg, pair.sign(msg).as_ref())
        .unwrap();
    for item in json_td("pkcs8-ed25519-v2", "reject.json")
        .as_array()
        .unwrap()
    {
        let raw = URL_SAFE_NO_PAD.decode(s(item, "der_b64u")).unwrap();
        assert!(Ed25519KeyPair::from_pkcs8(&raw).is_err());
    }
}

#[test]
fn terminal_bridge_and_e2e_v2_pkcs8_contracts() {
    // Terminal bridge JSON & binary frames + upgrade signature.
    let inv = BridgeFrame::Inventory(TerminalInventoryPush {
        seq: 1,
        terminals: vec![NodeTerminalSummary {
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
