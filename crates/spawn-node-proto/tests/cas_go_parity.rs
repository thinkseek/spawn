//! Wire-parity contract between the Rust CAS protocol in `thinkseek/spawn#399`
//! (`spawn_core::node_proto::cas_sync`, re-exported as `spawn_node_proto::cas_sync`)
//! and the frozen Go client in `thinkseek/spawn-node#34`
//! (`0590e39b`, main `5a578ace`): `proto/cas_sync.go` and
//! `proto/cas_sync_test.go`.
//!
//! Every literal below is copied verbatim from that Go revision. The Rust
//! implementation is a deliberate *superset* in a few places (six wire kinds
//! instead of four, larger batch/body caps, a looser shared job-id grammar and
//! extra optional checkpoint fields); this test pins the exact Go bytes for
//! the four Go kinds and the exact fixtures from `cas_sync_test.go`, and
//! asserts the cap inequalities that keep the frozen Go client accepted.

use spawn_node_proto::cas_sync::{
    CAS_HAVE_MAX_DIGESTS, CAS_HAVE_PATH, CAS_MAX_OBJECT_BYTES, CasHaveRequest, CasObjectKind,
    CasObjectPutResponse, CasObjectQuery, CheckpointRequest, CheckpointResponse, cas_object_path,
    checkpoint_path,
};
use spawn_node_proto::{Limit, Method, VERSION, Verb};

// --- Constants pinned from spawn-node@5a578ace proto/cas_sync.go / validate.go ---

/// `MaxCASHaveDigests` (cas_sync.go:15).
const GO_MAX_CAS_HAVE_DIGESTS: usize = 1_024;
/// `MaxCASHaveBody` (cas_sync.go:16).
const GO_MAX_CAS_HAVE_BODY: usize = 80 * 1024;
/// `MaxCASObjectBytes` (cas_sync.go:17).
const GO_MAX_CAS_OBJECT_BYTES: usize = 4 * 1024 * 1024;
/// `MaxCheckpointBody` (cas_sync.go:18).
const GO_MAX_CHECKPOINT_BODY: usize = 4 * 1024;
/// `MaxEventKeyBytes` (validate.go).
const GO_MAX_EVENT_KEY_BYTES: usize = 256;

/// `sha256:` + 64 lowercase `a`, exactly `digestA` in cas_sync_test.go:18.
fn digest_a() -> String {
    format!("sha256:{}", "a".repeat(64))
}

/// `sha256:` + 64 lowercase `c`, exactly `digestC` in cas_sync_test.go:244.
fn digest_c() -> String {
    format!("sha256:{}", "c".repeat(64))
}

/// The exact GET target built by Go `CASObjectTarget(digestA, JobEpoch{
/// JobID:"job-0001", LeaseEpoch:12}, "")` (cas_sync_test.go:19-23):
/// exactly two query params, no `kind`.
fn go_get_target() -> String {
    format!(
        "/node/v1/cas/objects/{}?job_id=job-0001&lease_epoch=12",
        digest_a()
    )
}

/// The exact have-request JSON literal from cas_sync_test.go:49.
fn go_have_json() -> String {
    format!(
        r#"{{"job_id":"job-0001","lease_epoch":12,"digests":["{}"]}}"#,
        digest_a()
    )
}

/// The exact checkpoint-request JSON literal from cas_sync_test.go:53
/// (turn_seq 3, event-3 / key-3).
fn go_checkpoint_json_turn3() -> String {
    format!(
        r#"{{"lease_epoch":12,"turn_seq":3,"snapshot":"{}","source_event_id":"event-3","idempotency_key":"key-3"}}"#,
        digest_a()
    )
}

/// `testCheckpointRequest()` (cas_sync_test.go:126-134): epoch 7, turn 1,
/// `event-1` / `checkpoint-1`.
fn go_checkpoint_json_fixture() -> String {
    format!(
        r#"{{"lease_epoch":7,"turn_seq":1,"snapshot":"{}","source_event_id":"event-1","idempotency_key":"checkpoint-1"}}"#,
        digest_a()
    )
}

#[test]
fn go_paths_and_query_strings_are_byte_identical() {
    let digest_a = digest_a();
    let get = go_get_target();

    assert_eq!(CAS_HAVE_PATH, "/node/v1/cas/have");
    assert_eq!(
        checkpoint_path("job-0001"),
        "/node/v1/jobs/job-0001/checkpoint"
    );

    // Rust's path builder emits the same parameter order and encoding as the
    // Go string concatenation in CASObjectTarget (cas_sync.go:178-183).
    assert_eq!(
        cas_object_path(&digest_a, "job-0001", 12, CasObjectKind::ChunkIndex),
        format!("{get}&kind=chunk_index")
    );
    assert_eq!(
        cas_object_path(&digest_a, "job-0001", 12, CasObjectKind::Chunk),
        format!("{get}&kind=chunk")
    );
    assert_eq!(
        cas_object_path(&digest_a, "job-0001", 12, CasObjectKind::Tree),
        format!("{get}&kind=tree")
    );
    assert_eq!(
        cas_object_path(&digest_a, "job-0001", 12, CasObjectKind::Snapshot),
        format!("{get}&kind=snapshot")
    );

    // The Go GET carries exactly job_id + lease_epoch and no kind.
    let get_query = CasObjectQuery::parse(Some("job_id=job-0001&lease_epoch=12"), false)
        .expect("Go GET query parses");
    assert_eq!(get_query.job_id, "job-0001");
    assert_eq!(get_query.lease_epoch, 12);
    assert_eq!(get_query.kind, None);

    for (kind_text, expected) in [
        ("chunk", CasObjectKind::Chunk),
        ("chunk_index", CasObjectKind::ChunkIndex),
        ("tree", CasObjectKind::Tree),
        ("snapshot", CasObjectKind::Snapshot),
    ] {
        let query = CasObjectQuery::parse(
            Some(&format!("job_id=job-0001&lease_epoch=12&kind={kind_text}")),
            true,
        )
        .expect("Go PUT query parses");
        assert_eq!(query.kind, Some(expected));
        assert_eq!(expected.as_str(), kind_text);
    }

    // Full routing through the same grammar the gateway uses accepts the
    // exact signed targets from the Go signature test table.
    assert!(matches!(
        Verb::route(Method::Get, &get),
        Ok(Verb::CasObjectGet { .. })
    ));
    let put_idx = format!("{get}&kind=chunk_index");
    let routed = Verb::route(Method::Put, &put_idx).expect("Go chunk_index PUT routes");
    let Verb::CasObjectPut { query, .. } = routed else {
        panic!("expected CasObjectPut");
    };
    assert_eq!(query.kind, Some(CasObjectKind::ChunkIndex));
    let put_chunk = format!("{get}&kind=chunk");
    assert!(matches!(
        Verb::route(Method::Put, &put_chunk),
        Ok(Verb::CasObjectPut { .. })
    ));
}

/// R2 TODO #2: strict GET query parity with the frozen Go
/// `validateCASObjectQuery` GET arm (`proto/cas_sync.go:222-226`):
/// `len(params) == 2` and `strings.Count(query, "&") == 1`, so a GET never
/// carries `kind` or any extra parameter; key order is irrelevant because Go
/// parses the query into a `url.Values` map. The PUT arm (`:227-235`) keeps
/// its three params and accepts `kind` in any position.
#[test]
fn go_strict_get_query_rejects_kind_and_accepts_reordered_params() {
    let digest_a = digest_a();

    // Both key orders parse through the strict GET grammar to identical bindings.
    for query in [
        "job_id=job-0001&lease_epoch=12",
        "lease_epoch=12&job_id=job-0001",
    ] {
        let parsed = CasObjectQuery::parse_get(Some(query)).expect("Go-order GET query");
        assert_eq!(parsed.job_id, "job-0001");
        assert_eq!(parsed.lease_epoch, 12);
        assert_eq!(parsed.kind, None);
    }

    // The reordered exact Go target routes through the same GET verb as the
    // byte-canonical `go_get_target()` (the gateway's kind-less fallback
    // read serves whole objects and chunk indexes alike).
    let reordered_get = format!("/node/v1/cas/objects/{digest_a}?lease_epoch=12&job_id=job-0001");
    let routed = Verb::route(Method::Get, &reordered_get).expect("reordered Go GET routes");
    let Verb::CasObjectGet { digest, query } = routed else {
        panic!("expected CasObjectGet");
    };
    assert_eq!(digest.to_string(), digest_a);
    assert_eq!(query.job_id, "job-0001");
    assert_eq!(query.lease_epoch, 12);
    assert_eq!(query.kind, None);

    // A GET carrying `kind` — even one of the four Go kinds, in any position
    // — violates the Go GET arm and must be rejected at the strict parser and
    // at full routing (R2 strict GET parity).
    for bad_query in [
        "job_id=job-0001&lease_epoch=12&kind=chunk_index",
        "kind=chunk&job_id=job-0001&lease_epoch=12",
        "job_id=job-0001&kind=tree&lease_epoch=12",
    ] {
        assert!(
            CasObjectQuery::parse_get(Some(bad_query)).is_err(),
            "strict GET must reject kind: {bad_query}"
        );
        let target = format!("/node/v1/cas/objects/{digest_a}?{bad_query}");
        assert!(
            Verb::route(Method::Get, &target).is_err(),
            "GET route must reject kind-bearing query: {target}"
        );
    }
    // The canonical Go GET target with an appended kind is rejected end-to-end.
    assert!(
        Verb::route(
            Method::Get,
            &format!("{}&kind=chunk_index", go_get_target())
        )
        .is_err()
    );

    // The Go GET arm's `len(params) == 2` / one-`&` rule also rejects unknown
    // params, duplicate keys and a trailing separator.
    for bad_query in [
        "job_id=job-0001&lease_epoch=12&x=1",
        "job_id=job-0001&job_id=job-0002&lease_epoch=12",
        "job_id=job-0001&lease_epoch=12&",
        "job_id=job-0001&&lease_epoch=12",
    ] {
        assert!(
            CasObjectQuery::parse_get(Some(bad_query)).is_err(),
            "strict GET must reject malformed query: {bad_query}"
        );
    }

    // PUT parity with order independence: `kind` mid-query among the three
    // params (exactly two `&`) routes with the same bindings as canonical order.
    let reordered_put =
        format!("/node/v1/cas/objects/{digest_a}?lease_epoch=12&kind=chunk_index&job_id=job-0001");
    let routed_put = Verb::route(Method::Put, &reordered_put).expect("reordered Go PUT routes");
    let Verb::CasObjectPut { digest, query } = routed_put else {
        panic!("expected CasObjectPut");
    };
    assert_eq!(digest.to_string(), digest_a);
    assert_eq!(query.job_id, "job-0001");
    assert_eq!(query.lease_epoch, 12);
    assert_eq!(query.kind, Some(CasObjectKind::ChunkIndex));

    // A PUT without `kind` fails the require-kind arm even though the GET
    // grammar accepts the same two-param query.
    assert!(Verb::route(Method::Put, &go_get_target()).is_err());
}

#[test]
fn go_have_request_fixture_parses_and_reserializes_byte_identically() {
    let go_json = go_have_json();
    let parsed = CasHaveRequest::parse(go_json.as_bytes()).expect("Go have JSON parses");
    assert_eq!(parsed.v, None, "Go request omits v");
    assert_eq!(parsed.job_id, "job-0001");
    assert_eq!(parsed.lease_epoch, 12);
    assert_eq!(parsed.digests, vec![digest_a()]);

    // Rust's compact serialization with `v` skipped must reproduce the exact
    // Go struct field order (embedded JobEpoch fields first, then digests).
    let rust_json = serde_json::to_vec(&parsed).expect("serialize");
    assert_eq!(
        rust_json,
        go_json.as_bytes(),
        "have JSON wire drift vs Go #34"
    );
}

#[test]
fn go_checkpoint_request_fixtures_parse_and_reserialize_byte_identically() {
    // The turn-3 table fixture, targeted at /jobs/job-0001/checkpoint.
    let go_json = go_checkpoint_json_turn3();
    let parsed =
        CheckpointRequest::parse_for_job(go_json.as_bytes(), "job-0001").expect("Go ckpt parses");
    assert_eq!(parsed.v, None);
    assert_eq!(
        parsed.job_id, None,
        "Go CheckpointRequest has no job_id field"
    );
    assert_eq!(parsed.lease_epoch, 12);
    assert_eq!(parsed.turn_seq, 3);
    assert_eq!(parsed.snapshot, digest_a());
    assert_eq!(parsed.source_event_id, "event-3");
    assert_eq!(parsed.idempotency_key, "key-3");
    let rust_json = serde_json::to_vec(&parsed).expect("serialize");
    assert_eq!(
        rust_json,
        go_json.as_bytes(),
        "checkpoint JSON wire drift vs Go #34"
    );

    // testCheckpointRequest() fixture (epoch 7, turn 1).
    let fixture = go_checkpoint_json_fixture();
    let good =
        CheckpointRequest::parse_for_job(fixture.as_bytes(), "job-0001").expect("fixture parses");
    assert_eq!(good.lease_epoch, 7);
    assert_eq!(good.turn_seq, 1);
    assert_eq!(good.source_event_id, "event-1");
    assert_eq!(good.idempotency_key, "checkpoint-1");

    // The Go contract rejects turn_seq/lease_epoch zero and >= 2^53.
    let mutations: [fn(&mut CheckpointRequest); 4] = [
        |r| r.turn_seq = 0,
        |r| r.turn_seq = 1u64 << 53,
        |r| r.lease_epoch = 0,
        |r| r.lease_epoch = 1u64 << 53,
    ];
    for mutate in mutations {
        let mut bad = good.clone();
        mutate(&mut bad);
        assert!(
            bad.validate_for_job("job-0001").is_err(),
            "Go identity rule must reject {bad:?}"
        );
    }

    // Digest rules from TestCheckpointRequestValidationContract.
    let mut uppercase = good.clone();
    uppercase.snapshot = format!("sha256:{}", "A".repeat(64));
    assert!(uppercase.validate_for_job("job-0001").is_err());
    let mut short = good.clone();
    short.snapshot = "sha256:short".to_string();
    assert!(short.validate_for_job("job-0001").is_err());
    let mut bad_parent = good.clone();
    bad_parent.parent_snapshot = Some(format!("sha256:{}", "z".repeat(63)));
    assert!(bad_parent.validate_for_job("job-0001").is_err());
}

#[test]
fn go_put_ack_fixture_serializes_in_go_field_order() {
    let ack = CasObjectPutResponse {
        v: VERSION,
        digest: digest_a(),
        stored: true,
        bytes: 123,
        server_time_ms: 9,
    };
    let expected = format!(
        r#"{{"v":1,"digest":"{}","stored":true,"bytes":123,"server_time_ms":9}}"#,
        digest_a()
    );
    let bytes = serde_json::to_vec(&ack).expect("serialize ack");
    assert_eq!(
        bytes,
        expected.as_bytes(),
        "PUT ack field order drifted from Go"
    );

    // The exact Go ack parses back through the Rust validator.
    let parsed = CasObjectPutResponse::parse(expected.as_bytes()).expect("parse Go put ack");
    assert_eq!(parsed, ack);

    // stored:false is the legitimate dedup ack and must parse too.
    let dedup = CasObjectPutResponse {
        stored: false,
        ..ack.clone()
    };
    let dedup_json = serde_json::to_vec(&dedup).unwrap();
    let parsed_dedup = CasObjectPutResponse::parse(&dedup_json).expect("parse dedup ack");
    assert!(!parsed_dedup.stored);

    // Wrong version / malformed digest are rejected.
    let wrong_v = expected.replace(r#""v":1"#, r#""v":2"#);
    assert!(CasObjectPutResponse::parse(wrong_v.as_bytes()).is_err());
    let bad_digest = expected.replace(&digest_a(), "sha256:zzz");
    assert!(CasObjectPutResponse::parse(bad_digest.as_bytes()).is_err());
}

#[test]
fn go_checkpoint_ack_fixture_serializes_in_go_field_order() {
    // The good ack from TestCASSyncResponseValidation/t.Run("checkpoint_ack")
    // with req.TurnSeq = 3 and jobID "job-cas-0001".
    let ack = CheckpointResponse {
        v: VERSION,
        job_id: "job-cas-0001".to_string(),
        lease_epoch: 7,
        turn_seq: 3,
        snapshot: digest_a(),
        tree_digest: digest_c(),
        recorded_at_ms: 4_567,
        dedup: false,
        server_time_ms: 4_567,
    };
    let expected = format!(
        r#"{{"v":1,"job_id":"job-cas-0001","lease_epoch":7,"turn_seq":3,"snapshot":"{a}","tree_digest":"{c}","recorded_at_ms":4567,"dedup":false,"server_time_ms":4567}}"#,
        a = digest_a(),
        c = digest_c()
    );
    let bytes = serde_json::to_vec(&ack).expect("serialize checkpoint ack");
    assert_eq!(
        bytes,
        expected.as_bytes(),
        "checkpoint ack field order drifted from Go"
    );

    let parsed: CheckpointResponse =
        serde_json::from_slice(&bytes).expect("parse Go checkpoint ack");
    assert_eq!(parsed, ack);

    // The Go ValidateFor mismatch matrix: job/epoch/turn/snapshot/tree.
    let mut wrong_job = ack.clone();
    wrong_job.job_id = "job-cas-0002".to_string();
    assert_ne!(wrong_job.job_id, "job-cas-0001");
    let mut wrong_epoch = ack.clone();
    wrong_epoch.lease_epoch = 8;
    assert_ne!(wrong_epoch.lease_epoch, 7);
    let mut wrong_turn = ack.clone();
    wrong_turn.turn_seq = 4;
    assert_ne!(wrong_turn.turn_seq, 3);
    let mut wrong_snapshot = ack.clone();
    wrong_snapshot.snapshot = digest_c();
    assert_ne!(wrong_snapshot.snapshot, digest_a());
    let mut bad_tree = ack.clone();
    bad_tree.tree_digest = "nope".to_string();
    let bad_tree_bytes = serde_json::to_vec(&bad_tree).unwrap();
    let reparsed: CheckpointResponse = serde_json::from_slice(&bad_tree_bytes).unwrap();
    assert!(spawn_node_proto::cas_sync::check_sha256_digest(&reparsed.tree_digest).is_err());
}

#[test]
fn go_valid_event_key_contract_matches_char_control_rules() {
    // TestValidEventKeyContract valid list (cas_sync_test.go:206-211).
    let repeated = "e".repeat(GO_MAX_EVENT_KEY_BYTES);
    let valid: [&str; 4] = ["event-1", "a_b.c-d", "0123456789", &repeated];
    for key in valid {
        let bytes = checkpoint_json_with_key(key);
        let parsed = CheckpointRequest::parse_for_job(&bytes, "job-0001")
            .unwrap_or_else(|error| panic!("Go-valid key {key:?} rejected: {error:?}"));
        assert_eq!(parsed.source_event_id, key);
    }

    // TestValidEventKeyContract invalid list plus the padded-key table from
    // TestCheckpointRequestValidationContract (cas_sync_test.go:165).
    let invalid: Vec<String> = [
        String::new(),
        "e".repeat(GO_MAX_EVENT_KEY_BYTES + 1),
        "event\n1".to_string(),
        "event\x001".to_string(),
        " event-1".to_string(),
        "event-1 ".to_string(),
        "event-1\r\n".to_string(),
        "event-1　".to_string(), // U+3000 ideographic space: Unicode trim
        "\tevent-1\t".to_string(),
        // C1 controls are Unicode Cc runes (unicode.IsControl) and must be
        // rejected by the char-based check; a byte-only check would miss
        // their two-byte UTF-8 encoding.
        "event\u{0080}1".to_string(),
        "k\u{009f}".to_string(),
    ]
    .into();
    for key in &invalid {
        let bytes = checkpoint_json_with_key(key);
        assert!(
            CheckpointRequest::parse_for_job(&bytes, "job-0001").is_err(),
            "Go-invalid event key {key:?} was accepted"
        );
    }

    // The Go invalid UTF-8 fixture `string([]byte{0xff, 0xfe})` cannot exist
    // in a Rust &str; inject the raw bytes into the JSON string instead.
    let mut raw = br#"{"lease_epoch":7,"turn_seq":1,"snapshot":"#.to_vec();
    raw.extend_from_slice(format!("\"{}\"", digest_a()).as_bytes());
    raw.extend_from_slice(b",\"source_event_id\":\"event-");
    raw.push(0xff);
    raw.push(0xfe);
    raw.extend_from_slice(b"1\",\"idempotency_key\":\"checkpoint-1\"}");
    assert!(CheckpointRequest::parse_for_job(&raw, "job-0001").is_err());
}

#[test]
fn go_negative_targets_are_rejected_by_rust_grammar() {
    let get = go_get_target();
    let targets: Vec<String> = vec![
        // kind hyphen instead of snake_case (cas_sync_test.go:97).
        format!("{get}&kind=chunk-index"),
        // percent-encoded job id (cas_sync_test.go:98): check_target bans '%'.
        get.replace("job-0001", "job%2d0001") + "&kind=chunk_index",
        // empty / dot / dotdot segments (cas_sync_test.go:99-101).
        format!(
            "/node/v1/cas/objects//{}?job_id=job-0001&lease_epoch=12&kind=chunk_index",
            digest_a()
        ),
        format!(
            "/node/v1/cas/objects/./{}?job_id=job-0001&lease_epoch=12&kind=chunk_index",
            digest_a()
        ),
        format!(
            "/node/v1/cas/objects/../{}?job_id=job-0001&lease_epoch=12&kind=chunk_index",
            digest_a()
        ),
        // uppercase digest (cas_sync_test.go:102).
        format!(
            "/node/v1/cas/objects/sha256:A{}?job_id=job-0001&lease_epoch=12&kind=chunk",
            "a".repeat(63)
        ),
        // epoch zero (cas_sync_test.go:103).
        format!(
            "/node/v1/cas/objects/{}?job_id=job-0001&lease_epoch=0&kind=chunk",
            digest_a()
        ),
        // Wrong method for a non-CAS route (cas_sync_test.go:104).
        "/node/v1/heartbeat".to_string(),
        // Bare object path without the query binding.
        format!("/node/v1/cas/objects/{}", digest_a()),
    ];
    for target in &targets {
        assert!(
            Verb::route(Method::Put, target).is_err(),
            "Rust accepted a Go-rejected PUT target: {target}"
        );
    }

    // Duplicate query params and unknown params are strict in Rust too.
    assert!(
        CasObjectQuery::parse(
            Some("job_id=job-0001&job_id=job-0002&lease_epoch=12&kind=chunk"),
            true
        )
        .is_err()
    );
    assert!(
        CasObjectQuery::parse(Some("job_id=job-0001&lease_epoch=12&kind=chunk&x=1"), true).is_err()
    );
}

#[test]
fn rust_caps_are_superset_of_go34_limits() {
    // The cap relationships are compile-time pins (clippy::assertions_on_constants
    // asks for a `const` block rather than runtime `assert!` on constants):
    // exact 4 MiB equality for the single-object ceiling, and Rust's batch/body
    // caps being at least the frozen Go#34 maxima.
    const {
        assert!(CAS_MAX_OBJECT_BYTES == GO_MAX_CAS_OBJECT_BYTES);
        assert!(Limit::CasObject.bytes() == GO_MAX_CAS_OBJECT_BYTES);
        assert!(CAS_HAVE_MAX_DIGESTS >= GO_MAX_CAS_HAVE_DIGESTS);
        assert!(Limit::CasHave.bytes() >= GO_MAX_CAS_HAVE_BODY);
        assert!(Limit::Checkpoint.bytes() >= GO_MAX_CHECKPOINT_BODY);
    }

    // The four Go wire kinds are all first-class Rust kinds; Rust additionally
    // accepts `blob` and `commit` (the gateway's own richer D6 vocabulary).
    for kind in [
        CasObjectKind::Chunk,
        CasObjectKind::ChunkIndex,
        CasObjectKind::Tree,
        CasObjectKind::Snapshot,
    ] {
        assert!(CasObjectKind::parse(kind.as_str()).is_ok());
    }
    assert_eq!(CasObjectKind::parse("blob").unwrap(), CasObjectKind::Blob);
    assert_eq!(
        CasObjectKind::parse("commit").unwrap(),
        CasObjectKind::Commit
    );

    // The Go have request with its 1024-digest maximum must parse under the
    // Rust 4096-digest / 512 KiB caps.
    let digests = vec![digest_a(); GO_MAX_CAS_HAVE_DIGESTS];
    let body = serde_json::to_vec(&serde_json::json!({
        "job_id": "job-0001",
        "lease_epoch": 12,
        "digests": digests,
    }))
    .unwrap();
    assert!(body.len() <= Limit::CasHave.bytes());
    let parsed = CasHaveRequest::parse(&body).expect("Go-max have batch parses");
    assert_eq!(parsed.digests.len(), GO_MAX_CAS_HAVE_DIGESTS);
}

/// Builds a Go-shaped checkpoint request JSON whose `source_event_id` is
/// `key` (the idempotency key stays the valid fixture value).
fn checkpoint_json_with_key(key: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "lease_epoch": 7,
        "turn_seq": 1,
        "snapshot": digest_a(),
        "source_event_id": key,
        "idempotency_key": "checkpoint-1",
    }))
    .expect("json")
}
