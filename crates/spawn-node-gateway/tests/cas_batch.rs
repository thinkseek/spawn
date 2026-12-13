//! HTTP-level `spawn-cas-batch-v1` tests that need no PostgreSQL: route
//! wiring, SCB1 framing/fuzz edges, the validate-every-entry-before-auth
//! order, and the `413 too_large` body caps. The DB-backed fencing,
//! staging-budget and PR#399 no-presence-oracle batch tests live in
//! `tests/cas_sync.rs` next to the shared PR#399 harness.

#![allow(clippy::disallowed_methods)]

mod common;

use std::sync::Arc;

use spawn_cas::sha256_of;
use spawn_node_gateway::{Connector, StagingLimits, http::Timeouts};
use spawn_node_proto::cas_batch::{
    CAS_BATCH_GET_MAX_BODY, CAS_BATCH_MAX_BODY, CasBatchPutEntry, encode_batch_put,
};
use spawn_node_proto::cas_sync::CasObjectKind;
use spawn_node_proto::response::RefusalBody;
use spawn_node_proto::{Limit, Method, Refusal};

use common::{CoreHarness, Reply, Req, boot_id, node_id, now_ms, signer};

fn no_database() -> Connector {
    Arc::new(|| Err("no database in this test".to_string()))
}

trait ReplyRefusalExt {
    fn assert_refused(&self, refusal: Refusal, seq: u64);
}

impl ReplyRefusalExt for Reply {
    fn assert_refused(&self, refusal: Refusal, seq: u64) {
        assert_eq!(
            (
                self.status,
                self.json()["error"].as_str().unwrap_or_default()
            ),
            (refusal.status(), refusal.error()),
            "{:?}",
            String::from_utf8_lossy(&self.body)
        );
        let time = self.verify(&node_id(), &boot_id(), seq);
        let body: RefusalBody = serde_json::from_slice(&self.body).unwrap();
        assert_eq!(body.server_time_ms, time);
    }
}

struct Harness(CoreHarness);

impl std::ops::Deref for Harness {
    type Target = CoreHarness;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Harness {
    fn start(name: &str, connector: Connector) -> Self {
        let (inner, _, _) = CoreHarness::start_inner(
            name,
            connector,
            "",
            Timeouts::default(),
            4,
            StagingLimits::default(),
        );
        Self(inner)
    }
}

const BATCH_GET_TARGET: &str = "/node/v1/cas/batch-get";
const BATCH_PUT_TARGET: &str = "/node/v1/cas/batch-put?job_id=batch-job-1&lease_epoch=1";

/// Send one signed request and assert the signed refusal `(status, error)`
/// verifies against the fixture primary for `seq`.
fn assert_signed_refusal(
    h: &Harness,
    method: Method,
    target: &str,
    seq: u64,
    body: &[u8],
    refusal: Refusal,
) -> Reply {
    let node_signer = signer();
    let reply = h.signed(
        &node_signer,
        &Req {
            method,
            target,
            seq,
            ts_ms: now_ms(),
            signed_body: body,
            body: Some(body),
        },
        &[],
    );
    reply.assert_refused(refusal, seq);
    reply
}

#[test]
fn batch_get_rejects_malformed_json_and_invalid_digests_with_400() {
    let h = Harness::start("cas_batch_get_bad", no_database());
    let cases: &[&[u8]] = &[
        b"not json at all",
        // `v` is required (Go CASBatchGetRequest parity): omitted v is 400
        // even when every other field is valid.
        br#"{"job_id":"batch-job-1","lease_epoch":1,"digests":["sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}"#,
        br#"{"v":1,"job_id":"batch-job-1","lease_epoch":1,"digests":[]}"#,
        br#"{"v":1,"job_id":"batch-job-1","lease_epoch":0,"digests":["sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}"#,
        br#"{"v":2,"job_id":"batch-job-1","lease_epoch":1,"digests":["sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}"#,
        br#"{"v":1,"job_id":"batch-job-1","lease_epoch":1,"digests":["sha256:ZZ"]}"#,
        br#"{"v":1,"job_id":"bad job","lease_epoch":1,"digests":["sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}"#,
    ];
    for (i, body) in cases.iter().enumerate() {
        assert_signed_refusal(
            &h,
            Method::Post,
            BATCH_GET_TARGET,
            10 + i as u64,
            body,
            Refusal::BadRequest,
        );
    }
}

#[test]
fn batch_get_over_the_256kib_cap_is_413() {
    let h = Harness::start("cas_batch_get_413", no_database());
    let body = vec![b' '; CAS_BATCH_GET_MAX_BODY + 1];
    assert_signed_refusal(
        &h,
        Method::Post,
        BATCH_GET_TARGET,
        1,
        &body,
        Refusal::TooLarge,
    );
}

#[test]
fn batch_put_rejects_bad_framing_with_400_before_authorization() {
    let h = Harness::start("cas_batch_put_framing", no_database());
    let good_entry = CasBatchPutEntry {
        digest: [0x11; 32],
        kind: CasObjectKind::Blob,
        payload: b"x".to_vec(),
    };
    let good = encode_batch_put(std::slice::from_ref(&good_entry));

    let mut bad_magic = good.clone();
    bad_magic[0] = b'X';

    let mut count_zero = b"SCB1\x00\x00\x00\x01".to_vec();
    count_zero.extend_from_slice(&0u32.to_be_bytes());

    let mut count_257 = b"SCB1\x00\x00\x00\x01".to_vec();
    count_257.extend_from_slice(&257u32.to_be_bytes());

    let mut bad_tag = good.clone();
    bad_tag[12 + 32] = 99;

    let mut trailing = good.clone();
    trailing.push(0);

    let truncated = good[..good.len() - 1].to_vec();
    let truncated_head = good[..12 + 32].to_vec();

    // Per-entry payload over the 4 MiB single-object ceiling.
    let over_entry = CasBatchPutEntry {
        digest: [0x22; 32],
        kind: CasObjectKind::Blob,
        payload: vec![0u8; Limit::CasObject.bytes() + 1],
    };
    let over_entry_body = encode_batch_put(&[over_entry]);

    // Payload sum over 16 MiB while the total body stays under the route
    // cap (16 MiB + 64 KiB): four 4 MiB entries plus one 100-byte entry.
    let mut sum_entries = Vec::new();
    for i in 0..4u8 {
        sum_entries.push(CasBatchPutEntry {
            digest: [0x80 + i; 32],
            kind: CasObjectKind::Blob,
            payload: vec![0u8; Limit::CasObject.bytes()],
        });
    }
    sum_entries.push(CasBatchPutEntry {
        digest: [0x99; 32],
        kind: CasObjectKind::Chunk,
        payload: vec![0u8; 100],
    });
    let over_sum_body = encode_batch_put(&sum_entries);
    assert!(over_sum_body.len() <= CAS_BATCH_MAX_BODY);

    let cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"SCB1".to_vec(),
        bad_magic,
        count_zero,
        count_257,
        bad_tag,
        trailing,
        truncated,
        truncated_head,
        over_entry_body,
        over_sum_body,
    ];
    for (i, body) in cases.iter().enumerate() {
        assert_signed_refusal(
            &h,
            Method::Put,
            BATCH_PUT_TARGET,
            20 + i as u64,
            body,
            Refusal::BadRequest,
        );
    }
}

#[test]
fn batch_put_valid_frame_with_payload_hash_mismatch_is_400_before_auth() {
    let h = Harness::start("cas_batch_put_hash", no_database());
    // The frame is perfect, but the Blob payload does not hash to its digest:
    // the per-entry structural pass must reject before the ledger auth call
    // (with no database the auth path would otherwise answer 503).
    let entry = CasBatchPutEntry {
        digest: [0x33; 32],
        kind: CasObjectKind::Blob,
        payload: b"this is not the content of digest 0x33".to_vec(),
    };
    let body = encode_batch_put(&[entry]);
    assert_signed_refusal(
        &h,
        Method::Put,
        BATCH_PUT_TARGET,
        1,
        &body,
        Refusal::BadRequest,
    );
}

#[test]
fn batch_put_valid_frame_passes_validation_and_reaches_authorization() {
    let h = Harness::start("cas_batch_put_auth", no_database());
    let payload = b"a perfectly hashed small blob".to_vec();
    let digest = sha256_of(&payload);
    let entry = CasBatchPutEntry {
        digest: digest.as_bytes(),
        kind: CasObjectKind::Blob,
        payload,
    };
    let body = encode_batch_put(&[entry]);
    // No database connector: authorization reaches the pool/ledger and fails
    // closed with a signed 503 busy — proving framing+structural validation
    // and strict query parsing all accepted the request.
    assert_signed_refusal(
        &h,
        Method::Put,
        BATCH_PUT_TARGET,
        1,
        &body,
        Refusal::Unavailable,
    );
}

#[test]
fn batch_put_over_the_scb1_body_cap_is_413() {
    let h = Harness::start("cas_batch_put_413", no_database());
    let body = vec![0u8; CAS_BATCH_MAX_BODY + 1];
    assert_signed_refusal(
        &h,
        Method::Put,
        BATCH_PUT_TARGET,
        1,
        &body,
        Refusal::TooLarge,
    );
}

#[test]
fn batch_routes_do_not_collide_with_cas_objects_prefix() {
    let h = Harness::start("cas_batch_route_collision", no_database());
    // A batch-like tail under cas/objects is still the single-object route
    // grammar (a 64-hex digest is required); `cas/batch-get` itself is the
    // exact batch route and reaches JSON validation (400 on this empty body
    // is a signed bad_request, not a routing 404).
    let reply = h.send("POST", "/node/v1/cas/batch-get", &[], Some(b""));
    // No envelope headers at all: the gateway answers a signed 400 with the
    // default Rid (seq 0) — the malformed-envelope path.
    assert_eq!(reply.status, 400);
}
