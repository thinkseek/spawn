//! End-to-end integration tests for cross-host D6 CAS incremental sync and
//! durable workspace checkpoints against live PostgreSQL + gateway HTTP server.

#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_cas::{
    CHUNK_MAX, ChunkIndex, CommitActor, CommitIntent, CommitObject, CommitOrigin, CommitV2, Digest,
    ExtraGcRoots, GitOid, GitOidCache, NS_BLOB, NS_TREE, Snapshot, Store, Tree, TreeEntry,
    project_snapshot_oid, sha256_of,
};
use spawn_host::{
    CasMerkleStore, D6RefKind, D6StoreError, LedgerRef, LedgerSnapshot, RefLedger,
    reconcile_refs_journal,
};
use spawn_node_gateway::{Connector, Gateway, StagingLimits, http::Timeouts};
use spawn_node_proto::agent::{
    AGENT_JAIL, AGENT_RUNTIME, AGENT_RUNTIME_VERSION, Attendance, HERDR_VERSION, SANDBOX_LABEL,
    SANDBOX_POOL,
};
use spawn_node_proto::cas_batch::{
    CAS_BATCH_STATUS_FOUND, CAS_BATCH_STATUS_NOT_FOUND, CAS_BATCH_STATUS_TRUNCATED_RETRY,
    CasBatchPutEntry, CasBatchPutResponse as Scb1PutResponse, decode_batch_get_response,
    encode_batch_put,
};
use spawn_node_proto::cas_sync::{
    CasHaveResponse, CasObjectKind, CasObjectPutResponse, CheckpointResponse, cas_object_path,
    checkpoint_path,
};
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::recovery::{
    HostHealth, NodeCandidate, NodeEligibility, RemoteCheckpointState, RemoteRecoveryPlan,
    plan_recovery,
};
use spawn_node_proto::spec::NodeSpec;
use spawn_node_proto::{
    Method, NodeSigner, Refusal, SigningKey, codec, json as wire_json, response::RefusalBody,
};
use spawn_postgres::testing::{TestSchema, test_passfile};
use spawn_postgres::{
    ConnectOptions, NodeStatus, PostgresStore, RefKind, RemoteJobKind, RemoteJobSpec,
};

use common::{CoreHarness, Reply, Req, boot_id, node_id, now_ms, primary_key, signer, v};

fn stranger() -> NodeSigner {
    NodeSigner::new(SigningKey::from_seed(&[0x77; 32]).unwrap(), &boot_id()).unwrap()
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

struct Harness {
    inner: CoreHarness,
    gateway: Arc<Gateway>,
    clock: Arc<AtomicU64>,
    cas_dir: PathBuf,
}

impl std::ops::Deref for Harness {
    type Target = CoreHarness;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Harness {
    fn start(name: &str, connector: Connector) -> Self {
        Self::start_with_staging(name, connector, StagingLimits::default())
    }

    fn start_with_staging(name: &str, connector: Connector, staging: StagingLimits) -> Self {
        let (inner, gateway, clock) =
            CoreHarness::start_inner(name, connector, "", Timeouts::default(), 4, staging);
        let cas_dir = inner.root.join("cas");
        Self {
            inner,
            gateway,
            clock,
            cas_dir,
        }
    }

    fn set_clock(&self, ms: u64) {
        self.clock.store(ms, Ordering::SeqCst);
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

    fn put(&self, signer: &NodeSigner, target: &str, seq: u64, body: &[u8]) -> Reply {
        self.signed(
            signer,
            &Req {
                method: Method::Put,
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

struct Scratch(PathBuf);

/// Process-wide sequence making every scratch directory unique per call.
///
/// libtest runs this file's tests in parallel threads of one process, and
/// several tests route through `verify_chunked_download`, which opens the
/// shared name `"client2"`. The old pid-only path
/// (`gw-cas-<name>-<pid>`) was therefore the SAME directory for concurrent
/// callers: each `open_store` did `remove_dir_all` + `create_dir_all` and
/// every `Scratch` Drop removed the path, so one caller could wipe another's
/// store mid-helper (observed as `store idx: Io(NotFound)` from
/// `put_chunk_index` while the chunk loop had just succeeded). A per-call
/// suffix gives each helper its own tree that only its own Drop removes.
static SCRATCH_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

impl Scratch {
    fn open_store(name: &str) -> (Self, Store) {
        let seq = SCRATCH_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("gw-cas-{name}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp cas dir");
        let store = Store::open(dir.clone()).expect("open temp cas store");
        (Self(dir), store)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct BuiltSnapshot {
    tree_bytes: Vec<u8>,
    tree_digest: Digest,
    snap_bytes: Vec<u8>,
    snap_digest: Digest,
}

struct NodeClient<'a> {
    h: &'a Harness,
    signer: &'a NodeSigner,
    job_id: &'a str,
    epoch: u64,
    seq: u64,
}

impl NodeClient<'_> {
    fn put_object(&mut self, digest: &Digest, kind: CasObjectKind, bytes: &[u8]) -> Reply {
        let target = cas_object_path(&digest.to_string(), self.job_id, self.epoch, kind);
        let s = self.seq;
        self.seq += 1;
        self.h.put(self.signer, &target, s, bytes)
    }

    /// Strict Go-parity GET: `/node/v1/cas/objects/<digest>?job_id=…&lease_epoch=…`
    /// with exactly those two query parameters and no `kind`. The gateway
    /// serves a verified whole object or the raw chunk-index bytes. A 200 is
    /// unsigned `application/octet-stream`; error answers are signed JSON.
    fn get_object(&mut self, digest: &Digest) -> Reply {
        let target = format!(
            "/node/v1/cas/objects/{digest}?job_id={}&lease_epoch={}",
            self.job_id, self.epoch
        );
        let s = self.seq;
        self.seq += 1;
        self.h.get(self.signer, &target, s, &[])
    }

    fn post_have(&mut self, digests: &[String]) -> CasHaveResponse {
        let body = wire_json::to_vec(&json!({
            "job_id": self.job_id,
            "lease_epoch": self.epoch,
            "digests": digests
        }));
        let s = self.seq;
        self.seq += 1;
        let reply = self.h.post(self.signer, "/node/v1/cas/have", s, &body);
        assert_eq!(reply.status, 200, "have failed: {}", reply.json());
        reply.verify(&self.signer.node_id, &self.signer.boot_id, s);
        CasHaveResponse::parse(&reply.body).expect("parse CasHaveResponse")
    }

    fn post_checkpoint(&mut self, body: &Value) -> (u64, Reply) {
        let s = self.seq;
        self.seq += 1;
        let reply = self.h.post(
            self.signer,
            &checkpoint_path(self.job_id),
            s,
            &wire_json::to_vec(body),
        );
        (s, reply)
    }

    /// PUT with an explicit signing timestamp (the controlled-clock TTL
    /// regression signs every request at the harness's fixed clock).
    fn put_object_at(
        &mut self,
        digest: &Digest,
        kind: CasObjectKind,
        bytes: &[u8],
        ts_ms: u64,
    ) -> Reply {
        let target = cas_object_path(&digest.to_string(), self.job_id, self.epoch, kind);
        let s = self.seq;
        self.seq += 1;
        self.h.signed(
            self.signer,
            &common::Req {
                method: Method::Put,
                target: &target,
                seq: s,
                ts_ms,
                signed_body: bytes,
                body: Some(bytes),
            },
            &[],
        )
    }

    /// Checkpoint POST with an explicit signing timestamp.
    fn post_checkpoint_at(&mut self, body: &Value, ts_ms: u64) -> (u64, Reply) {
        let raw = wire_json::to_vec(body);
        let target = checkpoint_path(self.job_id);
        let s = self.seq;
        self.seq += 1;
        let reply = self.h.signed(
            self.signer,
            &common::Req {
                method: Method::Post,
                target: &target,
                seq: s,
                ts_ms,
                signed_body: &raw,
                body: Some(&raw),
            },
            &[],
        );
        (s, reply)
    }
}

/// Constructs a [`NodeClient`] from its borrowed harness/signer/job and the
/// current lease epoch / signing sequence (replaces the repeated literals).
fn node_client<'a>(
    h: &'a Harness,
    signer: &'a NodeSigner,
    job_id: &'a str,
    epoch: u64,
    seq: u64,
) -> NodeClient<'a> {
    NodeClient {
        h,
        signer,
        job_id,
        epoch,
        seq,
    }
}

/// Common checkpoint POST body; `extra` merges scenario keys
/// (`parent_snapshot`, `delta_bytes`, `reason`, ...) onto the five core fields.
fn checkpoint_json(
    epoch: u64,
    turn_seq: u64,
    snapshot: impl AsRef<str>,
    source_event_id: impl AsRef<str>,
    idempotency_key: impl AsRef<str>,
    extra: &Value,
) -> Value {
    let (snapshot, source_event_id, idempotency_key) = (
        snapshot.as_ref(),
        source_event_id.as_ref(),
        idempotency_key.as_ref(),
    );
    let mut body = json!({
        "lease_epoch": epoch,
        "turn_seq": turn_seq,
        "snapshot": snapshot,
        "source_event_id": source_event_id,
        "idempotency_key": idempotency_key,
    });
    if let (Some(obj), Some(add)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in add {
            obj.insert(key.clone(), value.clone());
        }
    }
    body
}

/// Durable checkpoint rows for one job (exact SQL behind the E2E counts).
fn count_checkpoint_rows(admin: &mut Client, job_id: &str) -> i64 {
    admin
        .query_one(
            "select count(*) from spawn_remote_checkpoints where job_id = $1",
            &[&job_id],
        )
        .unwrap()
        .get(0)
}

/// Total durable checkpoint rows across every job.
fn count_all_checkpoint_rows(admin: &mut Client) -> i64 {
    admin
        .query_one("select count(*) from spawn_remote_checkpoints", &[])
        .unwrap()
        .get(0)
}

/// Flips the first byte of a gateway CAS object (asserting its length matches
/// `expected_len`) and restores mode 0444, matching the physical-corruption
/// repair scenarios.
fn flip_first_byte_readonly(path: &std::path::Path, expected_len: u64) {
    let mut perms = std::fs::metadata(path).expect("object meta").permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(path, perms).expect("chmod object rw");
    let mut bad = std::fs::read(path).expect("read object");
    assert_eq!(bad.len() as u64, expected_len, "corrupt target length");
    bad[0] ^= 0xFF;
    std::fs::write(path, &bad).expect("write flipped object");
    let mut perms = std::fs::metadata(path).expect("object meta").permissions();
    perms.set_mode(0o444);
    std::fs::set_permissions(path, perms).expect("restore object 0444");
}

/// Boots the canonical golden fixture node: schema + gateway, the shared
/// deterministic signer enrolled with the runtime-2 spec and boot beat, then
/// one granted runtime-2 agent job. Returns
/// `(schema, owner, harness, signer, spec_sha, lease_epoch, next_seq=3)`
/// (enroll consumes seq 0, boot beat 1, grant beat 2).
fn boot_golden(
    case: &str,
    node_name: &str,
    job_id: &str,
) -> (
    TestSchema,
    PostgresStore,
    Harness,
    NodeSigner,
    String,
    u64,
    u64,
) {
    let (schema, owner, h) = setup(case);
    let node = signer();
    let (spec_sha, mut seq) =
        enroll_and_beat_agent(&owner, &h, &node, &v("node_pubkey_b64u"), node_name);
    let epoch = grant_agent_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);
    (schema, owner, h, node, spec_sha, epoch, seq)
}

/// [`boot_golden`] with lowered CAS staging caps/TTL.
fn boot_golden_staging(
    case: &str,
    staging: StagingLimits,
    node_name: &str,
    job_id: &str,
) -> (
    TestSchema,
    PostgresStore,
    Harness,
    NodeSigner,
    String,
    u64,
    u64,
) {
    let (schema, owner, h) = setup_with_staging(case, staging);
    let node = signer();
    let (spec_sha, mut seq) =
        enroll_and_beat_agent(&owner, &h, &node, &v("node_pubkey_b64u"), node_name);
    let epoch = grant_agent_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);
    (schema, owner, h, node, spec_sha, epoch, seq)
}

/// Brings up one R2-family node on an already-started harness: deterministic
/// signer from `seed`, then `enroll_r2_node` (enroll wire seq 0 plus the
/// enrollment boot beat seq 1), then the grant beat at seq 2 through
/// `grant_agent_job` or `grant_r2_job_with_spec_extra` (which merges `extra`
/// into the spec JSON). The returned `seq` is the next wire sequence (3) for
/// the [`NodeClient`]. Used by the R5 poison fixture and the secondary nodes
/// of the multi-node authz / escalation / fence scenarios.
fn boot_r2_on(
    owner: &PostgresStore,
    h: &Harness,
    seed: &[u8; 32],
    name: &str,
    token_seed: [u8; 32],
    job_id: &str,
    extra: Option<&Value>,
) -> (NodeSigner, u64, u64) {
    let signer = r2_node_signer(seed);
    let spec_sha = enroll_r2_node(owner, h, &signer, name, token_seed);
    let mut seq = 2u64;
    let epoch = match extra {
        Some(extra) => {
            grant_r2_job_with_spec_extra(owner, h, &signer, &spec_sha, &mut seq, job_id, extra)
        }
        None => grant_agent_job(owner, h, &signer, &spec_sha, &mut seq, job_id),
    };
    (signer, epoch, seq)
}

/// Relaxes the gateway API/artifact pacing caps to `u32::MAX` for the
/// high-object-count workloads (the 128/129-edge depth chains and the R4/R5/R6
/// graph suites). Pacing itself stays covered by the limits unit tests and the
/// default-rate 429 E2E tests, which keep their own default-rate harnesses.
fn set_rates_max(h: &Harness) {
    h.gateway.set_rates(spawn_node_gateway::limits::Rates {
        api: u32::MAX,
        artifact: u32::MAX,
    });
}

/// [`setup`] followed by [`set_rates_max`] for suites that publish hundreds
/// of objects inside one pacing window.
fn setup_max_rates(case: &str) -> (TestSchema, PostgresStore, Harness) {
    let (schema, owner, h) = setup(case);
    set_rates_max(&h);
    (schema, owner, h)
}

/// Boots the canonical golden fixture signer on an already-started harness:
/// enroll (wire seq 0), boot beat (seq 1) and one granted agent-job beat
/// (seq 2). Returns `(signer, lease_epoch, next_seq = 3)`; the golden signer
/// ids are exactly the `common::node_id()` / `common::boot_id()` constants.
fn boot_golden_on(
    owner: &PostgresStore,
    h: &Harness,
    node_name: &str,
    job_id: &str,
) -> (NodeSigner, u64, u64) {
    let node = signer();
    let (spec_sha, mut seq) =
        enroll_and_beat_agent(owner, h, &node, &v("node_pubkey_b64u"), node_name);
    let epoch = grant_agent_job(owner, h, &node, &spec_sha, &mut seq, job_id);
    (node, epoch, seq)
}

/// Enrolls one distinct-seed R2 node on a running harness: deterministic
/// signer from `seed`, enroll wire seq 0 and the enrollment boot beat seq 1.
/// Returns `(signer, spec_sha)`; callers run the seq-2 grant or a seq-2
/// fenced probe and construct the [`NodeClient`].
fn enroll_r2_boot(
    owner: &PostgresStore,
    h: &Harness,
    seed: &[u8; 32],
    name: &str,
    token_seed: [u8; 32],
) -> (NodeSigner, String) {
    let signer = r2_node_signer(seed);
    let spec_sha = enroll_r2_node(owner, h, &signer, name, token_seed);
    (signer, spec_sha)
}

/// Enrolls a distinct-seed R2 node and grants `job_id` with the standard
/// runtime-2 spec: enrollment wire seq 0, boot beat seq 1 and the grant beat
/// seq 2. Returns `(signer, lease_epoch, next_seq = 3)`.
fn boot_r2_granted(
    owner: &PostgresStore,
    h: &Harness,
    seed: &[u8; 32],
    name: &str,
    token_seed: [u8; 32],
    job_id: &str,
) -> (NodeSigner, u64, u64) {
    let (signer, spec_sha) = enroll_r2_boot(owner, h, seed, name, token_seed);
    let mut seq = 2u64;
    let epoch = grant_agent_job(owner, h, &signer, &spec_sha, &mut seq, job_id);
    (signer, epoch, seq)
}

/// [`boot_r2_granted`] for a grant whose spec carries an extra JSON object
/// (for example `recovered_from_job_id` on the C recovery node).
fn boot_r2_granted_extra(
    owner: &PostgresStore,
    h: &Harness,
    seed: &[u8; 32],
    name: &str,
    token_seed: [u8; 32],
    job_id: &str,
    extra: &Value,
) -> (NodeSigner, u64, u64) {
    let (signer, spec_sha) = enroll_r2_boot(owner, h, seed, name, token_seed);
    let mut seq = 2u64;
    let epoch = grant_r2_job_with_spec_extra(owner, h, &signer, &spec_sha, &mut seq, job_id, extra);
    (signer, epoch, seq)
}

/// Scalar text SQL lookup through the admin connection (first column of the
/// first row); the ledger/canon assertions all select text columns.
fn query_string(
    admin: &mut Client,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> String {
    admin.query_one(sql, params).unwrap().get(0)
}

/// Builds the shared runtime-2 heartbeat body. The capacity and tmpfs blocks
/// are identical across the enroll boot beat (`edge = "boot"`) and every
/// grant/regrant timer beat (`edge = "timer"`); only the spec sha and edge
/// label vary. Serializing the same `json!` value keeps the signed wire bytes
/// identical to the inline literals.
fn agent_beat_body(spec_sha: &str, edge: &str) -> Vec<u8> {
    wire_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "state": "idle",
        "spec_sha256": spec_sha,
        "capacities": {
            SANDBOX_POOL: {"free": 4, "total": 4},
            "agent_claude": {"free": 2, "total": 2}
        },
        "tmpfs_budget_mb": {"free": 65_536, "total": 65_536},
        "edge": edge
    }))
}

/// Asserts a signed refusal against the client's own signer with the same
/// full strength as [`Reply::assert_refused`] (status + wire error + response
/// signature + echoed server time), so it works for both the golden fixture
/// signer and distinct-seed R2 nodes.
fn assert_client_refused(reply: &Reply, signer: &NodeSigner, refusal: Refusal, seq: u64) {
    assert_eq!(
        (
            reply.status,
            reply.json()["error"].as_str().unwrap_or_default()
        ),
        (refusal.status(), refusal.error()),
        "{:?}",
        String::from_utf8_lossy(&reply.body)
    );
    let time = reply.verify(&signer.node_id, &signer.boot_id, seq);
    let body: RefusalBody = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body.server_time_ms, time);
}

/// PUTs `body` as a Blob at its content digest, asserts a signature-verified
/// 200 with `label` in the failure message, and returns the digest.
fn put_blob_ok(client: &mut NodeClient<'_>, body: &[u8], label: &str) -> Digest {
    let digest = sha256_of(body);
    let seq = client.seq;
    let reply = client.put_object(&digest, CasObjectKind::Blob, body);
    assert_eq!(reply.status, 200, "{label}: {}", reply.json());
    reply.verify(&client.signer.node_id, &client.signer.boot_id, seq);
    digest
}

/// [`put_blob_ok`] plus the first-write `stored` witness used by the arms
/// whose pristine inline block parsed the ack with `.unwrap()` (no
/// `.expect(...)` text): the exact
/// `assert!(CasObjectPutResponse::parse(&reply.body).unwrap().stored)`
/// expression is carried here verbatim. The status failure message is the
/// same `"{label}: {}"` composition with `reply.json()` as [`put_blob_ok`].
fn put_blob_ok_stored(client: &mut NodeClient<'_>, body: &[u8], label: &str) -> Digest {
    let digest = sha256_of(body);
    let seq = client.seq;
    let reply = client.put_object(&digest, CasObjectKind::Blob, body);
    assert_eq!(reply.status, 200, "{label}: {}", reply.json());
    reply.verify(&client.signer.node_id, &client.signer.boot_id, seq);
    assert!(CasObjectPutResponse::parse(&reply.body).unwrap().stored);
    digest
}

/// Like [`put_blob_ok`], but also parses and returns the typed PUT ack so the
/// caller can assert `stored` semantics (first write / repair / dedup-hit
/// arms). The failure message composes the pristine `<label>: {}` format
/// with the same `reply.json()` argument; `parse_expect` is the exact
/// pristine `.expect(...)` text.
fn put_blob_ok_ack(
    client: &mut NodeClient<'_>,
    body: &[u8],
    label: &str,
    parse_expect: &str,
) -> (Digest, CasObjectPutResponse) {
    let digest = sha256_of(body);
    let seq = client.seq;
    let reply = client.put_object(&digest, CasObjectKind::Blob, body);
    assert_eq!(reply.status, 200, "{label}: {}", reply.json());
    reply.verify(&client.signer.node_id, &client.signer.boot_id, seq);
    let ack = CasObjectPutResponse::parse(&reply.body).expect(parse_expect);
    (digest, ack)
}

/// PUTs `body` as a Blob and asserts the signed refusal `refusal` verified
/// against the client's own signer (golden or distinct-seed R2).
fn put_blob_refused(client: &mut NodeClient<'_>, body: &[u8], refusal: Refusal) -> Digest {
    let digest = sha256_of(body);
    let seq = client.seq;
    let reply = client.put_object(&digest, CasObjectKind::Blob, body);
    assert_client_refused(&reply, client.signer, refusal, seq);
    digest
}

/// Posts a checkpoint body, asserts the signed 200 with `label` in the
/// failure message, verifies against the client's own signer and parses the
/// typed ack.
fn post_checkpoint_ok(
    client: &mut NodeClient<'_>,
    body: &Value,
    label: &str,
    parse_expect: &str,
) -> CheckpointResponse {
    let (seq, reply) = client.post_checkpoint(body);
    assert_eq!(reply.status, 200, "{label}: {}", reply.json());
    reply.verify(&client.signer.node_id, &client.signer.boot_id, seq);
    serde_json::from_slice(&reply.body).expect(parse_expect)
}

/// Kind-less GET witness: expects 200 and the exact response bytes. A 200 GET
/// is unsigned `application/octet-stream`, so there is no signature check.
fn assert_get_bytes_ok(client: &mut NodeClient<'_>, digest: &Digest, expected: &[u8], label: &str) {
    let got = client.get_object(digest);
    assert_eq!(
        got.status,
        200,
        "{label}: {}",
        String::from_utf8_lossy(&got.body)
    );
    assert_eq!(got.body.as_slice(), expected);
}

/// Publishes a built one-file closure's Tree and Snapshot objects through the
/// authenticated client: each PUT gets a signed 200 assertion whose failure
/// message is `<label> tree PUT: {}` / `<label> snap PUT: {}` (the label is
/// the arm/node prefix from the pristine inline blocks), and each response is
/// signature-verified at the seq captured before that PUT. The Blob is
/// published separately or by [`publish_single_file_closure`].
fn put_tree_snapshot_pair(client: &mut NodeClient<'_>, built: &BuiltSnapshot, label: &str) {
    let tree_seq = client.seq;
    let tree_reply = client.put_object(&built.tree_digest, CasObjectKind::Tree, &built.tree_bytes);
    assert_eq!(
        tree_reply.status,
        200,
        "{label} tree PUT: {}",
        tree_reply.json()
    );
    tree_reply.verify(&client.signer.node_id, &client.signer.boot_id, tree_seq);

    let snap_seq = client.seq;
    let snap_reply = client.put_object(
        &built.snap_digest,
        CasObjectKind::Snapshot,
        &built.snap_bytes,
    );
    assert_eq!(
        snap_reply.status,
        200,
        "{label} snap PUT: {}",
        snap_reply.json()
    );
    snap_reply.verify(&client.signer.node_id, &client.signer.boot_id, snap_seq);
}

/// Shared cross-job denial witness: `have` reports every requested digest
/// missing with an empty `have`, and a kind-less GET of the secret through
/// the attacker's lease is a signed 404 `not_found` verified as that
/// attacker. `label` names the attacker node in the assertion messages.
fn assert_cross_job_denied(
    client: &mut NodeClient<'_>,
    digests: &[String],
    secret: &Digest,
    label: &str,
) {
    let have = client.post_have(digests);
    assert!(
        have.have.is_empty(),
        "{label} must not see any A digest: {:?}",
        have.have
    );
    assert_eq!(have.missing.len(), digests.len());

    let get_seq = client.seq;
    let got = client.get_object(secret);
    assert_eq!(
        got.status,
        404,
        "{label} GET A secret must be 404: {}",
        String::from_utf8_lossy(&got.body)
    );
    assert_eq!(got.json()["error"], "not_found");
    got.verify(&client.signer.node_id, &client.signer.boot_id, get_seq);
}

/// Builds a one-file V1 snapshot closure in `local` and returns the built
/// envelopes plus the exact publish plan `(blob, tree, snapshot)`. The commit
/// message is hashed into the snapshot digest, so callers pass the exact
/// original message string.
fn build_single_file_plan(
    local: &Store,
    file_name: &[u8],
    payload: &[u8],
    commit_msg: &str,
) -> (BuiltSnapshot, Vec<PublishObject>) {
    let blob_digest = sha256_of(payload);
    let built = build_snapshot(
        local,
        vec![TreeEntry::file(
            file_name.to_vec(),
            &blob_digest,
            payload.len() as u64,
        )],
        commit_msg,
    );
    let plan = vec![
        (blob_digest, CasObjectKind::Blob, payload.to_vec()),
        (
            built.tree_digest.clone(),
            CasObjectKind::Tree,
            built.tree_bytes.clone(),
        ),
        (
            built.snap_digest.clone(),
            CasObjectKind::Snapshot,
            built.snap_bytes.clone(),
        ),
    ];
    (built, plan)
}

/// Builds and publishes a one-file closure through `client`, verifying every
/// PUT against the client's own signer (golden and distinct-seed R2 clients
/// alike). Returns the built snapshot for the checkpoint/SQL assertions.
fn publish_single_file_closure(
    client: &mut NodeClient<'_>,
    local: &Store,
    file_name: &[u8],
    payload: &[u8],
    commit_msg: &str,
) -> BuiltSnapshot {
    let (built, plan) = build_single_file_plan(local, file_name, payload, commit_msg);
    publish_r4_plan(client, &plan);
    built
}

fn schema_url(schema: &TestSchema) -> String {
    let base = schema.url();
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}options=-csearch_path%3D{}", schema.name())
}

fn setup(case: &str) -> (TestSchema, PostgresStore, Harness) {
    let schema = TestSchema::new(case);
    let owner = schema.store();
    let gw_url =
        spawn_postgres::role_url_with_passfile(&schema_url(&schema), "spawn_node_gateway", None)
            .expect("gateway url");
    let passfile = test_passfile();
    let gateway_connector = Arc::new(move || {
        PostgresStore::connect_with_options(
            &gw_url,
            &ConnectOptions {
                passfile: passfile.clone(),
                statement_timeout: None,
            },
        )
        .map_err(|error| error.to_string())
    });
    let harness = Harness::start(case, gateway_connector);
    (schema, owner, harness)
}

/// Like [`setup`], but injects lowered CAS staging caps/TTL into the gateway.
fn setup_with_staging(case: &str, staging: StagingLimits) -> (TestSchema, PostgresStore, Harness) {
    let schema = TestSchema::new(case);
    let owner = schema.store();
    let gw_url =
        spawn_postgres::role_url_with_passfile(&schema_url(&schema), "spawn_node_gateway", None)
            .expect("gateway url");
    let passfile = test_passfile();
    let gateway_connector = Arc::new(move || {
        PostgresStore::connect_with_options(
            &gw_url,
            &ConnectOptions {
                passfile: passfile.clone(),
                statement_timeout: None,
            },
        )
        .map_err(|error| error.to_string())
    });
    let harness = Harness::start_with_staging(case, gateway_connector, staging);
    (schema, owner, harness)
}

/// Recursively counts regular files under a directory (missing dir => 0).
fn count_files(dir: &std::path::Path) -> usize {
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                count += count_files(&path);
            } else if path.is_file() {
                count += 1;
            }
        }
    }
    count
}

/// Drives a leased job through the two sweep beats that fence its epoch:
/// beat 1 moves `leased` -> `result_pending` (fenced count 0), beat 2 after
/// the grace window expires calls `spawn_node_fence` (fenced count 1), which
/// bumps `lease_epoch` and requeues the job for a fresh grant.
fn fence_job_twice(schema: &TestSchema, owner: &PostgresStore, job_id: &str) {
    let mut admin = admin_client(schema);
    admin
        .batch_execute(&format!(
            "update spawn_remote_jobs \
                set lease_expires_ms = spawn_now_ms() - 1000, \
                    grace_until_ms = spawn_now_ms() - 1000 \
              where job_id = '{job_id}'"
        ))
        .unwrap();
    assert_eq!(owner.node_sweep().unwrap().fenced, 0);
    admin
        .batch_execute(&format!(
            "update spawn_remote_jobs \
                set grace_until_ms = spawn_now_ms() - 1000 \
              where job_id = '{job_id}'"
        ))
        .unwrap();
    assert_eq!(owner.node_sweep().unwrap().fenced, 1);
}

/// Sends one timer heartbeat at an explicit seq to re-grant a requeued job
/// after [`fence_job_twice`], returning the new lease epoch.
fn regrant_agent_job(
    h: &Harness,
    signer: &NodeSigner,
    spec_sha: &str,
    seq: u64,
    job_id: &str,
) -> u64 {
    let beat_bytes = agent_beat_body(spec_sha, "timer");
    let reply = h.post(signer, "/node/v1/heartbeat", seq, &beat_bytes);
    assert_eq!(reply.status, 200, "regrant beat: {}", reply.json());
    reply.verify(&signer.node_id, &signer.boot_id, seq);
    let ack = Ack::parse(&reply.body).expect("parse regrant ack");
    assert_eq!(
        ack.grants.len(),
        1,
        "expected one regrant: {}",
        reply.json()
    );
    let (_, grant) = ack.grants[0]
        .open(&primary_key().public_key(), &signer.node_id, now_ms())
        .expect("open regrant grant");
    assert_eq!(grant.job_id, job_id);
    grant.lease_epoch
}

fn admin_client(schema: &TestSchema) -> Client {
    let mut client = Client::connect(schema.url(), NoTls).expect("admin pg");
    client
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .expect("search_path");
    client
}

fn enroll_token() -> EnrollToken {
    EnrollToken::new([0x44; 32], &primary_key().public_key())
}

fn agent_spec_json(name: &str) -> Value {
    json!({
        "v": 1,
        "name": name,
        "cell_id": "c0",
        "labels": ["linux", "x86_64", SANDBOX_LABEL],
        "resources_total": {"cores": 64, "mem_mb": 262_144, "disk_mb": 1_048_576},
        "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 2},
        "tmpfs_budget_mb": 65_536,
        "holds": {},
        // Current-main placement (`spawn_node_admits`, mirrored by
        // `spawn_core::node_proto::agent::eligible`) grants an unattended
        // runtime-2 agent job only to a node reporting spawn-hc,
        // `agent-runtime: "2"` and a non-empty jail, plus the
        // `sandbox:namespace` label. The replayed #399 fixture reported only
        // spawn-hc, so the beat answered with an empty grant list.
        "versions": {
            HERDR_VERSION: "0.4.1",
            AGENT_RUNTIME: AGENT_RUNTIME_VERSION,
            AGENT_JAIL: "bwrap 0.9.0"
        }
    })
}

fn enroll_and_beat_agent(
    owner: &PostgresStore,
    h: &Harness,
    signer: &NodeSigner,
    pub_b64u: &str,
    name: &str,
) -> (String, u64) {
    let tok = enroll_token();
    let tok_sha = codec::sha256(tok.as_str().as_bytes());
    owner
        .node_enroll_token(name, None, &tok_sha, 600_000)
        .expect("enroll token");
    let spec_bytes = wire_json::to_vec(&agent_spec_json(name));
    let spec_sha = codec::sha256_hex(&spec_bytes);
    let mut enroll_body = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{pub_b64u}\",\"spec\":",
        tok.as_str()
    )
    .into_bytes();
    enroll_body.extend_from_slice(&spec_bytes);
    enroll_body.push(b'}');
    let enr = h.post(signer, "/node/v1/enroll", 0, &enroll_body);
    assert_eq!(enr.status, 200, "enroll {}: {}", name, enr.json());

    let beat_bytes = agent_beat_body(&spec_sha, "boot");
    let beat_reply = h.post(signer, "/node/v1/heartbeat", 1, &beat_bytes);
    assert_eq!(beat_reply.status, 200, "{}", beat_reply.json());
    (spec_sha, 2)
}

/// A syntactically valid runtime-2 workspace base: 40 lowercase hex chars,
/// matching `spawn_remote_agent_job_problem`'s `workspace.base` contract on
/// current main (the replayed #399 fixture still spoke the older terminal
/// spelling and omitted the required workspace/tier charges).
const RUNTIME2_BASE: &str = "0123456789abcdef0123456789abcdef01234567";

fn grant_agent_job(
    owner: &PostgresStore,
    h: &Harness,
    signer: &NodeSigner,
    spec_sha: &str,
    seq: &mut u64,
    job_id: &str,
) -> u64 {
    let spec = RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({
            "timeout_s": 3600,
            "attendance": "unattended",
            "inputs": {
                "engine": "claude",
                // Runtime 2 ties the terminal's usage to the job: the terminal
                // id must be exactly the job id (schema validator).
                "terminal": job_id,
                "workspace": {"repo": "spawn", "base": RUNTIME2_BASE},
                "prompt_mode": "oneshot",
                "initial_prompt": "run test task",
                "model": "claude-opus-5-5",
                "turn_timeout_s": 900
            },
            "env": {"LANG": "C.UTF-8"},
            "requires": {}
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            (SANDBOX_POOL.to_string(), 1),
            ("agent_claude".to_string(), 1),
            // An unattended `oneshot` runtime-2 job must charge one tier;
            // 32 GiB of L0 mirrors the canonical `agent_job` fixture and is
            // covered by the beat's 64 GiB tmpfs budget.
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some(RUNTIME2_BASE.to_string()),
        attended_on: None,
        max_attempts: Some(2),
        queue_wait_ms: Some(60_000),
        required_labels: Vec::new(),
    };
    owner.remote_job_enqueue(&spec).expect("enqueue agent");

    let beat_bytes = agent_beat_body(spec_sha, "timer");
    let s = *seq;
    *seq += 1;
    let reply = h.post(signer, "/node/v1/heartbeat", s, &beat_bytes);
    assert_eq!(reply.status, 200, "{}", reply.json());
    reply.verify(&signer.node_id, &signer.boot_id, s);
    let ack = Ack::parse(&reply.body).expect("parse beat ack");
    assert_eq!(ack.grants.len(), 1, "expected 1 grant: {}", reply.json());
    let (_, grant) = ack.grants[0]
        .open(&primary_key().public_key(), &signer.node_id, now_ms())
        .expect("open signed grant");
    grant.lease_epoch
}

fn deterministic_large_blob(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i.wrapping_mul(29).wrapping_add(13)) % 251).expect("byte"))
        .collect()
}

fn build_snapshot(local: &Store, entries: Vec<TreeEntry>, msg: &str) -> BuiltSnapshot {
    let tree = Tree::from_entries(entries).expect("tree");
    let tree_bytes = tree.encode().expect("encode tree");
    let tree_digest = local.put_tree(&tree).expect("put tree");
    let snap = Snapshot {
        tree: tree_digest.clone(),
        parents: Vec::new(),
        commit_body: format!("author Test <t@example.com> 1700000000 +0000\n\n{msg}\n")
            .into_bytes(),
    };
    let snap_bytes = snap.encode().expect("encode snap");
    let snap_digest = local.put_merkle_snapshot(&snap).expect("put snap");
    BuiltSnapshot {
        tree_bytes,
        tree_digest,
        snap_bytes,
        snap_digest,
    }
}

fn upload_and_verify_chunked_blob(client: &mut NodeClient<'_>, local: &Store) -> (Digest, u64) {
    let large_payload = deterministic_large_blob(4_718_592);
    let stored = local
        .put_blob(NS_BLOB, &mut large_payload.as_slice())
        .expect("local put_blob");
    assert!(stored.chunked);
    let idx: ChunkIndex = local.read_chunk_index(&stored.digest).expect("chunk idx");
    let raw_idx = local
        .read_chunk_index_bytes(&stored.digest)
        .expect("raw chunk idx");

    for chunk in &idx.chunks {
        let cbytes = local.read(&chunk.id).expect("read chunk");
        let put_c = client.put_object(&chunk.id, CasObjectKind::Chunk, &cbytes);
        assert_eq!(put_c.status, 200, "{}", put_c.json());
        put_c.verify(&node_id(), &boot_id(), client.seq - 1);
        assert!(CasObjectPutResponse::parse(&put_c.body).unwrap().stored);
    }

    let put_idx = client.put_object(&stored.digest, CasObjectKind::ChunkIndex, &raw_idx);
    assert_eq!(put_idx.status, 200, "{}", put_idx.json());
    assert!(CasObjectPutResponse::parse(&put_idx.body).unwrap().stored);

    let put_dup = client.put_object(&stored.digest, CasObjectKind::ChunkIndex, &raw_idx);
    assert_eq!(put_dup.status, 200);
    assert!(!CasObjectPutResponse::parse(&put_dup.body).unwrap().stored);

    let have = client.post_have(&[stored.digest.to_string()]);
    assert_eq!(have.have, vec![stored.digest.to_string()]);
    assert!(have.missing.is_empty());

    verify_chunked_download(client, &stored.digest, &raw_idx, &large_payload);
    (stored.digest, stored.size)
}

fn verify_chunked_download(
    client: &mut NodeClient<'_>,
    file_digest: &Digest,
    raw_idx: &[u8],
    expected: &[u8],
) {
    let (_dst_scratch, dst_store) = Scratch::open_store("client2");
    // The kind-less GET for a chunked logical file falls back to the stored
    // `spawn-chunks-v1` index bytes (strict GET parity with the Go client).
    let get_idx = client.get_object(file_digest);
    assert_eq!(
        get_idx.status,
        200,
        "kind-less index GET: {}",
        String::from_utf8_lossy(&get_idx.body)
    );
    assert_eq!(get_idx.body, raw_idx);

    let decoded_idx = ChunkIndex::decode(&get_idx.body).expect("decode idx");
    for chunk in &decoded_idx.chunks {
        // Chunks are plain objects; the same kind-less route serves them.
        let g = client.get_object(&chunk.id);
        assert_eq!(
            g.status,
            200,
            "kind-less chunk GET: {}",
            String::from_utf8_lossy(&g.body)
        );
        dst_store.put_bytes(NS_BLOB, &g.body).expect("store chunk");
    }
    dst_store
        .put_chunk_index(NS_BLOB, &decoded_idx)
        .expect("store idx");
    assert_eq!(dst_store.read_blob(file_digest).unwrap(), expected);
}

fn verify_incomplete_closure_rejected(
    schema: &TestSchema,
    client: &mut NodeClient<'_>,
    local: &Store,
    missing_digest: &Digest,
) {
    let built = build_snapshot(
        local,
        vec![TreeEntry::file(b"missing.txt".to_vec(), missing_digest, 14)],
        "incomplete",
    );
    assert_eq!(
        client
            .put_object(&built.tree_digest, CasObjectKind::Tree, &built.tree_bytes)
            .status,
        200
    );
    assert_eq!(
        client
            .put_object(
                &built.snap_digest,
                CasObjectKind::Snapshot,
                &built.snap_bytes
            )
            .status,
        200
    );
    let (seq_used, bad) = client.post_checkpoint(&checkpoint_json(
        client.epoch,
        1,
        built.snap_digest.to_string(),
        "evt-bad",
        "ckpt-incomplete",
        &json!({}),
    ));
    bad.assert_refused(Refusal::BadRequest, seq_used);

    let mut admin = admin_client(schema);
    let rows = count_all_checkpoint_rows(&mut admin);
    assert_eq!(rows, 0);
}

fn verify_valid_checkpoint_and_retry(
    client: &mut NodeClient<'_>,
    local: &Store,
    large_digest: &Digest,
    large_size: u64,
) -> Digest {
    let new_blob = b"brand-new-file";
    let new_digest = sha256_of(new_blob);
    assert_eq!(
        client
            .put_object(&new_digest, CasObjectKind::Blob, new_blob)
            .status,
        200
    );
    let built = build_snapshot(
        local,
        vec![
            TreeEntry::file(b"brand.txt".to_vec(), &new_digest, 14),
            TreeEntry::file(b"weights.bin".to_vec(), large_digest, large_size),
        ],
        "ok",
    );
    assert_eq!(
        client
            .put_object(&built.tree_digest, CasObjectKind::Tree, &built.tree_bytes)
            .status,
        200
    );
    assert_eq!(
        client
            .put_object(
                &built.snap_digest,
                CasObjectKind::Snapshot,
                &built.snap_bytes
            )
            .status,
        200
    );

    let req = checkpoint_json(
        client.epoch,
        1,
        built.snap_digest.to_string(),
        "evt-001",
        "idem-001",
        &json!({}),
    );
    let (seq1, ok) = client.post_checkpoint(&req);
    assert_eq!(ok.status, 200, "{}", ok.json());
    ok.verify(&node_id(), &boot_id(), seq1);
    let resp: CheckpointResponse = serde_json::from_slice(&ok.body).unwrap();
    assert!(!resp.dedup);
    assert_eq!(resp.tree_digest, built.tree_digest.to_string());

    let (seq2, retry) = client.post_checkpoint(&req);
    assert_eq!(retry.status, 200);
    retry.verify(&node_id(), &boot_id(), seq2);
    let retry_resp: CheckpointResponse = serde_json::from_slice(&retry.body).unwrap();
    assert!(retry_resp.dedup);
    built.snap_digest
}

fn verify_fenced_epoch_refusals(
    schema: &TestSchema,
    owner: &PostgresStore,
    client: &mut NodeClient<'_>,
    seed_digest: &Digest,
    snap_digest: &Digest,
) {
    let job_id = client.job_id;
    let mut admin = admin_client(schema);
    admin
        .batch_execute(&format!(
            "update spawn_remote_jobs \
                set lease_expires_ms = spawn_now_ms() - 1000, \
                    grace_until_ms = spawn_now_ms() - 1000 \
              where job_id = '{job_id}'"
        ))
        .unwrap();
    assert_eq!(owner.node_sweep().unwrap().fenced, 0);
    admin
        .batch_execute(&format!(
            "update spawn_remote_jobs \
                set grace_until_ms = spawn_now_ms() - 1000 \
              where job_id = '{job_id}'"
        ))
        .unwrap();
    assert_eq!(owner.node_sweep().unwrap().fenced, 1);

    let have_seq = client.seq;
    client.seq += 1;
    let fenced_have = client.h.post(
        client.signer,
        "/node/v1/cas/have",
        have_seq,
        &wire_json::to_vec(&json!({
            "job_id": client.job_id,
            "lease_epoch": client.epoch,
            "digests": [seed_digest.to_string()]
        })),
    );
    fenced_have.assert_refused(Refusal::LeaseFenced, have_seq);

    let get_seq = client.seq;
    let fenced_get = client.get_object(seed_digest);
    fenced_get.assert_refused(Refusal::LeaseFenced, get_seq);

    let put_seq = client.seq;
    let fenced_put = client.put_object(&sha256_of(b"fenced"), CasObjectKind::Blob, b"fenced");
    fenced_put.assert_refused(Refusal::LeaseFenced, put_seq);

    let (ckpt_seq, fenced_ckpt) = client.post_checkpoint(&checkpoint_json(
        client.epoch,
        2,
        snap_digest.to_string(),
        "evt-002",
        "idem-002",
        &json!({}),
    ));
    fenced_ckpt.assert_refused(Refusal::LeaseFenced, ckpt_seq);
}

#[test]
fn cas_sync_have_chunked_roundtrip_merkle_closure_checkpoint_and_fencing() {
    let job_id = "agent-cassync-0001";
    let (schema, owner, h, node, _spec_sha, epoch, seq) =
        boot_golden("gw_cas_sync_e2e", "node-cas-1", job_id);

    let (_local_scratch, local) = Scratch::open_store("client1");
    let new_digest = sha256_of(b"brand-new-file");
    let missing_chunked = sha256_of(&deterministic_large_blob(4_718_592));

    let mut client = node_client(&h, &node, job_id, epoch, seq);

    // The shared seed object is uploaded THROUGH the authenticated client so
    // the job's process-local upload grant authorizes the first `have`
    // (P1#5: a direct disk write would be invisible to JobGrants and must
    // be reported missing to this job).
    let seed_body = b"shared-seed-object";
    let seed_digest = put_blob_ok_stored(&mut client, seed_body, "seed PUT");

    let have1 = client.post_have(&[
        seed_digest.to_string(),
        missing_chunked.to_string(),
        new_digest.to_string(),
    ]);
    assert_eq!(have1.have, vec![seed_digest.to_string()]);
    assert_eq!(
        have1.missing,
        vec![missing_chunked.to_string(), new_digest.to_string()]
    );

    let mismatch = client.put_object(&new_digest, CasObjectKind::Blob, b"wrong-content");
    mismatch.assert_refused(Refusal::BadRequest, client.seq - 1);

    let oversized = vec![0xaa; CHUNK_MAX + 1];
    put_blob_refused(&mut client, &oversized, Refusal::TooLarge);

    let (large_digest, large_size) = upload_and_verify_chunked_blob(&mut client, &local);
    verify_incomplete_closure_rejected(&schema, &mut client, &local, &new_digest);
    let snap_digest =
        verify_valid_checkpoint_and_retry(&mut client, &local, &large_digest, large_size);
    verify_fenced_epoch_refusals(&schema, &owner, &mut client, &seed_digest, &snap_digest);
}

// --- PR#399 P1: clock-driven, epoch-aware StagingBudget regression suite ---

/// (a) A PUT over the lowered per-job cap gets a signed 413 and must leave
/// zero CAS object/temp bytes on disk: the reserve fails before any write.
#[test]
fn pr399_staging_over_cap_rejected_without_disk_write() {
    let limits = StagingLimits::with_limits(16, 1 << 30, 60_000);
    let job_id = "agent-pr399-cap-01";
    let (_schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden_staging("pr399_cap_no_write", limits, "node-pr399-cap", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    // 100 bytes against a 16-byte per-job cap; digest matches the body so
    // the request reaches the budget check rather than payload validation.
    let body = deterministic_large_blob(100);
    let digest = sha256_of(&body);
    put_blob_refused(&mut client, &body, Refusal::TooLarge);

    assert_eq!(
        count_files(&h.cas_dir.join("objects")),
        0,
        "over-cap PUT must not publish any CAS object"
    );
    let tmp_parts: Vec<String> = std::fs::read_dir(h.cas_dir.join("tmp"))
        .expect("tmp dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("put-"))
        .collect();
    assert!(
        tmp_parts.is_empty(),
        "over-cap PUT left temp parts: {tmp_parts:?}"
    );
    let reopened = Store::open(h.cas_dir.clone()).expect("reopen gateway CAS");
    assert!(
        !reopened.has(&digest),
        "rejected object must not exist in CAS"
    );
}

/// (b) A transient CAS write failure (tmp directory made read-only) releases
/// the reserved slice immediately: the identical retry at cap == len succeeds
/// and is stored, instead of self-locking with a permanent 413.
#[test]
fn pr399_staging_write_error_releases_and_retry_succeeds() {
    let limits = StagingLimits::with_limits(64, 1 << 30, 3_600_000);
    let job_id = "agent-pr399-rel-01";
    let (_schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden_staging("pr399_release_retry", limits, "node-pr399-rel", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let body = vec![0x5a_u8; 64]; // exactly the per-job cap
    let tmp = h.cas_dir.join("tmp");
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o555)).expect("chmod tmp ro");

    put_blob_refused(&mut client, &body, Refusal::Unavailable);

    // Restore the write bit; the handler's error path must already have
    // returned the 64 reserved bytes to the budget.
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("chmod tmp rw");

    let (_retry_digest, ack) = put_blob_ok_ack(
        &mut client,
        &body,
        "retry after write-error release",
        "put ack",
    );
    assert!(
        ack.stored,
        "retry must store the object after budget release"
    );
    assert_eq!(ack.bytes, 64);
}

/// (c) Fencing the lease (two sweep beats -> epoch rollover) makes the dead
/// epoch's PUT/checkpoint refuse with `lease_fenced` and clears its staging;
/// after the regrant at epoch E1+2 the full lowered cap is available again and
/// a cap-sized PUT commits.
#[test]
#[allow(clippy::too_many_lines)] // one fence/rollover scenario, ordered beat by beat
fn pr399_staging_fence_clears_and_epoch_rollover_restores_cap() {
    let limits = StagingLimits::with_limits(2_000, 1 << 30, 60_000);
    let (schema, owner, h) = setup_with_staging("pr399_fence_rollover", limits);
    let node = signer();
    let (spec_sha, mut seq) = enroll_and_beat_agent(
        &owner,
        &h,
        &node,
        &v("node_pubkey_b64u"),
        "node-pr399-fence",
    );
    let job_id = "agent-pr399-fence-01";
    let epoch1 = grant_agent_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);
    assert_eq!(epoch1, 1, "first grant starts at lease epoch 1");
    let mut client = node_client(&h, &node, job_id, epoch1, seq);

    // A complete small closure uploaded under epoch 1: 400-byte blob plus
    // its tree and snapshot (all count against the 2000-byte per-job cap).
    let blob = deterministic_large_blob(400);
    let blob_digest = put_blob_ok_stored(&mut client, &blob, "blob");

    let (_local_scratch, local) = Scratch::open_store("pr399-fence-client");
    let built = build_snapshot(
        &local,
        vec![TreeEntry::file(b"a.bin".to_vec(), &blob_digest, 400)],
        "fence rollover",
    );
    let tree_reply = client.put_object(&built.tree_digest, CasObjectKind::Tree, &built.tree_bytes);
    assert_eq!(tree_reply.status, 200, "tree: {}", tree_reply.json());
    let snap_reply = client.put_object(
        &built.snap_digest,
        CasObjectKind::Snapshot,
        &built.snap_bytes,
    );
    assert_eq!(snap_reply.status, 200, "snapshot: {}", snap_reply.json());

    // Fence twice: epoch 1 -> 2 and the job is requeued.
    fence_job_twice(&schema, &owner, job_id);

    // The dead epoch's PUT is refused at authorization; the terminal-clear
    // arm drops the epoch-1 staging (blob+tree+snap reservations).
    let stale_body = vec![0x11_u8; 1_500];
    put_blob_refused(&mut client, &stale_body, Refusal::LeaseFenced);

    // The checkpoint reaches the ledger (its closure is fully present) and
    // is refused fenced; the second terminal-clear arm runs as well.
    let (ckpt_seq, fenced_ckpt) = client.post_checkpoint(&checkpoint_json(
        epoch1,
        1,
        built.snap_digest.to_string(),
        "evt-fence-1",
        "idem-fence-1",
        &json!({}),
    ));
    fenced_ckpt.assert_refused(Refusal::LeaseFenced, ckpt_seq);

    // The next timer beat re-grants the requeued job: epoch advances by two
    // (fence bump 1->2, grant bump 2->3).
    let regrant_seq = client.seq;
    let epoch2 = regrant_agent_job(&h, &node, &spec_sha, regrant_seq, job_id);
    assert_eq!(epoch2, epoch1 + 2, "regrant epoch must be old + 2");
    client.seq = regrant_seq + 1;
    client.epoch = epoch2;

    // Exactly the per-job cap under the new epoch must now reserve and write:
    // without the stale-budget release this would be 413.
    let full_body = deterministic_large_blob(2_000);
    let (_full_digest, ack) = put_blob_ok_ack(
        &mut client,
        &full_body,
        "cap-sized PUT after rollover",
        "put ack",
    );
    assert!(
        ack.stored,
        "cap-sized object must be stored under the new epoch"
    );
    assert_eq!(ack.bytes, 2_000);
}

/// (d) After the idle TTL elapses (and after repeated 413 retries that must
/// not extend the touch time), the expired accounting is evicted. The already
/// uploaded blob/tree are deduped (`stored:false`) and the snapshot — whose
/// size alone fits the cap — uploads and the checkpoint commits.
#[test]
#[allow(clippy::too_many_lines)] // one deterministic-clock TTL timeline, step by step
fn pr399_staging_ttl_expiry_allows_dedup_resume_and_checkpoint() {
    const T0: u64 = 1_700_000_000_000;
    const TTL_MS: u64 = 60_000;
    let blob = deterministic_large_blob(300);
    let blob_digest = sha256_of(&blob);
    let (_local_scratch, local) = Scratch::open_store("pr399-ttl-client");
    let built = build_snapshot(
        &local,
        vec![TreeEntry::file(b"blob.txt".to_vec(), &blob_digest, 300)],
        "ttl resume",
    );
    // Cap covers the initial blob + tree reservation exactly; the snapshot
    // alone must fit after TTL eviction.
    let cap = 300u64 + built.tree_bytes.len() as u64;
    assert!(
        (built.snap_bytes.len() as u64) <= cap,
        "snapshot {} must fit cap {cap}",
        built.snap_bytes.len()
    );
    let limits = StagingLimits::with_limits(cap, 1 << 30, TTL_MS);
    let job_id = "agent-pr399-ttl-01";
    let (schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden_staging("pr399_ttl_resume", limits, "node-pr399-ttl", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    // All CAS traffic now runs on the deterministic clock.
    h.set_clock(T0);

    let r_b1 = client.put_object_at(&blob_digest, CasObjectKind::Blob, &blob, T0);
    assert_eq!(r_b1.status, 200, "ttl B1: {}", r_b1.json());
    let ack_b1 = CasObjectPutResponse::parse(&r_b1.body).unwrap();
    assert!(ack_b1.stored);

    let t_tree = T0 + 1_000;
    h.set_clock(t_tree);
    let r_tree = client.put_object_at(
        &built.tree_digest,
        CasObjectKind::Tree,
        &built.tree_bytes,
        t_tree,
    );
    assert_eq!(r_tree.status, 200, "ttl tree: {}", r_tree.json());
    assert!(CasObjectPutResponse::parse(&r_tree.body).unwrap().stored);

    // The snapshot would push the cumulative reservation past the cap. Each
    // rejected reserve must NOT refresh last_touch_ms.
    for retry_at in [T0 + 2_000, T0 + 5_000, T0 + 9_000] {
        h.set_clock(retry_at);
        let seq_before = client.seq;
        let rejected = client.put_object_at(
            &built.snap_digest,
            CasObjectKind::Snapshot,
            &built.snap_bytes,
            retry_at,
        );
        rejected.assert_refused(Refusal::TooLarge, seq_before);
    }

    // Past TTL since the last SUCCESSFUL touch (tree at T0+1000): eviction
    // frees the whole entry. Re-uploading the blob/tree is a CAS dedup early
    // return (stored:false) and does not reserve; the snapshot then reserves
    // its own size within the cap and stores.
    let t_expire = t_tree + TTL_MS + 1;
    h.set_clock(t_expire);
    let r_b1_dup = client.put_object_at(&blob_digest, CasObjectKind::Blob, &blob, t_expire);
    assert_eq!(r_b1_dup.status, 200, "ttl B1 dup: {}", r_b1_dup.json());
    assert!(!CasObjectPutResponse::parse(&r_b1_dup.body).unwrap().stored);

    let r_tree_dup = client.put_object_at(
        &built.tree_digest,
        CasObjectKind::Tree,
        &built.tree_bytes,
        t_expire,
    );
    assert_eq!(
        r_tree_dup.status,
        200,
        "ttl tree dup: {}",
        r_tree_dup.json()
    );
    assert!(
        !CasObjectPutResponse::parse(&r_tree_dup.body)
            .unwrap()
            .stored
    );

    let snap_seq = client.seq;
    let r_snap = client.put_object_at(
        &built.snap_digest,
        CasObjectKind::Snapshot,
        &built.snap_bytes,
        t_expire,
    );
    assert_eq!(
        r_snap.status,
        200,
        "ttl snapshot after expiry: {}",
        r_snap.json()
    );
    r_snap.verify(&node_id(), &boot_id(), snap_seq);
    assert!(CasObjectPutResponse::parse(&r_snap.body).unwrap().stored);

    // The checkpoint now validates its full closure and commits.
    let (ckpt_seq, ckpt) = client.post_checkpoint_at(
        &checkpoint_json(
            epoch,
            1,
            built.snap_digest.to_string(),
            "evt-ttl-1",
            "idem-ttl-1",
            &json!({}),
        ),
        t_expire,
    );
    assert_eq!(ckpt.status, 200, "ttl checkpoint: {}", ckpt.json());
    ckpt.verify(&node_id(), &boot_id(), ckpt_seq);
    let resp: CheckpointResponse = serde_json::from_slice(&ckpt.body).expect("checkpoint ack");
    assert!(
        !resp.dedup,
        "first checkpoint for this key must not be dedup"
    );
    assert_eq!(resp.turn_seq, 1);
    assert_eq!(resp.tree_digest, built.tree_digest.to_string());

    let mut admin = admin_client(&schema);
    let rows = count_all_checkpoint_rows(&mut admin);
    assert_eq!(rows, 1, "exactly one durable checkpoint row");
}

// --- PR#399 R2 author regression suite: the six Codex High-CR P1 blockers
// (streaming index verify/self-heal, GC pinning is covered in spawn-host
// d6_workspace, generation-scoped budgets, auth-first depth cap/memo,
// job-scoped authz, checkpoint idempotency) plus strict GET parity. ---

/// Builds a node signer from a deterministic seed with the shared fixture
/// boot id. Distinct seeds derive distinct 64-hex node ids; `spawn_node_state`
/// has no unique constraint on `boot_id`, so several test nodes may share it.
fn r2_node_signer(seed: &[u8; 32]) -> NodeSigner {
    NodeSigner::new(
        SigningKey::from_seed(seed).expect("signing key"),
        &boot_id(),
    )
    .expect("node signer")
}

/// Enrolls an extra node with its own key seed and enrollment-token seed,
/// then sends the seq-1 boot heartbeat. Returns the capability spec SHA;
/// the caller's first job-grant beat must use seq 2 (enroll consumed 0,
/// the boot beat consumed 1).
fn enroll_r2_node(
    owner: &PostgresStore,
    h: &Harness,
    signer: &NodeSigner,
    name: &str,
    token_seed: [u8; 32],
) -> String {
    let pub_b64u = signer.key.public_key().to_b64u();
    let tok = EnrollToken::new(token_seed, &primary_key().public_key());
    let tok_sha = codec::sha256(tok.as_str().as_bytes());
    owner
        .node_enroll_token(name, None, &tok_sha, 600_000)
        .expect("enroll token");
    let spec_bytes = wire_json::to_vec(&agent_spec_json(name));
    let spec_sha = codec::sha256_hex(&spec_bytes);
    let mut enroll_body = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{pub_b64u}\",\"spec\":",
        tok.as_str()
    )
    .into_bytes();
    enroll_body.extend_from_slice(&spec_bytes);
    enroll_body.push(b'}');
    let enr = h.post(signer, "/node/v1/enroll", 0, &enroll_body);
    assert_eq!(enr.status, 200, "enroll {name}: {}", enr.json());
    enr.verify(&signer.node_id, &signer.boot_id, 0);

    let beat_bytes = agent_beat_body(&spec_sha, "boot");
    let beat_reply = h.post(signer, "/node/v1/heartbeat", 1, &beat_bytes);
    assert_eq!(
        beat_reply.status,
        200,
        "boot beat {name}: {}",
        beat_reply.json()
    );
    beat_reply.verify(&signer.node_id, &signer.boot_id, 1);
    spec_sha
}

/// Like [`grant_agent_job`], but merges `extra` keys into the job's `spec`
/// JSON (used for the top-level `recovered_from_job_id` recovery grant that
/// drives the SQL parent-root UNION branches).
fn grant_r2_job_with_spec_extra(
    owner: &PostgresStore,
    h: &Harness,
    signer: &NodeSigner,
    spec_sha: &str,
    seq: &mut u64,
    job_id: &str,
    extra: &Value,
) -> u64 {
    let mut spec_json = json!({
        "timeout_s": 3600,
        "attendance": "unattended",
        "inputs": {
            "engine": "claude",
            "terminal": job_id,
            "workspace": {"repo": "spawn", "base": RUNTIME2_BASE},
            "prompt_mode": "oneshot",
            "initial_prompt": "run test task",
            "model": "claude-opus-5-5",
            "turn_timeout_s": 900
        },
        "env": {"LANG": "C.UTF-8"},
        "requires": {}
    });
    if let (Some(obj), Some(add)) = (spec_json.as_object_mut(), extra.as_object()) {
        for (key, value) in add {
            obj.insert(key.clone(), value.clone());
        }
    }
    let spec = RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: spec_json,
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            (SANDBOX_POOL.to_string(), 1),
            ("agent_claude".to_string(), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some(RUNTIME2_BASE.to_string()),
        attended_on: None,
        max_attempts: Some(2),
        queue_wait_ms: Some(60_000),
        required_labels: Vec::new(),
    };
    owner.remote_job_enqueue(&spec).expect("enqueue agent");

    let beat_bytes = agent_beat_body(spec_sha, "timer");
    let s = *seq;
    *seq += 1;
    let reply = h.post(signer, "/node/v1/heartbeat", s, &beat_bytes);
    assert_eq!(reply.status, 200, "grant beat: {}", reply.json());
    reply.verify(&signer.node_id, &signer.boot_id, s);
    let ack = Ack::parse(&reply.body).expect("parse beat ack");
    assert_eq!(ack.grants.len(), 1, "expected 1 grant: {}", reply.json());
    let (_, grant) = ack.grants[0]
        .open(&primary_key().public_key(), &signer.node_id, now_ms())
        .expect("open signed grant");
    assert_eq!(grant.job_id, job_id);
    grant.lease_epoch
}

/// One object to publish through the authenticated node client: digest,
/// wire kind and the exact canonical bytes produced by the local builder.
type PublishObject = (Digest, CasObjectKind, Vec<u8>);

/// Builds a 0-based edge-depth chain in a PRIVATE local store and returns the
/// root snapshot digest together with every object that must be published via
/// the authenticated client. Edge convention matches frozen
/// `thinkseek/spawn-node@5a578ace` (`materialize.go`): the snapshot root tree
/// is at depth 0 and each nested directory entry adds one edge, so `edges`
/// wrapper dirs put the leaf tree at depth `edges` — 128 accepted, 129
/// rejected. Building privately and publishing through the client is required
/// by the R3 provenance gate: a direct write into the gateway CAS handle is
/// invisible to `JobGrants` and would be refused as unauthorized before the
/// depth rule is exercised.
fn build_edge_chain_plan(edges: u32, tag: &str) -> (Digest, Vec<PublishObject>) {
    let (_scratch, local) = Scratch::open_store(&format!("edge-{tag}-{edges}"));
    let leaf_payload = b"deep-leaf-payload";
    let leaf_digest = local.put_bytes(NS_BLOB, leaf_payload).expect("leaf blob");
    let leaf_tree = Tree::from_entries(vec![TreeEntry::file(
        b"leaf.txt".to_vec(),
        &leaf_digest,
        leaf_payload.len() as u64,
    )])
    .expect("leaf tree");
    let leaf_tree_bytes = leaf_tree.encode().expect("encode leaf tree");
    let leaf_tree_digest = local.put_tree(&leaf_tree).expect("put leaf tree");
    let mut plan: Vec<PublishObject> = vec![
        (leaf_digest, CasObjectKind::Blob, leaf_payload.to_vec()),
        (
            leaf_tree_digest.clone(),
            CasObjectKind::Tree,
            leaf_tree_bytes,
        ),
    ];
    let mut root_digest = leaf_tree_digest;
    for level in 0..edges {
        let tree = Tree::from_entries(vec![TreeEntry::dir(
            format!("d{level:03}").into_bytes(),
            &root_digest,
        )])
        .expect("wrapper tree");
        let tree_bytes = tree.encode().expect("encode wrapper");
        let tree_digest = local.put_tree(&tree).expect("put wrapper tree");
        plan.push((tree_digest.clone(), CasObjectKind::Tree, tree_bytes));
        root_digest = tree_digest;
    }
    let snap = Snapshot {
        tree: root_digest,
        parents: Vec::new(),
        commit_body: b"r3 edge depth chain\n".to_vec(),
    };
    let snap_bytes = snap.encode().expect("encode snap");
    let snap_digest = local
        .put_merkle_snapshot(&snap)
        .expect("put depth snapshot");
    plan.push((snap_digest.clone(), CasObjectKind::Snapshot, snap_bytes));
    (snap_digest, plan)
}

/// Publishes a plan's objects through the golden-fixture client and asserts
/// each PUT is a signature-verified 200.
fn publish_golden_plan(client: &mut NodeClient<'_>, plan: &[PublishObject]) {
    for (digest, kind, bytes) in plan {
        let seq = client.seq;
        let reply = client.put_object(digest, *kind, bytes);
        assert_eq!(
            reply.status,
            200,
            "publish {kind:?} {digest}: {}",
            reply.json()
        );
        reply.verify(&node_id(), &boot_id(), seq);
    }
}

/// Builds the R3 diamond DAG with the same geometry as the gateway unit probe
/// `diamond_chain`: a shared subtree of `height` `h*` wrappers above a leaf
/// tree (memoized height `height`); a deep branch of `deep_wrappers` `k*`
/// wrappers reaching that same shared root; and a root tree whose shallow
/// `shared` branch is walked first (memoizing T at depth 1) followed by the
/// deep merge that revisits T at depth `1 + deep_wrappers`. Returns the
/// snapshot digest and the full publish plan (leaf blob, every tree, snap).
fn build_diamond_plan(height: u32, deep_wrappers: u32, tag: &str) -> (Digest, Vec<PublishObject>) {
    let (_scratch, local) = Scratch::open_store(&format!("diamond-{tag}-{height}-{deep_wrappers}"));
    let leaf_payload = b"diamond-leaf";
    let leaf_digest = local.put_bytes(NS_BLOB, leaf_payload).expect("leaf");
    let leaf_tree = Tree::from_entries(vec![TreeEntry::file(
        b"leaf.txt".to_vec(),
        &leaf_digest,
        leaf_payload.len() as u64,
    )])
    .expect("leaf tree");
    let leaf_tree_bytes = leaf_tree.encode().expect("encode leaf tree");
    let leaf_tree_digest = local.put_tree(&leaf_tree).expect("put leaf tree");
    let mut plan: Vec<PublishObject> = vec![
        (leaf_digest, CasObjectKind::Blob, leaf_payload.to_vec()),
        (
            leaf_tree_digest.clone(),
            CasObjectKind::Tree,
            leaf_tree_bytes,
        ),
    ];
    let mut shared = leaf_tree_digest;
    for level in 0..height {
        let tree = Tree::from_entries(vec![TreeEntry::dir(
            format!("h{level:03}").into_bytes(),
            &shared,
        )])
        .expect("shared dir");
        let bytes = tree.encode().expect("encode h tree");
        let digest = local.put_tree(&tree).expect("put h tree");
        plan.push((digest.clone(), CasObjectKind::Tree, bytes));
        shared = digest;
    }
    let mut deep_root = shared.clone();
    for level in 0..deep_wrappers {
        let tree = Tree::from_entries(vec![TreeEntry::dir(
            format!("k{level:03}").into_bytes(),
            &deep_root,
        )])
        .expect("deep dir");
        let bytes = tree.encode().expect("encode k tree");
        let digest = local.put_tree(&tree).expect("put k tree");
        plan.push((digest.clone(), CasObjectKind::Tree, bytes));
        deep_root = digest;
    }
    let root = Tree::from_entries(vec![
        TreeEntry::dir(b"shallow".to_vec(), &shared),
        TreeEntry::dir(b"deep".to_vec(), &deep_root),
    ])
    .expect("diamond root");
    let root_bytes = root.encode().expect("encode diamond root");
    let root_digest = local.put_tree(&root).expect("put diamond root");
    plan.push((root_digest.clone(), CasObjectKind::Tree, root_bytes));
    let snap = Snapshot {
        tree: root_digest,
        parents: Vec::new(),
        commit_body: b"r3 diamond\n".to_vec(),
    };
    let snap_bytes = snap.encode().expect("encode diamond snap");
    let snap_digest = local
        .put_merkle_snapshot(&snap)
        .expect("put diamond snapshot");
    plan.push((snap_digest.clone(), CasObjectKind::Snapshot, snap_bytes));
    (snap_digest, plan)
}

/// Asserts a signed error reply produced for a non-golden signer: exact HTTP
/// status and wire error, with the primary response signature verifying the
/// caller's own `(node_id, boot_id, seq)` request id.
fn assert_r2_refusal(reply: &Reply, signer: &NodeSigner, seq: u64, refusal: Refusal) {
    assert_eq!(
        (
            reply.status,
            reply.json()["error"].as_str().unwrap_or_default()
        ),
        (refusal.status(), refusal.error()),
        "expected {:?} on {}",
        refusal,
        String::from_utf8_lossy(&reply.body)
    );
    reply.verify(&signer.node_id, &signer.boot_id, seq);
}

/// P1 #1 E2E: a chunk-index PUT is fully verified before reserve. Garbage
/// and length-lie indexes get 400 and leave the good stored index intact; a
/// corrupt read-only stored index is repaired by a validated re-PUT (atomic
/// rename over the 0444 inode); kind-less GET then serves the exact raw index
/// and chunks reconstruct the file; re-corruption makes the checkpoint fail
/// 400 with zero durable checkpoint rows.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r2_chunk_index_verify_repair_and_checkpoint_reject() {
    let job_id = "agent-r2-repair-01";
    let (schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden("pr399_r2_idx_repair", "node-r2-repair", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let (_local_scratch, local) = Scratch::open_store("r2-repair-client");
    let payload = deterministic_large_blob(4_718_592);
    let stored = local
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("local chunked put");
    assert!(stored.chunked);
    let f_digest = stored.digest;
    let raw_idx = local.read_chunk_index_bytes(&f_digest).expect("raw index");
    let good_idx = ChunkIndex::decode(&raw_idx).expect("decoded index");

    for chunk in &good_idx.chunks {
        let cbytes = local.read(&chunk.id).expect("chunk bytes");
        let put_c = client.put_object(&chunk.id, CasObjectKind::Chunk, &cbytes);
        assert_eq!(put_c.status, 200, "chunk PUT: {}", put_c.json());
        put_c.verify(&node_id(), &boot_id(), client.seq - 1);
        assert!(CasObjectPutResponse::parse(&put_c.body).unwrap().stored);
    }
    let put_idx = client.put_object(&f_digest, CasObjectKind::ChunkIndex, &raw_idx);
    assert_eq!(put_idx.status, 200, "good index PUT: {}", put_idx.json());
    assert!(CasObjectPutResponse::parse(&put_idx.body).unwrap().stored);

    let gw_cas = Store::open(h.cas_dir.clone()).expect("gateway CAS handle");
    let index_path = gw_cas.chunk_index_path(&f_digest);
    assert!(index_path.is_file(), "index published at {index_path:?}");

    // (a) Undecodable index body -> 400 before any write; no index path.
    // (b) Decodable but lying index -> full verification fails -> 400;
    // the previously stored good index still verifies. A one-sided length
    // bump cannot be canonical-encoded (the encoder enforces per-chunk bounds
    // and the length sum), so shift one declared byte from chunk 0 (which is
    // exactly CHUNK_MAX) to chunk 1: the wire bytes decode and sum-check, but
    // chunk 0's declared length no longer matches the stored chunk object.
    let mut lying_idx = good_idx.clone();
    assert!(
        lying_idx.chunks.len() >= 2,
        "4.5 MiB payload must chunk into >= 2"
    );
    lying_idx.chunks[0].len -= 1;
    lying_idx.chunks[1].len += 1;
    let lying_raw = lying_idx.encode().expect("encode lying index");
    // Row 1 (a): undecodable bytes are published under their own content
    // digest and must leave no index path. Row 2 (b): the lying-but-decodable
    // index replaces the good file's index at `f_digest`; the stored good
    // index must survive the rejected replacement.
    let bad_index_rows: [(&str, Vec<u8>, Digest, bool); 2] = [
        (
            "garbage",
            b"not a spawn-chunks-v1 index".to_vec(),
            sha256_of(b"not a spawn-chunks-v1 index"),
            false,
        ),
        ("lying", lying_raw, f_digest.clone(), true),
    ];
    for (_label, raw, target, good_survives) in bad_index_rows {
        let seq = client.seq;
        let put = client.put_object(&target, CasObjectKind::ChunkIndex, &raw);
        put.assert_refused(Refusal::BadRequest, seq);
        if good_survives {
            assert!(
                gw_cas.verify_stored_chunk_index(&f_digest).is_ok(),
                "the good stored index must survive a rejected replacement"
            );
        } else {
            assert!(
                !gw_cas.chunk_index_path(&target).exists(),
                "rejected index PUT must leave no index file"
            );
        }
    }

    // (c) Corrupt the stored index in place and restore mode 0444 exactly
    // like the production writer's read-only object mode.
    let mut perms = std::fs::metadata(&index_path)
        .expect("index meta")
        .permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&index_path, perms).expect("chmod index rw");
    std::fs::write(&index_path, b"torn-corrupt-index-bytes").expect("corrupt index");
    let mut perms = std::fs::metadata(&index_path)
        .expect("index meta")
        .permissions();
    perms.set_mode(0o444);
    std::fs::set_permissions(&index_path, perms).expect("restore 0444");
    assert!(gw_cas.verify_stored_chunk_index(&f_digest).is_err());

    let have_corrupt = client.post_have(&[f_digest.to_string()]);
    assert!(have_corrupt.have.is_empty());
    assert_eq!(have_corrupt.missing, vec![f_digest.to_string()]);

    // (d) Re-PUT the validated good index: the corrupt stored index is not a
    // true duplicate, so the handler reserves and atomically renames the
    // repaired index over the read-only inode; stored:true.
    let repair_seq = client.seq;
    let repair_put = client.put_object(&f_digest, CasObjectKind::ChunkIndex, &raw_idx);
    assert_eq!(repair_put.status, 200, "repair PUT: {}", repair_put.json());
    repair_put.verify(&node_id(), &boot_id(), repair_seq);
    let repair_ack = CasObjectPutResponse::parse(&repair_put.body).expect("repair ack");
    assert!(
        repair_ack.stored,
        "corrupt index must be repaired as newly stored"
    );

    let have_repaired = client.post_have(&[f_digest.to_string()]);
    assert_eq!(have_repaired.have, vec![f_digest.to_string()]);

    // Kind-less GET serves the exact canonical index bytes (200 is raw
    // unsigned octet-stream, so no Reply::verify on it).
    let get_idx = client.get_object(&f_digest);
    assert_eq!(
        get_idx.status,
        200,
        "repaired index GET: {}",
        String::from_utf8_lossy(&get_idx.body)
    );
    assert_eq!(get_idx.body, raw_idx);
    verify_chunked_download(&mut client, &f_digest, &raw_idx, &payload);

    // (e) Re-corrupt the index; a checkpoint whose closure references the
    // chunked file must fail closure verification with 400 and write no row.
    let mut perms = std::fs::metadata(&index_path)
        .expect("index meta")
        .permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&index_path, perms).expect("chmod index rw again");
    std::fs::write(&index_path, b"torn-corrupt-index-bytes-2").expect("re-corrupt index");
    let mut perms = std::fs::metadata(&index_path)
        .expect("index meta")
        .permissions();
    perms.set_mode(0o444);
    std::fs::set_permissions(&index_path, perms).expect("restore 0444 again");

    let built = build_snapshot(
        &local,
        vec![TreeEntry::file(
            b"weights.bin".to_vec(),
            &f_digest,
            payload.len() as u64,
        )],
        "repair reject checkpoint",
    );
    assert_eq!(
        client
            .put_object(&built.tree_digest, CasObjectKind::Tree, &built.tree_bytes)
            .status,
        200
    );
    assert_eq!(
        client
            .put_object(
                &built.snap_digest,
                CasObjectKind::Snapshot,
                &built.snap_bytes
            )
            .status,
        200
    );
    let (ckpt_seq, ckpt) = client.post_checkpoint(&checkpoint_json(
        epoch,
        1,
        built.snap_digest.to_string(),
        "evt-r2-repair-bad",
        "idem-r2-repair-bad",
        &json!({}),
    ));
    ckpt.assert_refused(Refusal::BadRequest, ckpt_seq);

    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(rows, 0, "failed closure checkpoint must not persist");
}

/// P1 #4 / R3 F4 E2E: checkpoint authorization runs before any CAS walk (a
/// stranger gets a signed 401 `unknown_node` even for a nonexistent
/// snapshot); the 0-based edge-depth cap is enforced over HTTP with the
/// frozen spawn-node convention (129 directory edges -> 400, exactly 128 ->
/// 200); and one tree with two File entries sharing one digest and identical
/// size verifies through the size memo and commits. Every graph object is
/// published through the authenticated client so the R3 provenance gate
/// authorizes the chain instead of rejecting it for missing grants.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r2_checkpoint_auth_first_depth_cap_and_memo() {
    let (schema, owner, h) = setup("pr399_r2_depth_auth");
    // The 128- and 129-edge boundary chains publish roughly 260 artifact
    // objects inside one 10 s pacing window, above the default 200
    // artifact tokens. Pacing itself stays covered by the limits unit
    // tests and the fixtures/ledger 429 E2E tests (each with its own
    // default-rate harness); relax only this depth-parity workload.
    set_rates_max(&h);
    let job_id = "agent-r2-depth-01";

    // (a) Unenrolled stranger: the named snapshot does not exist, but auth
    // is first and returns 401 unknown_node without a closure walk.
    let stranger = stranger();
    let stranger_seq = 1u64; // non-enroll verbs must carry seq != 0
    let stranger_body = wire_json::to_vec(&checkpoint_json(
        1,
        1,
        format!("sha256:{}", "00".repeat(32)),
        "evt-r2-stranger",
        "idem-r2-stranger",
        &json!({}),
    ));
    let stranger_reply = h.post(
        &stranger,
        &format!("/node/v1/jobs/{job_id}/checkpoint"),
        stranger_seq,
        &stranger_body,
    );
    assert_r2_refusal(
        &stranger_reply,
        &stranger,
        stranger_seq,
        Refusal::UnknownNode,
    );

    // Golden enrolled node owns the job.
    let (node, epoch, seq) = boot_golden_on(&owner, &h, "node-r2-depth", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);
    // (b) A chain of 129 directory edges exceeds MAX_TREE_DEPTH (root tree
    // at depth 0; the leaf tree is reached at depth 129) -> the closure walk
    // returns signed 400 before the ledger. All objects are client-published,
    // so the refusal is the depth rule, not the provenance gate.
    // (c) A chain of exactly 128 directory edges is at the bound -> 200 and
    // durable. Most tree digests overlap with the 129 chain above and hit
    // the clean dedup path; the 128-root snapshot is the new object.
    // Rows are ordered at the boundary: 129 edges must be refused with
    // BadRequest; exactly 128 edges commits a non-dedup checkpoint.
    let depth_rows: [(u32, &str, &str, &str, bool); 2] = [
        (
            129,
            "r2-129",
            "evt-r2-depth-129",
            "idem-r2-depth-129",
            false,
        ),
        (128, "r2-128", "evt-r2-depth-128", "idem-r2-depth-128", true),
    ];
    for (edges, tag, evt, idem, accepted) in depth_rows {
        let (snap, plan) = build_edge_chain_plan(edges, tag);
        publish_golden_plan(&mut client, &plan);
        let body = checkpoint_json(epoch, 1, snap.to_string(), evt, idem, &json!({}));
        if accepted {
            let resp = post_checkpoint_ok(
                &mut client,
                &body,
                &format!("depth-{edges} checkpoint"),
                "ckpt ack",
            );
            assert!(!resp.dedup);
        } else {
            let (seq, reply) = client.post_checkpoint(&body);
            reply.assert_refused(Refusal::BadRequest, seq);
        }
    }

    // (d) Two File entries naming one blob with the same size: the shared
    // verified-size memo must accept the duplicate rather than conflict. The
    // graph is built in a private store and published through the client.
    let (_memo_scratch, memo_local) = Scratch::open_store("r2-memo");
    let shared = b"memo-shared-blob";
    let shared_digest = memo_local.put_bytes(NS_BLOB, shared).expect("shared blob");
    let memo_tree = Tree::from_entries(vec![
        TreeEntry::file(b"a.txt".to_vec(), &shared_digest, shared.len() as u64),
        TreeEntry::file(b"b.txt".to_vec(), &shared_digest, shared.len() as u64),
    ])
    .expect("memo tree");
    let memo_tree_bytes = memo_tree.encode().expect("encode memo tree");
    let memo_tree_digest = memo_local.put_tree(&memo_tree).expect("put memo tree");
    let memo_snap = Snapshot {
        tree: memo_tree_digest.clone(),
        parents: Vec::new(),
        commit_body: b"memo duplicate\n".to_vec(),
    };
    let memo_snap_bytes = memo_snap.encode().expect("encode memo snap");
    let memo_snap_digest = memo_local
        .put_merkle_snapshot(&memo_snap)
        .expect("put memo snapshot");
    let memo_plan: Vec<PublishObject> = vec![
        (shared_digest, CasObjectKind::Blob, shared.to_vec()),
        (memo_tree_digest, CasObjectKind::Tree, memo_tree_bytes),
        (
            memo_snap_digest.clone(),
            CasObjectKind::Snapshot,
            memo_snap_bytes,
        ),
    ];
    publish_golden_plan(&mut client, &memo_plan);
    post_checkpoint_ok(
        &mut client,
        &checkpoint_json(
            epoch,
            2,
            memo_snap_digest.to_string(),
            "evt-r2-memo",
            "idem-r2-memo",
            &json!({}),
        ),
        "duplicate-digest memo checkpoint",
        "parse CheckpointResponse",
    );

    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(
        rows, 2,
        "depth-128 and memo checkpoints commit; depth-129 was rejected"
    );
}

/// P1 #5 E2E: job-scoped CAS authorization across three nodes. A owns job A
/// and uploads a secret blob, a 4.5 MiB chunked file (index + chunks), a
/// bundle and a tail, then commits a checkpoint carrying all five digest
/// columns. B owns an unrelated job: every A digest is missing from `have`
/// and a GET of A's secret is a signed 404 `not_found` verified with B's
/// identity, while B's own PUT/have/GET round-trips. C owns a job whose spec
/// carries top-level `recovered_from_job_id = A`: the SQL parent UNION
/// branches grant A's checkpoint roots and the gateway expands the closures,
/// so C sees and fetches every A object — including the raw chunk index and
/// all chunks — and reconstructs the 4.5 MiB file byte-for-byte.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r2_job_scoped_cas_authz_three_nodes() {
    let (_schema, owner, h) = setup("pr399_r2_authz3");
    let job_a = "agent-r2-authz-a";
    let job_b = "agent-r2-authz-b";
    let job_c = "agent-r2-authz-c";

    // ---- Node A (golden fixture key): producer + checkpoint owner ----
    let (node_a, epoch_a, seq_a) = boot_golden_on(&owner, &h, "node-r2-authz-a", job_a);
    let mut client_a = node_client(&h, &node_a, job_a, epoch_a, seq_a);

    let (_local_scratch_a, local_a) = Scratch::open_store("r2-authz-a");
    let secret = b"top-secret-cross-node-payload";
    let secret_digest = put_blob_ok(&mut client_a, secret, "A secret PUT");

    let (f_digest, f_size) = upload_and_verify_chunked_blob(&mut client_a, &local_a);
    let f_payload = deterministic_large_blob(4_718_592);
    let raw_f_idx = local_a
        .read_chunk_index_bytes(&f_digest)
        .expect("A raw F index");
    let f_idx = ChunkIndex::decode(&raw_f_idx).expect("F index");

    let bundle = b"recovery-context-bundle-bytes";
    let bundle_digest = put_blob_ok(&mut client_a, bundle, "A extra blob PUT");
    let tail = b"redacted-transcript-tail-bytes";
    let tail_digest = put_blob_ok(&mut client_a, tail, "A extra blob PUT");

    let built_a = build_snapshot(
        &local_a,
        vec![
            TreeEntry::file(b"secret.txt".to_vec(), &secret_digest, secret.len() as u64),
            TreeEntry::file(b"weights.bin".to_vec(), &f_digest, f_size),
        ],
        "authz A checkpoint",
    );
    put_tree_snapshot_pair(&mut client_a, &built_a, "A");
    let resp_a = post_checkpoint_ok(
        &mut client_a,
        &checkpoint_json(
            epoch_a,
            1,
            built_a.snap_digest.to_string(),
            "evt-r2-authz-a-1",
            "idem-r2-authz-a-1",
            &json!({
                "context_bundle_digest": bundle_digest.to_string(),
                "transcript_tail_digest": tail_digest.to_string(),
                "native_session_id": "sess-r2-authz-a",
                "summary": "three-node authz fixture",
                "delta_bytes": 4_718_592u64,
                "reason": "periodic",
            }),
        ),
        "A checkpoint",
        "A ckpt ack",
    );
    assert!(!resp_a.dedup);

    // Every digest in A's graph that B/C might ask for.
    let a_digests: Vec<String> = std::iter::once(secret_digest.to_string())
        .chain(std::iter::once(f_digest.to_string()))
        .chain(f_idx.chunks.iter().map(|chunk| chunk.id.to_string()))
        .chain(std::iter::once(bundle_digest.to_string()))
        .chain(std::iter::once(tail_digest.to_string()))
        .collect();

    // ---- Node B: own job, no grant into A's graph ----
    let (node_b, epoch_b, seq_b) = boot_r2_granted(
        &owner,
        &h,
        &[0x11; 32],
        "node-r2-authz-b",
        [0x45; 32],
        job_b,
    );
    let mut client_b = node_client(&h, &node_b, job_b, epoch_b, seq_b);

    // GET A's secret through B's lease -> signed 404 not_found, verified as B.
    assert_cross_job_denied(&mut client_b, &a_digests, &secret_digest, "B");

    // B's own object round-trips under B's job scope.
    let b_secret = b"b-private-object";
    let b_digest = put_blob_ok(&mut client_b, b_secret, "B own PUT");
    let have_b_own = client_b.post_have(&[b_digest.to_string()]);
    assert_eq!(have_b_own.have, vec![b_digest.to_string()]);
    assert_get_bytes_ok(&mut client_b, &b_digest, b_secret.as_slice(), "B own GET");

    // ---- Node C: recovery job naming A as the parent ----
    let (node_c, epoch_c, seq_c) = boot_r2_granted_extra(
        &owner,
        &h,
        &[0x22; 32],
        "node-r2-authz-c",
        [0x46; 32],
        job_c,
        &json!({"recovered_from_job_id": job_a}),
    );
    let mut client_c = node_client(&h, &node_c, job_c, epoch_c, seq_c);

    let have_c = client_c.post_have(&a_digests);
    assert!(
        have_c.missing.is_empty(),
        "C must see every A digest via the parent closure: missing={:?}",
        have_c.missing
    );
    let mut expected_have = a_digests.clone();
    expected_have.sort();
    let mut got_have = have_c.have.clone();
    got_have.sort();
    assert_eq!(got_have, expected_have);

    // Exact-body GETs for A's small objects.
    let c_get_rows: [(&str, &Digest, &[u8]); 3] = [
        ("C GET secret", &secret_digest, secret.as_slice()),
        ("C GET bundle", &bundle_digest, bundle.as_slice()),
        ("C GET tail", &tail_digest, tail.as_slice()),
    ];
    for (label, digest, expected) in c_get_rows {
        assert_get_bytes_ok(&mut client_c, digest, expected, label);
    }

    // The chunked logical file: raw index via kind-less GET, every chunk via
    // C's grant, byte-for-byte reconstruction of the 4.5 MiB payload.
    verify_chunked_download(&mut client_c, &f_digest, &raw_f_idx, &f_payload);
}

/// P1 #3 interaction E2E: an unenrolled stranger's refused `have` for the
/// owner's job is a signature-unverified `unknown_node`, so the budget clear
/// arm (verified-only) must not touch the owner's generation-scoped entry.
/// The owner's 60-byte reservation survives: 50 more bytes exceed the
/// 100-byte cap (413, no mutation) and 40 more then fits exactly (60+40=100).
#[test]
fn pr399_r2_unknown_stranger_cannot_clear_owner_budget() {
    let limits = StagingLimits::with_limits(100, 1 << 30, 3_600_000);
    let job_id = "agent-r2-race-stranger";
    let (_schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden_staging("pr399_r2_race_stranger", limits, "node-r2-race-s", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let body60 = vec![0x61_u8; 60];
    let d60 = put_blob_ok(&mut client, &body60, "owner 60B PUT");

    // A never-enrolled stranger probes the owner's job/epoch.
    let stranger = stranger();
    let stranger_seq = 1u64;
    let stranger_reply = h.post(
        &stranger,
        "/node/v1/cas/have",
        stranger_seq,
        &wire_json::to_vec(&json!({
            "job_id": job_id,
            "lease_epoch": epoch,
            "digests": [d60.to_string()]
        })),
    );
    assert_r2_refusal(
        &stranger_reply,
        &stranger,
        stranger_seq,
        Refusal::UnknownNode,
    );

    // The owner's 60-byte entry still accounts: 50 more -> 110 > 100 -> 413.
    let body50 = vec![0x62_u8; 50];
    put_blob_refused(&mut client, &body50, Refusal::TooLarge);

    // The rejected reserve mutates nothing; 40 more reaches exactly the cap.
    let body40 = vec![0x63_u8; 40];
    put_blob_ok_stored(&mut client, &body40, "owner 40B after rejected 50B");
}

/// P1 #3 E2E: an ENROLLED node B that does not own job A's lease calls
/// `have` with A's job/epoch and receives a signature-verified
/// `lease_fenced` (409). The clear arm is owner- and epoch-exact
/// (`clear_job_owner_epoch` matches the budget entry's node id), so B's
/// refusal cannot drop A's live accounting: A's 50B PUT is still 413
/// (60+50>100) and A's 40B PUT then succeeds at exactly the cap.
#[test]
fn pr399_r2_nonowner_lease_fenced_does_not_clear_owner() {
    let limits = StagingLimits::with_limits(100, 1 << 30, 3_600_000);
    let (_schema, owner, h) = setup_with_staging("pr399_r2_race_nonowner", limits);
    let job_a = "agent-r2-race-nonowner";
    let (node_a, epoch_a, seq_a) = boot_golden_on(&owner, &h, "node-r2-race-a", job_a);
    let mut client_a = node_client(&h, &node_a, job_a, epoch_a, seq_a);

    let body60 = vec![0x71_u8; 60];
    let d60 = put_blob_ok(&mut client_a, &body60, "A 60B PUT");

    // B is fully enrolled with a current boot beat but owns no job.
    let (node_b, _spec_b) = enroll_r2_boot(&owner, &h, &[0x11; 32], "node-r2-race-b", [0x45; 32]);
    // enroll consumed seq 0 and the boot beat seq 1; B's next request is 2.
    let b_seq = 2u64;
    let fenced = h.post(
        &node_b,
        "/node/v1/cas/have",
        b_seq,
        &wire_json::to_vec(&json!({
            "job_id": job_a,
            "lease_epoch": epoch_a,
            "digests": [d60.to_string()]
        })),
    );
    assert_r2_refusal(&fenced, &node_b, b_seq, Refusal::LeaseFenced);

    // A's entry (node A, job A, epoch 1, 60 bytes) survives B's exact-miss clear.
    let body50 = vec![0x72_u8; 50];
    put_blob_refused(&mut client_a, &body50, Refusal::TooLarge);

    let body40 = vec![0x73_u8; 40];
    put_blob_ok(&mut client_a, &body40, "A 40B after B fenced probe");
}

// --- PR#399 R3 author regression suite: the six mandated R3 E2E scenarios
// (physical-chunk self-heal, cross-job checkpoint provenance, chunked
// bundle/tail recovery, diamond depth bypass over HTTP, generation-scoped
// budget retire/dedup, distinct 409 idempotency_conflict). ---

/// Uploads an arbitrary payload as a chunked blob through the golden
/// client and returns `(logical digest, logical size, raw index bytes)`.
/// Unlike [`upload_and_verify_chunked_blob`] it leaves reconstruction to the
/// caller (used by the cross-job recovery test with a second client).
fn upload_chunked_payload(
    client: &mut NodeClient<'_>,
    local: &Store,
    mut payload: &[u8],
) -> (Digest, u64, Vec<u8>) {
    let stored = local
        .put_blob(NS_BLOB, &mut payload)
        .expect("local chunked put");
    assert!(
        stored.chunked,
        "payload must exceed the single-chunk threshold"
    );
    let raw_idx = local
        .read_chunk_index_bytes(&stored.digest)
        .expect("raw chunk idx");
    let idx = ChunkIndex::decode(&raw_idx).expect("decode idx");
    for chunk in &idx.chunks {
        let cbytes = local.read(&chunk.id).expect("read chunk bytes");
        let reply = client.put_object(&chunk.id, CasObjectKind::Chunk, &cbytes);
        assert_eq!(
            reply.status,
            200,
            "chunk PUT {}: {}",
            chunk.id,
            reply.json()
        );
        reply.verify(&node_id(), &boot_id(), client.seq - 1);
        // `stored` may be false for a clean dedup hit when two payloads share
        // FastCDC prefix chunks; status + signature are the upload contract.
        CasObjectPutResponse::parse(&reply.body).expect("chunk put ack");
    }
    let put_idx = client.put_object(&stored.digest, CasObjectKind::ChunkIndex, &raw_idx);
    assert_eq!(put_idx.status, 200, "index PUT: {}", put_idx.json());
    reply_verify_golden(client, &put_idx);
    assert!(CasObjectPutResponse::parse(&put_idx.body).unwrap().stored);
    (stored.digest, stored.size, raw_idx)
}

/// Verifies a golden-client reply at the seq the client just consumed.
fn reply_verify_golden(client: &NodeClient<'_>, reply: &Reply) {
    reply.verify(&node_id(), &boot_id(), client.seq - 1);
}

/// R3 F1d E2E (brief 3.3.1): corrupt a PHYSICAL chunk object on disk while
/// keeping its read-only 0444 mode. `have` reports the logical file and the
/// victim chunk missing (verification uses Keep-damage reads); the replacement
/// chunk PUT repairs the corrupt inode atomically via
/// `put_or_repair_bytes` (`stored:true`); the stored index verifies, HTTP
/// reconstruction is byte-exact, and the checkpoint commits one row with a
/// `refs.journal` append.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r3_physical_chunk_corruption_repair_then_checkpoint() {
    let job_id = "agent-r3-repair-01";
    let (schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden("pr399_r3_chunk_repair", "node-r3-repair", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let (_local_scratch, local) = Scratch::open_store("r3-repair-client");
    let payload = deterministic_large_blob(4_718_592);
    let (f_digest, _f_size, raw_idx) = upload_chunked_payload(&mut client, &local, &payload);
    let idx = ChunkIndex::decode(&raw_idx).expect("decoded index");

    // Corrupt one physical chunk object in the gateway CAS: flip a byte and
    // restore the 0444 mode so the repair must rename over a read-only inode.
    let gw_cas = Store::open(h.cas_dir.clone()).expect("gateway CAS handle");
    let victim = &idx.chunks[0];
    let victim_path = gw_cas.object_path(&victim.id);
    assert!(victim_path.is_file(), "chunk object at {victim_path:?}");
    flip_first_byte_readonly(&victim_path, u64::from(victim.len));
    assert!(
        gw_cas.verify(&victim.id).is_err(),
        "corrupt physical chunk must fail the verifying read"
    );

    // `have` must not advertise the damaged graph: both the logical file
    // (index+chunks verification) and the victim chunk are missing.
    let have = client.post_have(&[f_digest.to_string(), victim.id.to_string()]);
    assert!(
        have.have.is_empty(),
        "corrupt graph must not be advertised have: {:?}",
        have.have
    );
    assert!(have.missing.contains(&f_digest.to_string()));
    assert!(have.missing.contains(&victim.id.to_string()));

    // Replacement PUT of the good chunk bytes self-heals the physical object.
    let good_chunk = local.read(&victim.id).expect("good chunk bytes");
    let repair_seq = client.seq;
    let repair = client.put_object(&victim.id, CasObjectKind::Chunk, &good_chunk);
    assert_eq!(repair.status, 200, "repair PUT: {}", repair.json());
    repair.verify(&node_id(), &boot_id(), repair_seq);
    let ack = CasObjectPutResponse::parse(&repair.body).expect("repair ack");
    assert!(
        ack.stored,
        "corrupt 0444 chunk must be atomically repaired (stored=true)"
    );
    assert_eq!(ack.bytes, u64::from(victim.len));
    gw_cas.verify(&victim.id).expect("repaired chunk verifies");
    gw_cas
        .verify_stored_chunk_index(&f_digest)
        .expect("stored chunk index verifies after repair");

    // have + strict kind-less GET reconstruction are byte-exact.
    let have2 = client.post_have(&[f_digest.to_string()]);
    assert_eq!(have2.have, vec![f_digest.to_string()]);
    verify_chunked_download(&mut client, &f_digest, &raw_idx, &payload);

    // A snapshot pinning the repaired file plus a marker blob commits.
    let marker_note = b"r3 repair checkpoint marker";
    let note_digest = sha256_of(marker_note);
    let built = build_snapshot(
        &local,
        vec![
            TreeEntry::file(b"note.txt".to_vec(), &note_digest, marker_note.len() as u64),
            TreeEntry::file(b"weights.bin".to_vec(), &f_digest, payload.len() as u64),
        ],
        "r3 repair ok",
    );
    let snap_plan: Vec<PublishObject> = vec![
        (note_digest, CasObjectKind::Blob, marker_note.to_vec()),
        (built.tree_digest, CasObjectKind::Tree, built.tree_bytes),
        (
            built.snap_digest.clone(),
            CasObjectKind::Snapshot,
            built.snap_bytes,
        ),
    ];
    publish_golden_plan(&mut client, &snap_plan);

    let resp = post_checkpoint_ok(
        &mut client,
        &checkpoint_json(
            epoch,
            1,
            built.snap_digest.to_string(),
            "evt-r3-repair-1",
            "idem-r3-repair-1",
            &json!({ "reason": "turn_end" }),
        ),
        "repair checkpoint",
        "ckpt ack",
    );
    assert!(!resp.dedup);

    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(rows, 1, "the repaired graph commits exactly one checkpoint");

    // F2b: the gateway appended the matching refs.journal transition.
    let journal = gw_cas.read_ref_journal().expect("read refs.journal");
    assert!(
        !journal.is_empty(),
        "a committed checkpoint must append refs.journal"
    );
    let last = journal.last().unwrap();
    assert_eq!(last.new_snapshot, built.snap_digest);
    assert_eq!(last.kind, "wip");
    assert!(last.seq >= 1);
    assert!(!last.project.is_empty() && !last.name.is_empty());
}

/// R3 F5a E2E (brief 3.3.2): Job B holds a valid lease but never uploaded
/// anything. Its checkpoint naming Job A's snapshot (with embedded parent
/// lineage), explicit parent, bundle and tail is rejected with a signed 400
/// BEFORE any SQL commit: zero rows for B and the table stays empty (A never
/// checkpointed). B's `have` sees every A digest missing and B's GET of A's
/// secret is a signed 404; B's own uploaded closure still checkpoints 200,
/// proving the denial is graph-scoped provenance rather than a broken lease.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r3_cross_job_checkpoint_escalation_denied_zero_rows() {
    let (schema, owner, h) = setup("pr399_r3_escalation");
    let job_a = "agent-r3-esc-a";
    let job_b = "agent-r3-esc-b";

    // ---- A: golden producer with parent lineage + secret + bundle/tail ----
    let (node_a, epoch_a, seq_a) = boot_golden_on(&owner, &h, "node-r3-esc-a", job_a);
    let mut client_a = node_client(&h, &node_a, job_a, epoch_a, seq_a);

    let (_a_scratch, local_a) = Scratch::open_store("r3-esc-a");
    let parent_blob = b"parent-turn-workspace";
    let parent_blob_d = sha256_of(parent_blob);
    let parent_built = build_snapshot(
        &local_a,
        vec![TreeEntry::file(
            b"parent.txt".to_vec(),
            &parent_blob_d,
            parent_blob.len() as u64,
        )],
        "turn parent",
    );

    let secret = b"a-secret-cross-job-payload";
    let secret_d = sha256_of(secret);
    let bundle = b"a-context-bundle-bytes";
    let bundle_d = sha256_of(bundle);
    let tail = b"a-transcript-tail-bytes";
    let tail_d = sha256_of(tail);

    let child_tree = Tree::from_entries(vec![TreeEntry::file(
        b"secret.txt".to_vec(),
        &secret_d,
        secret.len() as u64,
    )])
    .expect("child tree");
    let child_tree_bytes = child_tree.encode().expect("encode child tree");
    let child_tree_d = local_a.put_tree(&child_tree).expect("put child tree");
    let child_snap = Snapshot {
        tree: child_tree_d.clone(),
        parents: vec![parent_built.snap_digest.clone()],
        commit_body: b"turn child\n".to_vec(),
    };
    let child_snap_bytes = child_snap.encode().expect("encode child snap");
    let child_snap_d = local_a
        .put_merkle_snapshot(&child_snap)
        .expect("put child snap");

    let a_plan: Vec<PublishObject> = vec![
        (
            parent_blob_d.clone(),
            CasObjectKind::Blob,
            parent_blob.to_vec(),
        ),
        (
            parent_built.tree_digest.clone(),
            CasObjectKind::Tree,
            parent_built.tree_bytes,
        ),
        (
            parent_built.snap_digest.clone(),
            CasObjectKind::Snapshot,
            parent_built.snap_bytes,
        ),
        (secret_d.clone(), CasObjectKind::Blob, secret.to_vec()),
        (bundle_d.clone(), CasObjectKind::Blob, bundle.to_vec()),
        (tail_d.clone(), CasObjectKind::Blob, tail.to_vec()),
        (child_tree_d.clone(), CasObjectKind::Tree, child_tree_bytes),
        (
            child_snap_d.clone(),
            CasObjectKind::Snapshot,
            child_snap_bytes,
        ),
    ];
    publish_golden_plan(&mut client_a, &a_plan);

    // ---- B: enrolled node with its own valid lease, zero uploads ----
    let (node_b, epoch_b, seq_b) =
        boot_r2_granted(&owner, &h, &[0x33; 32], "node-r3-esc-b", [0x47; 32], job_b);
    let mut client_b = node_client(&h, &node_b, job_b, epoch_b, seq_b);

    // B's escalation checkpoint names every A digest (snapshot, embedded +
    // explicit parent, tree/file via closure, bundle, tail).
    let esc_body = checkpoint_json(
        epoch_b,
        1,
        child_snap_d.to_string(),
        "evt-r3-esc-bad",
        "idem-r3-esc-bad",
        &json!({
            "parent_snapshot": parent_built.snap_digest.to_string(),
            "context_bundle_digest": bundle_d.to_string(),
            "transcript_tail_digest": tail_d.to_string(),
            "reason": "manual",
        }),
    );
    let (esc_seq, esc_reply) = client_b.post_checkpoint(&esc_body);
    assert_r2_refusal(&esc_reply, &node_b, esc_seq, Refusal::BadRequest);

    let mut admin = admin_client(&schema);
    let b_rows = count_checkpoint_rows(&mut admin, job_b);
    assert_eq!(b_rows, 0, "the escalation must commit zero B rows");
    let total_rows = count_all_checkpoint_rows(&mut admin);
    assert_eq!(
        total_rows, 0,
        "A never checkpointed and B's escalation was rejected: table empty"
    );

    // B's have batch sees none of A's digests.
    let a_digests: Vec<String> = [
        &child_snap_d,
        &parent_built.snap_digest,
        &child_tree_d,
        &parent_built.tree_digest,
        &secret_d,
        &parent_blob_d,
        &bundle_d,
        &tail_d,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    // B GETs A's secret through its own lease -> signed 404 not_found.
    assert_cross_job_denied(&mut client_b, &a_digests, &secret_d, "B");

    // Positive control: B's own uploaded closure verifies and checkpoints.
    let (_b_scratch, local_b) = Scratch::open_store("r3-esc-b");
    let b_secret = b"b-own-r3-private";
    let b_d = put_blob_ok(&mut client_b, b_secret, "B own PUT");
    let have_own = client_b.post_have(&[b_d.to_string()]);
    assert_eq!(have_own.have, vec![b_d.to_string()]);
    assert_get_bytes_ok(&mut client_b, &b_d, b_secret.as_slice(), "B own GET");
    // A successful 200 GET is unsigned `application/octet-stream`; exact
    // body equality is the reconstruction proof (error answers are signed).

    let b_built = build_snapshot(
        &local_b,
        vec![TreeEntry::file(
            b"b.txt".to_vec(),
            &b_d,
            b_secret.len() as u64,
        )],
        "b own checkpoint",
    );
    put_tree_snapshot_pair(&mut client_b, &b_built, "B");
    let (bck_seq, bck) = client_b.post_checkpoint(&checkpoint_json(
        epoch_b,
        1,
        b_built.snap_digest.to_string(),
        "evt-r3-esc-b-own",
        "idem-r3-esc-b-own",
        &json!({}),
    ));
    assert_eq!(bck.status, 200, "B own checkpoint: {}", bck.json());
    bck.verify(&node_b.node_id, &node_b.boot_id, bck_seq);
    let b_rows_after = count_checkpoint_rows(&mut admin, job_b);
    assert_eq!(b_rows_after, 1, "B's own valid checkpoint commits one row");
}

/// R3 F5b E2E (brief 3.3.3): the `context_bundle_digest` and
/// `transcript_tail_digest` columns are themselves >4 MiB CHUNKED blobs
/// (not small plain blobs). A publishes both chunked files and checkpoints
/// with the columns; child C with `recovered_from_job_id = A` gets the SQL
/// checkpoint roots, and the standalone-blob closure expansion authorizes
/// the raw index AND every chunk: C's `have` covers the exact requested set
/// and kind-less GETs reconstruct both payloads byte-for-byte.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r3_recovered_chunked_bundle_and_tail_byte_exact() {
    let (_schema, owner, h) = setup("pr399_r3_chunked_recovery");
    let job_a = "agent-r3-rec-a";
    let job_c = "agent-r3-rec-c";

    let (node_a, epoch_a, seq_a) = boot_golden_on(&owner, &h, "node-r3-rec-a", job_a);
    let mut client_a = node_client(&h, &node_a, job_a, epoch_a, seq_a);

    let (_a_scratch, local_a) = Scratch::open_store("r3-rec-a");
    let bundle_payload = deterministic_large_blob(5_000_000);
    let (bundle_d, bundle_size, raw_bundle_idx) =
        upload_chunked_payload(&mut client_a, &local_a, &bundle_payload);
    assert!(bundle_size > 4 * 1024 * 1024);
    let tail_payload = deterministic_large_blob(4_800_000);
    let (tail_d, tail_size, raw_tail_idx) =
        upload_chunked_payload(&mut client_a, &local_a, &tail_payload);
    assert!(tail_size > 4 * 1024 * 1024);

    // A's snapshot pins one small marker file; the chunked bundle/tail ride
    // the checkpoint columns under test.
    let marker = b"r3-recovery-marker";
    let marker_d = sha256_of(marker);
    let (built_a, a_plan) =
        build_single_file_plan(&local_a, b"marker.txt", marker, "r3 chunked recovery A");
    publish_golden_plan(&mut client_a, &a_plan);

    let resp_a = post_checkpoint_ok(
        &mut client_a,
        &checkpoint_json(
            epoch_a,
            1,
            built_a.snap_digest.to_string(),
            "evt-r3-rec-a-1",
            "idem-r3-rec-a-1",
            &json!({
                "context_bundle_digest": bundle_d.to_string(),
                "transcript_tail_digest": tail_d.to_string(),
                "reason": "periodic",
            }),
        ),
        "A checkpoint with chunked bundle/tail",
        "A ckpt ack",
    );
    assert!(!resp_a.dedup);

    // ---- Child C recovers A via the spec parent link ----
    let (node_c, epoch_c, seq_c) = boot_r2_granted_extra(
        &owner,
        &h,
        &[0x44; 32],
        "node-r3-rec-c",
        [0x48; 32],
        job_c,
        &json!({"recovered_from_job_id": job_a}),
    );
    let mut client_c = node_client(&h, &node_c, job_c, epoch_c, seq_c);

    let bundle_idx = ChunkIndex::decode(&raw_bundle_idx).expect("bundle idx");
    let tail_idx = ChunkIndex::decode(&raw_tail_idx).expect("tail idx");
    let mut want: Vec<String> = vec![
        bundle_d.to_string(),
        tail_d.to_string(),
        built_a.snap_digest.to_string(),
        built_a.tree_digest.to_string(),
        marker_d.to_string(),
    ];
    want.extend(bundle_idx.chunks.iter().map(|c| c.id.to_string()));
    want.extend(tail_idx.chunks.iter().map(|c| c.id.to_string()));
    // The two deterministic payloads can share FastCDC prefix chunks.
    want.sort();
    want.dedup();

    let have_c = client_c.post_have(&want);
    assert!(
        have_c.missing.is_empty(),
        "C must see index + every chunk of both chunked recovery columns: missing={:?}",
        have_c.missing
    );
    let mut got_have = have_c.have.clone();
    got_have.sort();
    assert_eq!(
        got_have, want,
        "C's have set must equal the requested A graph"
    );

    // Exact-body marker GET as C (200 GETs are unsigned octet-stream).
    assert_get_bytes_ok(&mut client_c, &marker_d, marker, "C GET marker");

    // Both >4 MiB chunked columns: raw index GET + every chunk GET +
    // byte-for-byte reconstruction in a fresh destination store.
    verify_chunked_download(&mut client_c, &bundle_d, &raw_bundle_idx, &bundle_payload);
    verify_chunked_download(&mut client_c, &tail_d, &raw_tail_idx, &tail_payload);

    // The recovery child's own checkpoint is accepted under its lease.
    let c_blob = b"c-recovered-work";
    let c_d = put_blob_ok(&mut client_c, c_blob, "C own PUT");
    let (_c_scratch, local_c) = Scratch::open_store("r3-rec-c");
    let c_built = build_snapshot(
        &local_c,
        vec![TreeEntry::file(
            b"c.txt".to_vec(),
            &c_d,
            c_blob.len() as u64,
        )],
        "c after recovery",
    );
    put_tree_snapshot_pair(&mut client_c, &c_built, "C");
    post_checkpoint_ok(
        &mut client_c,
        &checkpoint_json(
            epoch_c,
            1,
            c_built.snap_digest.to_string(),
            "evt-r3-rec-c-1",
            "idem-r3-rec-c-1",
            &json!({}),
        ),
        "C own checkpoint after recovery",
        "parse CheckpointResponse",
    );
}

/// R3 F4 E2E (brief 3.3.4 diamond half): the diamond DAG whose shared
/// subtree is first memoized through the shallow branch (T at depth 1 with
/// height 100) and revisited through a deep branch reaching T at depth 31
/// (31 + 100 = 131 > 128) is rejected over HTTP even though a naive
/// visited-set skip would accept it. All 134 objects are client-published,
/// so the refusal is the depth+height rule and zero rows commit.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r3_diamond_depth_bypass_over_http_rejected() {
    let job_id = "agent-r3-diamond-01";
    let (schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden("pr399_r3_diamond", "node-r3-diamond", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let (snap_d, plan) = build_diamond_plan(100, 30, "http");
    publish_golden_plan(&mut client, &plan);
    let (ck_seq, ck) = client.post_checkpoint(&checkpoint_json(
        epoch,
        1,
        snap_d.to_string(),
        "evt-r3-diamond-1",
        "idem-r3-diamond-1",
        &json!({}),
    ));
    ck.assert_refused(Refusal::BadRequest, ck_seq);

    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(
        rows, 0,
        "the diamond depth-bypass checkpoint must not commit"
    );
}

/// R3 F3 E2E (brief 3.3.5): exact-digest retirement frees only Turn 1's
/// closure when its checkpoint commits; a concurrent/next-turn object B
/// staged before the commit stays charged (observable through a lowered
/// per-job cap: an over-cap probe is 413, the exact remaining headroom fits
/// 200); a deduplicated replay of Turn 1's checkpoint returns `dedup:true`,
/// appends no row and performs NO retirement, so the next-turn charges still
/// fill the cap and one more byte is 413.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r3_budget_next_turn_survives_checkpoint_and_dedup_replay() {
    const B_LEN: u64 = 200;
    const CAP: u64 = 4096;
    // Build Turn 1's closure in a private store first and sum the exact wire
    // bytes so the fixed cap has verified margins for the accounting probes.
    let (_t1_scratch, t1_local) = Scratch::open_store("r3-budget-t1");
    let t1_blob = b"turn-one-workspace-payload";
    let (t1_built, t1_plan) = build_single_file_plan(&t1_local, b"ws.txt", t1_blob, "turn one");
    let t1_bytes: u64 = t1_plan.iter().map(|(_, _, bytes)| bytes.len() as u64).sum();

    assert!(
        t1_bytes + B_LEN <= CAP,
        "test geometry must fit the lowered cap: t1={t1_bytes}"
    );
    let limits = StagingLimits::with_limits(CAP, 1 << 30, 3_600_000);
    let job_id = "agent-r3-budget-01";
    let (schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden_staging("pr399_r3_budget_retire", limits, "node-r3-budget", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    // Turn 1's closure uploads accumulate committed-staged charges.
    publish_golden_plan(&mut client, &t1_plan);

    // A concurrent/next-turn object B is already staged before Turn 1's
    // checkpoint; its digest is outside Turn 1's pinned graph.
    let b_body = vec![0x51_u8; usize::try_from(B_LEN).expect("B_LEN fits usize")];
    put_blob_ok(&mut client, &b_body, "B PUT");

    // Turn 1 commits and retires exactly its own graph digests.
    let ck_body = checkpoint_json(
        epoch,
        1,
        t1_built.snap_digest.to_string(),
        "evt-r3-budget-t1",
        "idem-r3-budget-t1",
        &json!({}),
    );
    let ck_resp = post_checkpoint_ok(&mut client, &ck_body, "Turn 1 checkpoint", "ckpt ack");
    assert!(!ck_resp.dedup);

    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(rows, 1);

    // Only B's 200 bytes remain charged: a probe of CAP-B+1 overflows...
    let over_len = CAP - B_LEN + 1;
    let over_body = vec![0x52_u8; usize::try_from(over_len).expect("over_len fits usize")];
    put_blob_refused(&mut client, &over_body, Refusal::TooLarge);

    // ...and the exact remaining headroom (CAP-B) fits at the cap boundary.
    let exact_len = CAP - B_LEN;
    let exact_body = vec![0x53_u8; usize::try_from(exact_len).expect("exact_len fits usize")];
    let exact_d = sha256_of(&exact_body);
    let exact_seq = client.seq;
    let exact = client.put_object(&exact_d, CasObjectKind::Blob, &exact_body);
    assert_eq!(exact.status, 200, "exact-cap PUT: {}", exact.json());
    exact.verify(&node_id(), &boot_id(), exact_seq);
    assert!(CasObjectPutResponse::parse(&exact.body).unwrap().stored);

    // Dedup replay of Turn 1: dedup=true, no second row, and the handler's
    // dedup arm skips retirement entirely.
    let re_resp = post_checkpoint_ok(&mut client, &ck_body, "dedup replay", "replay ack");
    assert!(re_resp.dedup);
    let rows2 = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(rows2, 1, "dedup replay must not insert another row");

    // B (200) + exact probe (3896) still equal the cap: one more byte is 413,
    // proving neither the Turn-1 retire nor the replay freed next-turn bytes.
    let one = b"x";
    put_blob_refused(&mut client, one, Refusal::TooLarge);
}

/// R3 F6 E2E (brief 3.3.6): reusing a checkpoint idempotency key with
/// drifted snapshot metadata reaches the SQL `idempotency_conflict` arm and the
/// gateway answers a signature-verified HTTP 409 `idempotency_conflict`
/// (distinct from the generic 400). The original row is untouched and a
/// faithful retry of the original submission still returns `dedup:true`.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r3_idempotency_conflict_returns_409_signed() {
    let job_id = "agent-r3-idem-01";
    let (schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden("pr399_r3_idem_conflict", "node-r3-idem", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let (_idem_scratch, idem_local) = Scratch::open_store("r3-idem");

    // Original Turn-1 checkpoint graph.
    let blob1 = b"idem-original-payload";
    let built1 = publish_single_file_closure(
        &mut client,
        &idem_local,
        b"a.txt",
        blob1,
        "idem version one",
    );

    let first_body = checkpoint_json(
        epoch,
        1,
        built1.snap_digest.to_string(),
        "evt-r3-idem-1",
        "idem-r3-conflict-key",
        &json!({ "reason": "manual" }),
    );
    let first_resp = post_checkpoint_ok(&mut client, &first_body, "first checkpoint", "first ack");
    assert!(!first_resp.dedup);

    // Drifted graph for the SAME key/turn: a different snapshot closure.
    let blob2 = b"idem-drifted-payload-different";
    let built2 = publish_single_file_closure(
        &mut client,
        &idem_local,
        b"b.txt",
        blob2,
        "idem version two drifted",
    );

    let drift_body = checkpoint_json(
        epoch,
        1,
        built2.snap_digest.to_string(),
        "evt-r3-idem-1",
        "idem-r3-conflict-key",
        &json!({ "reason": "manual" }),
    );
    let (conflict_seq, conflict) = client.post_checkpoint(&drift_body);
    conflict.assert_refused(Refusal::IdempotencyConflict, conflict_seq);

    // Exactly the original row remains (the conflict arm inserts nothing).
    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(rows, 1);
    let stored_snap = query_string(
        &mut admin,
        "select snapshot_digest from spawn_remote_checkpoints where job_id = $1",
        &[&job_id],
    );
    assert_eq!(stored_snap, built1.snap_digest.to_string());

    // A faithful retry of the original submission is the dedup path (200).
    let retry_resp = post_checkpoint_ok(&mut client, &first_body, "faithful retry", "retry ack");
    assert!(retry_resp.dedup);
}

// ===========================================================================
// PR#399 R4 Fix 1 — exact checkpoint <-> expand_root_closure provenance
// symmetry. The three attacks all exploit the same gap: the checkpoint-time
// gate walked only the snapshot's direct parent trees while the post-commit
// ledger-root authorization expands the FULL recursive lineage, so a job
// could commit a graph that transitively pins another job's objects and then
// read them through the committed root closure.
// ===========================================================================

/// Job A's private victim graph: `snap_a` pins `tree_a` containing
/// `secret.txt` -> `secret_d`. A enrolls, is granted, publishes every object
/// through its own lease and commits a successful baseline checkpoint (with
/// a positive self-GET). The returned digests are the ones an attacking
/// Job B must never reach after an R4 rejection.
struct R4VictimA {
    snapshot: Digest,
    tree: Digest,
    secret: Digest,
}

/// R4 plan publisher for a non-fixture node. The R4 attack nodes are built
/// with `r2_node_signer`, which derives a DISTINCT node id (sharing only the
/// fixture boot id); unlike [`publish_golden_plan`], which verifies every
/// ack against the hardcoded fixture `node_id()`/`boot_id()`, this verifies
/// each signed PUT response against the client's own `(node_id, boot_id, seq)`
/// RequestId — the same identity discipline as the R2 three-node test.
fn publish_r4_plan(client: &mut NodeClient<'_>, plan: &[PublishObject]) {
    for (digest, kind, bytes) in plan {
        let seq = client.seq;
        let reply = client.put_object(digest, *kind, bytes);
        assert_eq!(
            reply.status,
            200,
            "publish {kind:?} {digest}: {}",
            reply.json()
        );
        reply.verify(&client.signer.node_id, &client.signer.boot_id, seq);
    }
}

fn setup_r4_victim_a(owner: &PostgresStore, h: &Harness, tag: &str) -> R4VictimA {
    let job_a = format!("agent-r4-{tag}-a");
    let node_a = signer();
    let (spec_a, mut seq_a) = enroll_and_beat_agent(
        owner,
        h,
        &node_a,
        &v("node_pubkey_b64u"),
        &format!("node-r4-{tag}-a"),
    );
    let epoch_a = grant_agent_job(owner, h, &node_a, &spec_a, &mut seq_a, &job_a);
    let mut client_a = node_client(h, &node_a, &job_a, epoch_a, seq_a);

    let (_a_scratch, local_a) = Scratch::open_store(&format!("r4-{tag}-a"));
    let secret = format!("job-a-r4-{tag}-secret-payload");
    let secret_bytes = secret.into_bytes();
    let secret_d = sha256_of(&secret_bytes);
    let (built, plan) = build_single_file_plan(
        &local_a,
        b"secret.txt",
        &secret_bytes,
        &format!("r4 {tag} A victim root"),
    );
    publish_golden_plan(&mut client_a, &plan);

    let ck_body = checkpoint_json(
        epoch_a,
        1,
        built.snap_digest.to_string(),
        format!("evt-r4-{tag}-a-1"),
        format!("idem-r4-{tag}-a-1"),
        &json!({ "reason": "manual" }),
    );
    post_checkpoint_ok(
        &mut client_a,
        &ck_body,
        "A baseline checkpoint",
        "parse CheckpointResponse",
    );

    // Positive control: the legitimate owner reads its own secret. A 200
    // object GET is unsigned `application/octet-stream` (see NodeClient::
    // get_object), so body equality is the integrity check here; only error
    // answers (e.g. the signed 404s asserted in assert_r4_b_denied) carry
    // Spawn-Primary-* signature headers.
    assert_get_bytes_ok(
        &mut client_a,
        &secret_d,
        secret_bytes.as_slice(),
        "A own GET secret",
    );

    R4VictimA {
        snapshot: built.snap_digest,
        tree: built.tree_digest,
        secret: secret_d,
    }
}

/// Shared R4 attack aftermath: B's rejected checkpoint committed zero rows
/// (the table holds only A's baseline row), and B's `have`/GET cannot reach
/// A's snapshot, tree or secret file through its own lease.
fn assert_r4_b_denied(
    schema: &TestSchema,
    client_b: &mut NodeClient<'_>,
    job_b: &str,
    victim: &R4VictimA,
) {
    let mut admin = admin_client(schema);
    let b_rows = count_checkpoint_rows(&mut admin, job_b);
    assert_eq!(
        b_rows, 0,
        "the R4 attack checkpoint must commit zero B rows"
    );
    let total_rows = count_all_checkpoint_rows(&mut admin);
    assert_eq!(
        total_rows, 1,
        "only A's baseline checkpoint may exist after the rejected attack"
    );

    let denied: Vec<String> = vec![
        victim.snapshot.to_string(),
        victim.tree.to_string(),
        victim.secret.to_string(),
    ];
    let have_b = client_b.post_have(&denied);
    assert!(
        have_b.have.is_empty(),
        "B must not see A's snapshot/tree/secret: {:?}",
        have_b.have
    );
    assert_eq!(have_b.missing.len(), denied.len());

    for digest in [&victim.snapshot, &victim.secret] {
        let get_seq = client_b.seq;
        let reply = client_b.get_object(digest);
        assert_eq!(
            reply.status,
            404,
            "B GET victim digest {digest} must be 404: {}",
            String::from_utf8_lossy(&reply.body)
        );
        assert_eq!(reply.json()["error"], "not_found");
        reply.verify(&client_b.signer.node_id, &client_b.signer.boot_id, get_seq);
    }
}

/// Positive control after an R4 rejection: B's lease and grant are healthy
/// and a clean snapshot with no victim lineage checkpoints and commits one
/// B row.
fn r4_b_clean_checkpoint_ok(
    client_b: &mut NodeClient<'_>,
    local_b: &Store,
    tag: &str,
    job_b: &str,
    schema: &TestSchema,
) {
    let payload = format!("b-r4-{tag}-clean-payload");
    let (built, plan) = build_single_file_plan(
        local_b,
        b"b-clean.txt",
        payload.as_bytes(),
        &format!("r4 {tag} B clean control"),
    );
    publish_r4_plan(client_b, &plan);

    let ck_body = checkpoint_json(
        client_b.epoch,
        2,
        built.snap_digest.to_string(),
        format!("evt-r4-{tag}-b-clean"),
        format!("idem-r4-{tag}-b-clean"),
        &json!({ "reason": "manual" }),
    );
    post_checkpoint_ok(
        client_b,
        &ck_body,
        "B clean control checkpoint after R4 rejection",
        "parse CheckpointResponse",
    );

    let mut admin = admin_client(schema);
    let b_rows = count_checkpoint_rows(&mut admin, job_b);
    assert_eq!(b_rows, 1, "B's clean control commits exactly one row");
}

/// R4 regression 1: a 3-hop ancestor chain uploaded by B
/// (`snap_B3 -> snap_B2 -> snap_B1 -> snap_A` where `snap_A` is Job A's
/// private root) is rejected on `POST /checkpoint` even though every B
/// chain digest is upload-observed. The full recursive provenance expansion
/// now reaches A's snapshot/tree/secret at gate time; zero B rows commit
/// and B's `have`/GET stay denied for `snap_A` and A's file.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r4_chain_three_hop_ancestor_escalation_denied() {
    let (schema, owner, h) = setup_max_rates("pr399_r4_chain");
    let victim = setup_r4_victim_a(&owner, &h, "chain");

    let node_b = r2_node_signer(&[0x51; 32]);
    let spec_b = enroll_r2_node(&owner, &h, &node_b, "node-r4-chain-b", [0x52; 32]);
    let mut seq_b = 2u64;
    let job_b = "agent-r4-chain-b";
    let epoch_b = grant_agent_job(&owner, &h, &node_b, &spec_b, &mut seq_b, job_b);
    let mut client_b = node_client(&h, &node_b, job_b, epoch_b, seq_b);

    let (_b_scratch, local_b) = Scratch::open_store("r4-chain-b");

    // Build B1 (parents=[snap_A]) -> B2 (parents=[snap_B1]) -> B3
    // (parents=[snap_B2]); each hop has its own B-owned file/tree/snapshot.
    let mut chain_plan: Vec<PublishObject> = Vec::new();
    let mut parent = victim.snapshot.clone();
    let mut snap_b3 = None;
    for hop in 1..=3u8 {
        let payload = format!("b-chain-hop-{hop}-payload");
        let blob_d = sha256_of(payload.as_bytes());
        let tree = Tree::from_entries(vec![TreeEntry::file(
            format!("hop{hop}.txt").into_bytes(),
            &blob_d,
            payload.len() as u64,
        )])
        .expect("hop tree");
        let tree_bytes = tree.encode().expect("encode hop tree");
        let tree_d = local_b.put_tree(&tree).expect("put hop tree");
        let snap = Snapshot {
            tree: tree_d.clone(),
            parents: vec![parent.clone()],
            commit_body: format!("b chain hop {hop}\n").into_bytes(),
        };
        let snap_bytes = snap.encode().expect("encode hop snapshot");
        let snap_d = local_b
            .put_merkle_snapshot(&snap)
            .expect("put hop snapshot");
        chain_plan.push((blob_d, CasObjectKind::Blob, payload.into_bytes()));
        chain_plan.push((tree_d, CasObjectKind::Tree, tree_bytes));
        chain_plan.push((snap_d.clone(), CasObjectKind::Snapshot, snap_bytes));
        parent = snap_d;
        snap_b3 = Some(parent.clone());
    }
    let snap_b3 = snap_b3.expect("three hops built");
    publish_r4_plan(&mut client_b, &chain_plan);

    // The attack checkpoint names only B3; the victim is reachable solely
    // through the recursive embedded lineage.
    let body = checkpoint_json(
        epoch_b,
        1,
        snap_b3.to_string(),
        "evt-r4-chain-bad",
        "idem-r4-chain-bad",
        &json!({ "reason": "manual" }),
    );
    let (ck_seq, reply) = client_b.post_checkpoint(&body);
    assert_r2_refusal(&reply, &node_b, ck_seq, Refusal::BadRequest);

    assert_r4_b_denied(&schema, &mut client_b, job_b, &victim);
    r4_b_clean_checkpoint_ok(&mut client_b, &local_b, "chain", job_b, &schema);
}

/// R4 regression 2: the explicit `parent_snapshot` request column names
/// `snap_B_fake`, a snapshot B uploaded with `parents: [snap_A]`. The old
/// gate inserted only the fake parent digest itself (upload-authorized) and
/// never expanded the request column's closure; the commit would persist it
/// as an authorized root and grant A. The fix expands the present parent's
/// full closure at gate time -> signed 400, zero B rows, B denied on A.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r4_explicit_parent_fake_embeds_victim_denied() {
    let (schema, owner, h) = setup_max_rates("pr399_r4_parent");
    let victim = setup_r4_victim_a(&owner, &h, "parent");

    let node_b = r2_node_signer(&[0x61; 32]);
    let spec_b = enroll_r2_node(&owner, &h, &node_b, "node-r4-parent-b", [0x62; 32]);
    let mut seq_b = 2u64;
    let job_b = "agent-r4-parent-b";
    let epoch_b = grant_agent_job(&owner, &h, &node_b, &spec_b, &mut seq_b, job_b);
    let mut client_b = node_client(&h, &node_b, job_b, epoch_b, seq_b);

    let (_b_scratch, local_b) = Scratch::open_store("r4-parent-b");

    // `snap_B_fake`: B's own tree but embedded parent = A's snapshot.
    let fake_payload = b"b-r4-parent-fake-file";
    let fake_blob_d = sha256_of(fake_payload);
    let fake_tree = Tree::from_entries(vec![TreeEntry::file(
        b"fake-parent.txt".to_vec(),
        &fake_blob_d,
        fake_payload.len() as u64,
    )])
    .expect("fake parent tree");
    let fake_tree_bytes = fake_tree.encode().expect("encode fake tree");
    let fake_tree_d = local_b.put_tree(&fake_tree).expect("put fake tree");
    let fake_snap = Snapshot {
        tree: fake_tree_d.clone(),
        parents: vec![victim.snapshot.clone()],
        commit_body: b"b fake parent embedding A\n".to_vec(),
    };
    let fake_snap_bytes = fake_snap.encode().expect("encode fake snapshot");
    let fake_snap_d = local_b
        .put_merkle_snapshot(&fake_snap)
        .expect("put fake snapshot");

    // B's legitimate main snapshot has a clean, victim-free closure.
    let main_payload = b"b-r4-parent-main-file";
    let (main_built, main_plan) =
        build_single_file_plan(&local_b, b"main.txt", main_payload, "r4 parent B main");

    let mut plan: Vec<PublishObject> = vec![
        (
            fake_blob_d.clone(),
            CasObjectKind::Blob,
            fake_payload.to_vec(),
        ),
        (fake_tree_d, CasObjectKind::Tree, fake_tree_bytes),
        (
            fake_snap_d.clone(),
            CasObjectKind::Snapshot,
            fake_snap_bytes,
        ),
    ];
    plan.extend(main_plan);
    publish_r4_plan(&mut client_b, &plan);

    let body = checkpoint_json(
        epoch_b,
        1,
        main_built.snap_digest.to_string(),
        "evt-r4-parent-bad",
        "idem-r4-parent-bad",
        &json!({
            "parent_snapshot": fake_snap_d.to_string(),
            "reason": "manual",
        }),
    );
    let (ck_seq, reply) = client_b.post_checkpoint(&body);
    assert_r2_refusal(&reply, &node_b, ck_seq, Refusal::BadRequest);

    assert_r4_b_denied(&schema, &mut client_b, job_b, &victim);
    r4_b_clean_checkpoint_ok(&mut client_b, &local_b, "parent", job_b, &schema);
}

/// R4 regression 3: `context_bundle_digest` is set to `snap_evil`, a
/// `spawn-snapshot-v1` B uploaded whose tree IS Job A's tree and whose
/// parent is A's snapshot. Recovery columns are opaque payloads and must
/// never decode as a Merkle root; the new type probe rejects the checkpoint
/// with signed 400, zero B rows, and B remains denied on A's graph.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r4_bundle_digest_masquerading_as_snapshot_denied() {
    let (schema, owner, h) = setup_max_rates("pr399_r4_bundle");
    let victim = setup_r4_victim_a(&owner, &h, "bundle");

    let node_b = r2_node_signer(&[0x71; 32]);
    let spec_b = enroll_r2_node(&owner, &h, &node_b, "node-r4-bundle-b", [0x72; 32]);
    let mut seq_b = 2u64;
    let job_b = "agent-r4-bundle-b";
    let epoch_b = grant_agent_job(&owner, &h, &node_b, &spec_b, &mut seq_b, job_b);
    let mut client_b = node_client(&h, &node_b, job_b, epoch_b, seq_b);

    let (_b_scratch, local_b) = Scratch::open_store("r4-bundle-b");

    // `snap_evil`: a snapshot envelope pointing at A's tree and A's
    // snapshot, published by B as the alleged context bundle.
    let evil_snap = Snapshot {
        tree: victim.tree.clone(),
        parents: vec![victim.snapshot.clone()],
        commit_body: b"b evil bundle masquerade\n".to_vec(),
    };
    let evil_bytes = evil_snap.encode().expect("encode evil snapshot");
    let evil_d = local_b
        .put_merkle_snapshot(&evil_snap)
        .expect("put evil snapshot");

    // B's clean main snapshot.
    let main_payload = b"b-r4-bundle-main-file";
    let (main_built, main_plan) =
        build_single_file_plan(&local_b, b"main.txt", main_payload, "r4 bundle B main");

    let mut plan: Vec<PublishObject> = vec![(evil_d.clone(), CasObjectKind::Snapshot, evil_bytes)];
    plan.extend(main_plan);
    publish_r4_plan(&mut client_b, &plan);

    let body = checkpoint_json(
        epoch_b,
        1,
        main_built.snap_digest.to_string(),
        "evt-r4-bundle-bad",
        "idem-r4-bundle-bad",
        &json!({
            "context_bundle_digest": evil_d.to_string(),
            "reason": "manual",
        }),
    );
    let (ck_seq, reply) = client_b.post_checkpoint(&body);
    assert_r2_refusal(&reply, &node_b, ck_seq, Refusal::BadRequest);

    assert_r4_b_denied(&schema, &mut client_b, job_b, &victim);
    r4_b_clean_checkpoint_ok(&mut client_b, &local_b, "bundle", job_b, &schema);
}

// --- PR#399 R5 author regression suite: full-lineage retire and the
// absent-root closure cache poison (P1-4 / P1-5), plus the upload cap gate
// unit coverage lives in the gateway crate's `cas_sync` unit module. ---

/// R5 P1-4: one job/lease publishes a clean self-contained 3-hop chain
/// C -> B -> A where every hop owns its own blob/tree/snapshot (9 objects).
/// Committing C must retire the UNION of the verified graph and the full
/// recursive provenance closure from the staging budget: the old
/// `graph.digests`-only retire recorded the oldest hop A only as a bare
/// grandparent digest, leaving A's tree and blob charged, so
/// `staging_charged_bytes` stayed positive. After the commit the ledger's
/// checkpoint roots take over authorization: the oldest A blob still GETs
/// its exact bytes through the re-expanded ledger closure.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r5_same_job_three_hop_chain_full_lineage_retire_zero_charge() {
    let (_schema, owner, h) = setup_max_rates("pr399_r5_chain_retire");
    let job_id = "agent-r5-chain-retire-01";
    let (node, epoch, seq) = boot_golden_on(&owner, &h, "node-r5-chain", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    // Build A (no parents), then B (parents=[A]), then C (parents=[B]);
    // each hop has a distinct payload/blob, tree and snapshot: 9 objects.
    let (_chain_scratch, local) = Scratch::open_store("r5-chain-nine");
    let mut plan: Vec<PublishObject> = Vec::new();
    // The exact V1 envelopes built below, retained for the test-side
    // canonical Git-OID projection parity assertion after the checkpoint.
    let mut chain_snaps: Vec<Snapshot> = Vec::new();
    let mut parent: Option<Digest> = None;
    let mut root_c: Option<Digest> = None;
    for (tag, hop) in [("a", 0u8), ("b", 1), ("c", 2)] {
        let payload = format!("r5-chain-{tag}-payload-{hop}");
        let payload_bytes = payload.into_bytes();
        let blob_d = sha256_of(&payload_bytes);
        let tree = Tree::from_entries(vec![TreeEntry::file(
            format!("hop-{tag}.txt").into_bytes(),
            &blob_d,
            payload_bytes.len() as u64,
        )])
        .expect("hop tree");
        let tree_bytes = tree.encode().expect("encode hop tree");
        let tree_d = local.put_tree(&tree).expect("put hop tree");
        let parents = parent.iter().cloned().collect::<Vec<Digest>>();
        let snap = Snapshot {
            tree: tree_d.clone(),
            parents,
            commit_body: format!("r5 chain hop {tag}\n").into_bytes(),
        };
        chain_snaps.push(snap.clone());
        let snap_bytes = snap.encode().expect("encode hop snapshot");
        let snap_d = local.put_merkle_snapshot(&snap).expect("put hop snapshot");
        plan.push((blob_d, CasObjectKind::Blob, payload_bytes));
        plan.push((tree_d, CasObjectKind::Tree, tree_bytes));
        plan.push((snap_d.clone(), CasObjectKind::Snapshot, snap_bytes));
        parent = Some(snap_d);
        if tag == "c" {
            root_c = parent.clone();
        }
    }
    let root_c = root_c.expect("chain root C built");
    assert_eq!(plan.len(), 9, "three hops x three objects");

    publish_golden_plan(&mut client, &plan);

    // Every one of the nine fresh objects moved its reservation into
    // committed-staged: the job entry must carry positive charge before the
    // checkpoint retirement.
    let charged_after_puts = h.gateway.staging_charged_bytes(job_id);
    assert!(
        charged_after_puts > 0,
        "nine committed PUTs must charge staging, got {charged_after_puts}"
    );

    // Commit C under the same lease. The R5 union retire frees all nine
    // digests (including A's tree at plan[1] and A's blob at plan[0]).
    let ck = post_checkpoint_ok(
        &mut client,
        &checkpoint_json(
            epoch,
            1,
            root_c.to_string(),
            "evt-r5-chain-c",
            "idem-r5-chain-c",
            &json!({}),
        ),
        "chain C checkpoint",
        "parse checkpoint response",
    );
    assert!(!ck.dedup, "the first C commit must not be a dedup replay");
    assert_eq!(ck.snapshot, root_c.to_string());
    assert_eq!(
        ck.tree_digest,
        plan[7].0.to_string(),
        "C's root tree is plan index 7"
    );

    assert_eq!(
        h.gateway.staging_charged_bytes(job_id),
        0,
        "full-lineage retire must empty (and remove) the job staging entry; \
         the old graph-only retire left A's tree+blob charged"
    );

    // The committed checkpoint's ledger roots now expose the whole chain.
    // The oldest hop A's blob (plan[0]) was retired from the process-local
    // upload set, so this GET proves the ledger closure takeover works and
    // the exact bytes survive.
    let (a_blob, _a_kind, a_bytes) = &plan[0];
    assert_get_bytes_ok(
        &mut client,
        a_blob,
        a_bytes,
        "oldest hop A blob must be reachable via the ledger closure",
    );

    // And C itself (the checkpoint root) round-trips its snapshot envelope.
    let (c_snap, _c_kind, c_bytes) = &plan[8];
    assert_get_bytes_ok(&mut client, c_snap, c_bytes, "checkpoint root C GET");

    // P1-3 end-to-end canonical Git-OID parity for a MULTI-HOP lineage:
    // before this checkpoint no snapshot rows existed in PG, so the handler
    // took the recursive projection branch (C -> B -> A) reading the
    // published envelopes from the gateway CAS. The SQL checkpoint path must
    // persist exactly the OID the shared projection functions compute
    // test-side from the same three V1 envelopes with parent OIDs in
    // first-parent order -- and not the historical
    // `substr(snapshot, 8, 40)` sha256-prefix default. This is the value the
    // refs.journal carries and DR reconcile matches against (see the host
    // d6_workspace R5 DR test for the replay half).
    // Project against the GATEWAY's CAS directory: all nine chain objects
    // (including the three blob payloads, published through the authenticated
    // PUT path into `h.cas_dir` rather than the builder-only `local` scratch
    // store) are landed there exactly as the handler's resolver read them.
    let gw_cas = Store::open(h.cas_dir.clone()).expect("open gateway CAS for OID parity");
    let mut oid_cache = GitOidCache::new();
    let oid_a = project_snapshot_oid(&gw_cas, &chain_snaps[0], &[], &mut oid_cache)
        .expect("project hop A canonical git oid");
    let oid_b = project_snapshot_oid(&gw_cas, &chain_snaps[1], &[oid_a], &mut oid_cache)
        .expect("project hop B canonical git oid");
    let oid_c = project_snapshot_oid(&gw_cas, &chain_snaps[2], &[oid_b], &mut oid_cache)
        .expect("project hop C canonical git oid");
    let c_row = owner
        .get_snapshot(&root_c.to_string())
        .expect("query persisted C snapshot row")
        .expect("checkpoint SQL must persist the C snapshot row");
    assert_eq!(
        c_row.git_oid,
        oid_c.to_hex(),
        "HTTP handler -> payload git_oid -> SQL persist must equal the \
         canonical multi-hop projection"
    );
    assert_ne!(
        c_row.git_oid,
        root_c.to_string()[7..47],
        "persisted git_oid must not be the sha256-hex-prefix fallback"
    );
}

/// R5 P1-5: a job spec embeds a chunked bundle root under
/// `checkpoint.context_bundle_digest`. The root is queried BEFORE any object
/// exists: the GET is a signed 404 and the failed standalone expansion must
/// not be cached as a poisoned singleton `{root}` closure (the pre-R5
/// `expand_root_closure` else branch returned `Ok({root})` for an absent
/// root and `closure_arc` cached it). The bundle is then published
/// OUT-OF-BAND directly into the gateway CAS directory (a host/other-process
/// land invisible to `JobGrants` and without any PUT-triggered cache
/// invalidation). A fresh expansion must find the auto-chunked index and
/// every chunk: the root GET serves the exact index bytes and every chunk
/// GET is 200 with the exact chunk hash. Under the old poisoned cache the
/// chunk GETs stayed signed 404 for the grant's lifetime.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r5_spec_root_absent_then_out_of_band_chunked_bundle_reexpands() {
    let (_schema, owner, h) = setup_max_rates("pr399_r5_poison_closure");

    // The same deterministic 4,718,592-byte payload the chunked round-trip
    // helper uses: `put_blob` auto-FastCDC-chunks it (> 4 MiB whole ceiling).
    let payload = deterministic_large_blob(4_718_592);
    let root = sha256_of(&payload);

    let job_id = "agent-r5-poison-closure-01";
    let extra = json!({
        "checkpoint": {
            "context_bundle_digest": root.to_string()
        }
    });
    let (node, epoch, seq) = boot_r2_on(
        &owner,
        &h,
        &[0x81; 32],
        "node-r5-poison",
        [0x82; 32],
        job_id,
        Some(&extra),
    );
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    // (1) The spec-declared bundle root has no object or chunk index yet:
    // the kind-less GET is a signed `404 not_found` verifying the r2 request.
    let pre_seq = client.seq;
    let pre = client.get_object(&root);
    assert_eq!(
        pre.status,
        404,
        "absent spec root must be 404: {}",
        pre.json()
    );
    assert_eq!(pre.json()["error"], "not_found");
    pre.verify(&node.node_id, &node.boot_id, pre_seq);

    // (2) Land the chunked bundle OUT-OF-BAND in the gateway's own CAS
    // directory, exactly as a host-side bundle publish would. This bypasses
    // the authenticated PUT handler, so neither the upload set nor any
    // closure invalidation is touched.
    let gw_cas = Store::open(h.cas_dir.clone()).expect("open gateway CAS out-of-band");
    let landed = gw_cas
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("out-of-band chunked put");
    assert_eq!(
        landed.digest, root,
        "out-of-band land must address the spec root"
    );
    assert!(
        landed.chunked,
        "the 4,718,592-byte payload must be auto-chunked"
    );
    let raw_index = gw_cas
        .read_chunk_index_bytes(&root)
        .expect("chunk index bytes after out-of-band land");
    let index = ChunkIndex::decode(&raw_index).expect("decode the landed chunk index");
    assert!(
        index.chunks.len() >= 2,
        "FastCDC must split the large payload into several chunks"
    );

    // (3) Root GET serves the raw spawn-chunks-v1 index (200, exact bytes);
    // every chunk GET is authorized by the freshly re-expanded closure and
    // round-trips; the helper also reassembles the exact original payload.
    verify_chunked_download(&mut client, &root, &raw_index, &payload);

    // (4) The complete closure is now cached: a direct repeat GET of the
    // first chunk returns its exact bytes and content hash.
    let first_chunk = &index.chunks[0];
    let chunk_reply = client.get_object(&first_chunk.id);
    assert_eq!(
        chunk_reply.status,
        200,
        "cached full-closure chunk GET must be 200: {}",
        String::from_utf8_lossy(&chunk_reply.body)
    );
    assert_eq!(chunk_reply.body.len(), first_chunk.len as usize);
    assert_eq!(sha256_of(&chunk_reply.body), first_chunk.id);
}

// --- PR#399 R6 author regression suite: R6 P1-3 canonical V2-seed
// checkpoint + journal reconcile, and R6 P1-5 dedup-replay retirement. ---

/// Test-local [`RefLedger`] over the per-test PG schema, mirroring the
/// `PgRefLedger` in `spawn-host/tests/d6_workspace.rs`. The gateway's own
/// SQL path writes the ref/log rows through the restricted role; this ledger
/// lets the test replay `refs.journal` against the same schema through the
/// public `reconcile_refs_journal` entry point.
struct R6PgLedger {
    pg: PostgresStore,
}

fn r6_to_pg_kind(kind: D6RefKind) -> RefKind {
    match kind {
        D6RefKind::Main => RefKind::Main,
        D6RefKind::Branch => RefKind::Branch,
        D6RefKind::Wip => RefKind::Wip,
        D6RefKind::Tag => RefKind::Tag,
    }
}

fn r6_from_pg_kind(kind: RefKind) -> D6RefKind {
    match kind {
        RefKind::Main => D6RefKind::Main,
        RefKind::Branch => D6RefKind::Branch,
        RefKind::Wip => D6RefKind::Wip,
        RefKind::Tag => D6RefKind::Tag,
    }
}

impl RefLedger for R6PgLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let parent_strs: Vec<String> = parents.iter().map(Digest::to_string).collect();
        let out = self
            .pg
            .record_snapshot(
                &id.to_string(),
                &git_oid.to_hex(),
                &tree.to_string(),
                &parent_strs,
                project,
                created_at_ms,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        Ok(Digest::parse(&out)?)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let row = self
            .pg
            .get_snapshot(&id.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        row.map(|r| {
            let parents = r
                .parents
                .iter()
                .map(|p| Digest::parse(p))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(LedgerSnapshot {
                id: Digest::parse(&r.id)?,
                git_oid: GitOid::parse_hex(&r.git_oid)?,
                tree: Digest::parse(&r.tree)?,
                parents,
                project: r.project,
                created_at_ms: r.created_at_ms,
            })
        })
        .transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let row = self
            .pg
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        row.map(|r| {
            let parents = r
                .parents
                .iter()
                .map(|p| Digest::parse(p))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(LedgerSnapshot {
                id: Digest::parse(&r.id)?,
                git_oid: GitOid::parse_hex(&r.git_oid)?,
                tree: Digest::parse(&r.tree)?,
                parents,
                project: r.project,
                created_at_ms: r.created_at_ms,
            })
        })
        .transpose()
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let exp_str = expected.map(Digest::to_string);
        let new_str = new_snapshot.to_string();
        let seq = self
            .pg
            .cas_ref(
                project,
                name,
                r6_to_pg_kind(kind),
                exp_str.as_deref(),
                &new_str,
                reason,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger("negative seq".to_string()))
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let exp_str = expected_base.map(Digest::to_string);
        let new_str = new_snapshot.to_string();
        let seq = self
            .pg
            .land_main_ref(project, name, exp_str.as_deref(), &new_str, task_id, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger("negative seq".to_string()))
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        let rows = self
            .pg
            .list_refs(project)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        rows.into_iter()
            .map(|r| {
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind: r6_from_pg_kind(r.kind),
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }

    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        let strings = self
            .pg
            .list_remote_checkpoint_gc_roots()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        strings
            .into_iter()
            .map(|text| Ok(Digest::parse(&text)?))
            .collect()
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        self.pg
            .list_remote_checkpoint_gc_roots_typed()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        let count = self
            .pg
            .retire_project_refs(project, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        usize::try_from(count)
            .map_err(|_| D6StoreError::Ledger(format!("negative retired ref count: {count}")))
    }
}

/// A self-contained one-hop workspace: one file blob, its tree and a
/// parentless V1 snapshot, plus the exact three publish objects.
struct R6OneHop {
    plan: Vec<PublishObject>,
    tree_d: Digest,
    snap_d: Digest,
    snapshot: Snapshot,
}

fn build_r6_one_hop(tag: &str) -> R6OneHop {
    let (_scratch, local) = Scratch::open_store(&format!("r6-{tag}-one-hop"));
    let payload = format!("r6-{tag} one-hop payload\n").into_bytes();
    let blob_d = sha256_of(&payload);
    let tree = Tree::from_entries(vec![TreeEntry::file(
        format!("{tag}.txt").into_bytes(),
        &blob_d,
        payload.len() as u64,
    )])
    .expect("r6 one-hop tree");
    let tree_bytes = tree.encode().expect("encode r6 tree");
    let tree_d = local.put_tree(&tree).expect("put r6 tree");
    let snapshot = Snapshot {
        tree: tree_d.clone(),
        parents: Vec::new(),
        commit_body: format!("r6-{tag} snapshot body\n").into_bytes(),
    };
    let snap_bytes = snapshot.encode().expect("encode r6 snapshot");
    let snap_d = local
        .put_merkle_snapshot(&snapshot)
        .expect("put r6 snapshot");
    let plan = vec![
        (blob_d, CasObjectKind::Blob, payload),
        (tree_d.clone(), CasObjectKind::Tree, tree_bytes),
        (snap_d.clone(), CasObjectKind::Snapshot, snap_bytes),
    ];
    R6OneHop {
        plan,
        tree_d,
        snap_d,
        snapshot,
    }
}

/// R6 P1-3 E2E: a host-landed CommitV2 row records the SAME Git content
/// (same projected git_oid/tree/empty parents) under a different digest
/// `c2` before the node's V1 snapshot `s1` is checkpointed through the
/// gateway. The SQL canonical three-step folds the checkpoint's ref row,
/// ref log and the gateway's refs.journal entry onto `c2` while the
/// checkpoint row keeps the wire `s1`. Replaying the journal through a
/// test-local PG [`RefLedger`] then reports the single entry as
/// `already_applied` (the gateway's own SQL already advanced the ref), with
/// zero replays and no OID mismatch.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r6_canonical_v2_seed_checkpoint_journal_reconcile_already_applied() {
    const PROJECT: &str = "spawn";
    let (schema, owner, h) = setup_max_rates("pr399_r6_canon_v2");
    let job_id = "agent-r6-canon-v2-01";
    let (node, epoch, seq) = boot_golden_on(&owner, &h, "node-r6-canon-v2", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let hop = build_r6_one_hop("6-3-canon");
    publish_golden_plan(&mut client, &hop.plan);

    // Open the gateway's own CAS directory for test-side projection and the
    // out-of-band host V2 land (same pattern as the R5 poison test).
    let merkle = CasMerkleStore::from_store(Store::open(h.cas_dir.clone()).expect("open gw cas"));
    let gw_cas = merkle.cas();
    let g = project_snapshot_oid(gw_cas, &hop.snapshot, &[], &mut GitOidCache::new())
        .expect("project the V1 one-hop Git OID");
    let g_hex = g.to_hex();

    // Host-side V2 commit with the compat body equal to the V1 snapshot's
    // commit body: a distinct SHA-256 envelope digest `c2`, but an identical
    // projected Git OID/tree/parents.
    let v2 = CommitV2 {
        tree: hop.tree_d.clone(),
        parents: Vec::new(),
        at_ms: 1_700_000_000_000,
        actor: CommitActor::System {
            id: "r6-3-host-land".to_string(),
        },
        intent: CommitIntent {
            origin: CommitOrigin::Import {},
            task_id: None,
            transcript_ref: None,
            message: "r6-3 host V2 seed".to_string(),
        },
        git_compat_body: Some(hop.snapshot.commit_body.clone()),
    };
    let c2_d = gw_cas
        .put_commit_v2(&v2)
        .expect("put matching host V2 commit");
    assert_ne!(
        c2_d, hop.snap_d,
        "V2 framing must hash to a different digest than the V1 snapshot envelope"
    );
    assert_eq!(
        merkle
            .project_commit_object_oid(&CommitObject::V2(v2.clone()), &[])
            .expect("project V2 OID"),
        g,
        "V2 compat-body projection must equal the V1 projection"
    );

    let ref_name = format!("remote-ckpt/{job_id}");
    owner
        .record_snapshot(
            &c2_d.to_string(),
            &g_hex,
            &hop.tree_d.to_string(),
            &[],
            PROJECT,
            1_700_000_000_000,
        )
        .expect("pre-seed canonical host V2 snapshot row");

    // The node checkpoints its V1 wire snapshot through the authenticated
    // HTTP path (minimal body; the handler resolves tree/OID/parents).
    let ck_body = checkpoint_json(
        epoch,
        1,
        hop.snap_d.to_string(),
        "evt-r6-3-canon-1",
        "idem-r6-3-canon-1",
        &json!({}),
    );
    let ck = post_checkpoint_ok(
        &mut client,
        &ck_body,
        "canonical V2-seed checkpoint",
        "parse checkpoint response",
    );
    assert!(!ck.dedup, "first checkpoint must commit");
    assert_eq!(ck.snapshot, hop.snap_d.to_string());
    assert_eq!(ck.tree_digest, hop.tree_d.to_string());

    // SQL persisted the WIRE digest on the checkpoint row but folded the ref
    // ledger onto the pre-seeded canonical c2 row.
    let mut admin = admin_client(&schema);
    let ck_snap: String = admin
        .query_one(
            "select snapshot_digest from spawn_remote_checkpoints \
             where job_id = $1 and idempotency_key = $2",
            &[&job_id, &"idem-r6-3-canon-1"],
        )
        .expect("checkpoint row")
        .get(0);
    assert_eq!(ck_snap, hop.snap_d.to_string());

    let ref_snap: String = admin
        .query_one(
            "select snapshot from spawn_refs where project = $1 and name = $2",
            &[&"spawn", &ref_name],
        )
        .expect("ref row")
        .get(0);
    assert_eq!(
        ref_snap,
        c2_d.to_string(),
        "spawn_refs must name canonical c2"
    );

    let log_new: String = admin
        .query_one(
            "select new_snapshot from spawn_ref_log \
             where project = $1 and name = $2 order by seq desc limit 1",
            &[&"spawn", &ref_name],
        )
        .expect("ref log row")
        .get(0);
    assert_eq!(log_new, c2_d.to_string(), "ref log must name canonical c2");

    assert!(
        owner
            .get_snapshot(&hop.snap_d.to_string())
            .expect("query wire snapshot")
            .is_none(),
        "the wire V1 digest must not get its own spawn_snapshots row"
    );
    let c2_row = owner
        .get_snapshot(&c2_d.to_string())
        .expect("query c2")
        .expect("canonical c2 row");
    assert_eq!(c2_row.git_oid, g_hex);
    assert!(c2_row.parents.is_empty());

    // The gateway's journal entry mirrors the canonical ref_snapshot and the
    // projected OID, so DR reconcile sees an already-applied ref.
    let journal = gw_cas.read_ref_journal().expect("read refs journal");
    let entry = journal
        .iter()
        .find(|e| e.project == PROJECT && e.name == ref_name)
        .expect("canonical checkpoint journal entry");
    assert_eq!(entry.new_snapshot, c2_d);
    assert_eq!(entry.git_oid.to_hex(), g_hex);

    let ledger = R6PgLedger { pg: schema.store() };
    let report = reconcile_refs_journal(&merkle, &ledger, 0, "qa-r6-3-canon")
        .expect("reconcile canonical journal");
    assert_eq!(report.entries_considered, 1);
    assert_eq!(report.entries_replayed, 0);
    assert_eq!(report.already_applied, 1);
}

/// R6 P1-5 E2E: when the identical checkpoint is committed owner-direct
/// (bypassing this gateway process) BEFORE the node's authenticated POST,
/// the gateway POST receives `dedup:true`. The R6 fix moves the upload-set
/// retirement and staging retire out of the `!dedup` branch, so the dedup
/// replay still frees the three published objects' charges and the grant's
/// tracked uploads -- the pre-R6 code left `staging_charged_bytes > 0` and
/// `cas_uploaded_len == 3` on this path.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r6_dedup_owner_direct_checkpoint_still_retires_uploads_and_staging() {
    let (_schema, owner, h) = setup_max_rates("pr399_r6_dedup_retire");
    let job_id = "agent-r6-dedup-retire-01";
    let (node, epoch, seq) = boot_golden_on(&owner, &h, "node-r6-dedup", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let hop = build_r6_one_hop("6-5-dedup");
    publish_golden_plan(&mut client, &hop.plan);

    assert!(
        h.gateway.staging_charged_bytes(job_id) > 0,
        "three committed PUTs must charge staging"
    );
    assert_eq!(
        h.gateway.cas_uploaded_len(job_id, epoch),
        3,
        "all three published digests must be tracked as uploaded"
    );

    // Test-side projection of the canonical Git OID the gateway handler
    // would compute for the same V1 envelope in the shared CAS directory.
    let gw_cas = Store::open(h.cas_dir.clone()).expect("open gw cas for OID");
    let g = project_snapshot_oid(&gw_cas, &hop.snapshot, &[], &mut GitOidCache::new())
        .expect("project dedup hop OID");
    let g_hex = g.to_hex();

    let idem = "idem-r6-5-dedup-1";
    let evt = "evt-r6-5-dedup-1";
    // Exact mirror of the gateway handler's SQL payload for the minimal HTTP
    // body below (every nullable metadata column explicit so the SQL
    // idempotency comparison matches NULL-safe).
    let owner_payload = json!({
        "turn_seq": 1,
        "snapshot_digest": hop.snap_d.to_string(),
        "tree_digest": hop.tree_d.to_string(),
        "parent_snapshot_digest": Value::Null,
        "context_bundle_digest": Value::Null,
        "transcript_tail_digest": Value::Null,
        "native_session_id": Value::Null,
        "source_event_id": evt,
        "idempotency_key": idem,
        "reason": "turn_end",
        "summary": Value::Null,
        "delta_bytes": Value::Null,
        "git_oid": g_hex,
        "snapshot_parents": [],
    });
    let owner_ck = owner
        .node_gw_checkpoint(
            &node_id(),
            &boot_id(),
            job_id,
            i64::try_from(epoch).expect("grant epoch fits i64"),
            &owner_payload,
            |v| v["ok"] == true,
        )
        .expect("owner-direct checkpoint");
    assert!(owner_ck.committed, "owner-direct checkpoint must commit");
    assert_eq!(owner_ck.answer["dedup"], false);

    // The owner-direct SQL call does not touch this gateway process's
    // in-memory staging charges or upload set.
    assert!(
        h.gateway.staging_charged_bytes(job_id) > 0,
        "owner-direct commit must not retire the gateway process staging charge"
    );
    assert_eq!(
        h.gateway.cas_uploaded_len(job_id, epoch),
        3,
        "owner-direct commit must not clear the gateway upload set"
    );

    // The node retries the identical checkpoint over HTTP; the SQL answers
    // dedup:true. The R6 unconditional retirement must still run. The HTTP
    // body omits `reason`, so the handler defaults it to `turn_end`, matching
    // the owner payload above.
    let ck_body = checkpoint_json(epoch, 1, hop.snap_d.to_string(), evt, idem, &json!({}));
    let ck = post_checkpoint_ok(
        &mut client,
        &ck_body,
        "dedup retry checkpoint",
        "parse dedup response",
    );
    assert!(ck.dedup, "identical retry must be reported as dedup");

    assert_eq!(
        h.gateway.staging_charged_bytes(job_id),
        0,
        "dedup replay must retire the pinned closure from staging (R6 P1-5)"
    );
    assert_eq!(
        h.gateway.cas_uploaded_len(job_id, epoch),
        0,
        "dedup replay must drop the retired digests from the upload set (R6 P1-5)"
    );
}

// --- PR#399 R7 author regression suite -------------------------------------
// R7-1 (collected-snapshot 55000 on both canonicalization branches) lives
// in spawn-postgres/tests/remote_jobs.rs. The three tests below cover R7-2
// (owner-scoped JobGrants::forget_job across a cross-node fence probe and
// the owner's own stale-epoch refusal) and R7-3 (same-digest repair refunds
// the superseded StagingBudget charge).

/// R7 P1-2 E2E: an ENROLLED node B's verified `lease_fenced` probe naming
/// A's exact `(job, epoch)` runs the terminal-clear arm with B's node id.
/// The grants map is keyed by `(job_id, lease_epoch)` alone while each grant
/// carries its owner node id; the R7-2 owner-scoped `forget_job` therefore
/// cannot remove A's grant. A's three published digests stay tracked and
/// A's checkpoint on the same epoch still authorizes and commits 200.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r7_node_b_fence_probe_preserves_a_grant_and_checkpoint() {
    let (schema, owner, h) = setup("pr399_r7_b_fence_preserve");
    let job_a = "agent-r7-b-fence-a-01";
    let (node_a, epoch_a, seq_a) = boot_golden_on(&owner, &h, "node-r7-a", job_a);
    let mut client_a = node_client(&h, &node_a, job_a, epoch_a, seq_a);

    // A publishes a complete minimal closure: marker blob + tree + snapshot.
    let marker = b"r7 cross-node fence preservation marker";
    let marker_digest = sha256_of(marker);
    let (_local_scratch, local) = Scratch::open_store("r7-b-fence-client");
    let (built, plan) = build_single_file_plan(&local, b"note.txt", marker, "r7 b fence preserve");
    publish_golden_plan(&mut client_a, &plan);
    assert_eq!(
        h.gateway.cas_uploaded_len(job_a, epoch_a),
        3,
        "A's full closure is tracked in its grant upload set"
    );

    // B is fully enrolled with a current boot beat but owns no job. B's
    // first post-enroll request is seq 2 (enroll consumed 0, boot beat 1).
    let node_b = r2_node_signer(&[0x22; 32]);
    enroll_r2_node(&owner, &h, &node_b, "node-r7-b", [0x66; 32]);
    let b_seq = 2u64;
    let fenced = h.post(
        &node_b,
        "/node/v1/cas/have",
        b_seq,
        &wire_json::to_vec(&json!({
            "job_id": job_a,
            "lease_epoch": epoch_a,
            "digests": [marker_digest.to_string()]
        })),
    );
    assert_r2_refusal(&fenced, &node_b, b_seq, Refusal::LeaseFenced);

    // R7-2: B's owner-scoped forget (and the node-exact staging clear) must
    // leave A's grant and its uploaded set intact.
    assert_eq!(
        h.gateway.cas_uploaded_len(job_a, epoch_a),
        3,
        "B's fence refusal must not drop A's grant upload set (R7-2)"
    );

    // A's checkpoint on the original epoch still authorizes and commits.
    let ck_body = checkpoint_json(
        epoch_a,
        1,
        built.snap_digest.to_string(),
        "evt-r7-b-fence-1",
        "idem-r7-b-fence-1",
        &json!({ "reason": "turn_end" }),
    );
    let resp = post_checkpoint_ok(
        &mut client_a,
        &ck_body,
        "A checkpoint after B's fence probe",
        "ckpt ack",
    );
    assert!(!resp.dedup);

    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_a);
    assert_eq!(rows, 1, "A's checkpoint commits exactly one row");
}

/// R7 P1-2 E2E (owner arm): the two sweep beats fence A's epoch
/// (1 -> 2 in the ledger). A's own stale-epoch PUT is a signature-verified
/// `lease_fenced`; the terminal arm calls `forget_job` with the envelope's
/// node id, which matches the grant's owner, so A's epoch-1 grant (with its
/// one uploaded digest) and staging charge are removed immediately.
#[test]
fn pr399_r7_owner_stale_fence_forgets_own_grant() {
    let job_id = "agent-r7-owner-forget-01";
    let (schema, owner, h, node, _spec_sha, epoch, seq) =
        boot_golden("pr399_r7_owner_forget", "node-r7-owner", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let body = b"r7-owner-stale-fence-one-blob";
    put_blob_ok(&mut client, body, "first A PUT");
    assert_eq!(h.gateway.cas_uploaded_len(job_id, epoch), 1);
    assert_eq!(h.gateway.staging_charged_bytes(job_id), body.len() as u64);

    // Fence twice: epoch 1 -> 2 and the job is requeued.
    fence_job_twice(&schema, &owner, job_id);

    // The client still signs with epoch 1; the ledger now authorizes epoch 2.
    let stale_body = vec![0x5a_u8; 32];
    put_blob_refused(&mut client, &stale_body, Refusal::LeaseFenced);

    assert_eq!(
        h.gateway.cas_uploaded_len(job_id, epoch),
        0,
        "A's own verified fence refusal must remove A's epoch-1 grant (R7-2)"
    );
    assert_eq!(
        h.gateway.staging_charged_bytes(job_id),
        0,
        "the node-exact staging clear must drop A's epoch-1 charge"
    );
}

/// R7 P1-3 E2E: a same-digest repair after on-disk corruption reserves a
/// fresh slice and commits it under the SAME digest key. The R7-3
/// `commit_reservation` refunds the superseded previous charge from both the
/// per-job and global totals, so the job is charged exactly one object size
/// after the repair (pre-fix the cached job total stayed at 2x and one
/// charge leaked after checkpoint retirement). The checkpoint then retires
/// the whole closure and the charge returns to zero.
#[test]
#[allow(clippy::too_many_lines)]
fn pr399_r7_same_digest_repair_refunds_charge_and_checkpoint_zero() {
    let job_id = "agent-r7-repair-refund-01";
    let (schema, _owner, h, node, _spec_sha, epoch, seq) =
        boot_golden("pr399_r7_repair_refund", "node-r7-repair", job_id);
    let mut client = node_client(&h, &node, job_id, epoch, seq);

    let body = b"r7-r73-same-digest-repair-charge-object";
    let size = body.len() as u64;

    // First clean PUT: exactly one object charged.
    let (digest, first_ack) = put_blob_ok_ack(&mut client, body, "initial PUT", "put ack");
    assert!(first_ack.stored);
    assert_eq!(h.gateway.staging_charged_bytes(job_id), size);

    // Corrupt the gateway's on-disk object and restore the read-only mode so
    // the repair must rename over a 0444 inode (same idiom as the R3 suite).
    let gw_cas = Store::open(h.cas_dir.clone()).expect("gateway CAS handle");
    let path = gw_cas.object_path(&digest);
    assert!(path.is_file(), "blob object at {path:?}");
    flip_first_byte_readonly(&path, size);
    assert!(
        gw_cas.verify(&digest).is_err(),
        "corrupt blob must fail the verifying read"
    );

    // Repair PUT with identical bytes: the verification-aware probe fails, a
    // fresh slice is reserved and the object is atomically repaired.
    let (_repair_digest, repair_ack) =
        put_blob_ok_ack(&mut client, body, "repair PUT", "repair ack");
    assert!(
        repair_ack.stored,
        "corrupt 0444 blob must be repaired (stored=true)"
    );
    gw_cas.verify(&digest).expect("repaired blob verifies");

    // R7-3 core assertion: the repeated committed key supersedes the old charge
    // and refunds it; exactly one object size stays charged (pre-fix: 2x).
    assert_eq!(
        h.gateway.staging_charged_bytes(job_id),
        size,
        "same-digest repair must refund the superseded charge (R7-3)"
    );

    // A clean re-PUT is now a verification-aware dedup (stored:false) and
    // adds no charge.
    let (_dedup_digest, dedup_ack) =
        put_blob_ok_ack(&mut client, body, "dedup re-PUT", "dedup ack");
    assert!(
        !dedup_ack.stored,
        "verified identical object is a dedup hit"
    );
    assert_eq!(h.gateway.staging_charged_bytes(job_id), size);

    // Build the checkpoint closure in a private local store referencing the
    // repaired blob, then publish tree + snapshot (new committed charges).
    let (_local_scratch, local) = Scratch::open_store("r7-r73-checkpoint-client");
    let local_digest = local.put_bytes(NS_BLOB, body).expect("local blob");
    assert_eq!(
        local_digest, digest,
        "local content-addressed digest matches"
    );
    let built = build_snapshot(
        &local,
        vec![TreeEntry::file(b"r73.txt".to_vec(), &digest, size)],
        "r7 r73 repair refund checkpoint",
    );
    let structural_plan: Vec<PublishObject> = vec![
        (
            built.tree_digest.clone(),
            CasObjectKind::Tree,
            built.tree_bytes.clone(),
        ),
        (
            built.snap_digest.clone(),
            CasObjectKind::Snapshot,
            built.snap_bytes.clone(),
        ),
    ];
    publish_golden_plan(&mut client, &structural_plan);

    let ck_body = checkpoint_json(
        epoch,
        1,
        built.snap_digest.to_string(),
        "evt-r7-r73-repair-1",
        "idem-r7-r73-repair-1",
        &json!({ "reason": "turn_end" }),
    );
    let resp = post_checkpoint_ok(&mut client, &ck_body, "repair checkpoint", "ckpt ack");
    assert!(!resp.dedup);

    // Checkpoint retirement frees the whole closure; the R7-3 refund means
    // no superseded `prev` charge leaks (pre-fix one object size remained).
    assert_eq!(
        h.gateway.staging_charged_bytes(job_id),
        0,
        "checkpoint retirement must clear the repaired job's charge to zero (R7-3)"
    );

    let mut admin = admin_client(&schema);
    let rows = count_checkpoint_rows(&mut admin, job_id);
    assert_eq!(rows, 1, "the repaired graph commits exactly one checkpoint");

    let journal = gw_cas.read_ref_journal().expect("read refs.journal");
    let last = journal.last().expect("non-empty refs journal");
    assert_eq!(last.new_snapshot, built.snap_digest);
}

// ===========================================================================
// PR #400 (`feat/remote-agent-recovery-and-dispatch`) cross-host minimal
// bandwidth failover, ported onto current `main`.
//
// Adaptations required by the merged mainline contract:
//  * AR-5C runtime-2 fixtures: every unattended agent job speaks
//    agent-runtime "2", `sandbox:namespace` + a non-empty jail, a 40-hex
//    workspace base, terminal == job id, an `agent_<engine>` slot and one
//    L0/L1 tier charge.
//  * PR#399 strict CAS closure authorization: the large payload is 3.6 MiB
//    (under the 4 MiB plain-PUT ceiling) and the ENTIRE base closure is
//    observed through node A's authenticated PUTs before the delta
//    checkpoint, so every lineage digest is in the per-job observed-upload
//    set (pre-seeded duplicates still commit the upload slot).
//  * The agent-events terminal is the job id, so the SQL cost chain resolves
//    `execution_id = exec_<job_id>` (no `_e1` suffix).
// ===========================================================================

struct SharedWorkspace {
    large_payload: Vec<u8>,
    lib_payload: Vec<u8>,
    readme_payload: Vec<u8>,
    large_digest: Digest,
    lib_digest: Digest,
    readme_digest: Digest,
    base_tree_bytes: Vec<u8>,
    base_tree_digest: Digest,
    base_snap: Digest,
    base_snap_bytes: Vec<u8>,
    total_bytes: u64,
}

fn build_shared_workspace() -> SharedWorkspace {
    // 3,600,000 bytes stays below CAS_MAX_OBJECT_BYTES (4,194,304) so the
    // weights blob travels the plain-object PUT path (chunked coverage is
    // exercised by the PR#399 three-node test in this same file).
    let large_payload = deterministic_large_blob(3_600_000);
    let lib_payload = deterministic_large_blob(614_400);
    let readme_payload = b"# Spawn Repo v1\ninitial base content\n".to_vec();
    let large_digest = sha256_of(&large_payload);
    let lib_digest = sha256_of(&lib_payload);
    let readme_digest = sha256_of(&readme_payload);
    let base_tree = Tree::from_entries(vec![
        TreeEntry::file(
            b"README.md".to_vec(),
            &readme_digest,
            u64::try_from(readme_payload.len()).unwrap(),
        ),
        TreeEntry::file(
            b"src_lib.rs".to_vec(),
            &lib_digest,
            u64::try_from(lib_payload.len()).unwrap(),
        ),
        TreeEntry::file(
            b"weights.bin".to_vec(),
            &large_digest,
            u64::try_from(large_payload.len()).unwrap(),
        ),
    ])
    .unwrap();
    let base_tree_bytes = base_tree.encode().unwrap();
    // `Store::put_tree` returns sha256_of(encoded tree bytes); computing the
    // digest directly keeps the PUT body and the path digest identical.
    let base_tree_digest = sha256_of(&base_tree_bytes);
    let base_snapshot = Snapshot {
        tree: base_tree_digest.clone(),
        parents: vec![],
        commit_body: b"author Test <t@example.com> 1700000000 +0000\n\nbase\n".to_vec(),
    };
    let base_snap_bytes = base_snapshot.encode().unwrap();
    let base_snap = sha256_of(&base_snap_bytes);
    let total_bytes =
        u64::try_from(large_payload.len() + lib_payload.len() + readme_payload.len()).unwrap();
    SharedWorkspace {
        large_payload,
        lib_payload,
        readme_payload,
        large_digest,
        lib_digest,
        readme_digest,
        base_tree_bytes,
        base_tree_digest,
        base_snap,
        base_snap_bytes,
        total_bytes,
    }
}

/// Seeds the same base workspace into a node-local CAS store (the test
/// shortcut for "both hosts already hold the base checkout"). The gateway
/// store is seeded too; the authenticated re-PUTs below are verified
/// duplicates that still register the digests as observed uploads.
fn seed_workspace_store(store: &Store, base: &SharedWorkspace) {
    assert_eq!(
        store.put_bytes(NS_BLOB, &base.large_payload).unwrap(),
        base.large_digest
    );
    assert_eq!(
        store.put_bytes(NS_BLOB, &base.lib_payload).unwrap(),
        base.lib_digest
    );
    assert_eq!(
        store.put_bytes(NS_BLOB, &base.readme_payload).unwrap(),
        base.readme_digest
    );
    assert_eq!(
        store.put_bytes(NS_TREE, &base.base_tree_bytes).unwrap(),
        base.base_tree_digest
    );
    assert_eq!(
        store.put_bytes(NS_TREE, &base.base_snap_bytes).unwrap(),
        base.base_snap
    );
}

/// Publishes the five base-closure objects through node A's authenticated
/// client (blobs first, then tree, then snapshot). Every reply is 200;
/// pre-existing objects answer `stored:false` but commit the upload slot.
fn upload_base_closure(client: &mut NodeClient<'_>, base: &SharedWorkspace) {
    let objects: [(&Digest, CasObjectKind, &[u8]); 5] = [
        (
            &base.readme_digest,
            CasObjectKind::Blob,
            base.readme_payload.as_slice(),
        ),
        (
            &base.lib_digest,
            CasObjectKind::Blob,
            base.lib_payload.as_slice(),
        ),
        (
            &base.large_digest,
            CasObjectKind::Blob,
            base.large_payload.as_slice(),
        ),
        (
            &base.base_tree_digest,
            CasObjectKind::Tree,
            base.base_tree_bytes.as_slice(),
        ),
        (
            &base.base_snap,
            CasObjectKind::Snapshot,
            base.base_snap_bytes.as_slice(),
        ),
    ];
    for (digest, kind, bytes) in objects {
        let reply = client.put_object(digest, kind, bytes);
        assert_eq!(
            reply.status,
            200,
            "base closure PUT {digest}: {}",
            reply.json()
        );
    }
}

/// Enqueues the runtime-2 unattended agent job pinned to `signer`'s node
/// (the #400 `target_node_id` pin filter) and runs the granting timer beat.
fn grant_pinned_agent_job(
    owner: &PostgresStore,
    h: &Harness,
    signer: &NodeSigner,
    spec_sha: &str,
    seq: &mut u64,
    job_id: &str,
) -> u64 {
    let spec = RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({
            "timeout_s": 3600,
            "attendance": "unattended",
            "target_node_id": signer.node_id,
            "inputs": {
                "engine": "claude",
                // Runtime 2 ties usage/execution to the job: terminal == job id.
                "terminal": job_id,
                "workspace": {"repo": "spawn", "base": RUNTIME2_BASE},
                "prompt_mode": "oneshot",
                "initial_prompt": "run cross-host failover task",
                "model": "claude-opus-5-5",
                "turn_timeout_s": 900
            },
            "env": {"LANG": "C.UTF-8"},
            "requires": {}
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            (SANDBOX_POOL.to_string(), 1),
            ("agent_claude".to_string(), 1),
            // One L0 tier charge; the beat reports a 64 GiB tmpfs budget.
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some(RUNTIME2_BASE.to_string()),
        attended_on: None,
        max_attempts: Some(2),
        queue_wait_ms: Some(60_000),
        required_labels: Vec::new(),
    };
    owner
        .remote_job_enqueue(&spec)
        .expect("enqueue pinned agent job");
    grant_from_beat(h, signer, spec_sha, seq)
}

/// A timer beat carrying the runtime-2 capacities; asserts exactly one grant
/// and returns its opened lease epoch.
fn grant_from_beat(h: &Harness, signer: &NodeSigner, spec_sha: &str, seq: &mut u64) -> u64 {
    let beat_bytes = agent_beat_body(spec_sha, "timer");
    let s = *seq;
    *seq += 1;
    let reply = h.post(signer, "/node/v1/heartbeat", s, &beat_bytes);
    assert_eq!(reply.status, 200, "{}", reply.json());
    reply.verify(&signer.node_id, &signer.boot_id, s);
    let ack = Ack::parse(&reply.body).expect("beat ack");
    assert_eq!(ack.grants.len(), 1, "expected 1 grant: {}", reply.json());
    let (_, grant) = ack.grants[0]
        .open(&primary_key().public_key(), &signer.node_id, now_ms())
        .expect("open grant");
    grant.lease_epoch
}

/// Pushes one `model_usage` agent event under `terminal` (which must equal the
/// owning job id for the SQL execution resolution).
fn push_turn_usage(
    h: &Harness,
    signer: &NodeSigner,
    seq: &mut u64,
    terminal: &str,
    msg_id: &str,
    tokens: (u64, u64),
) {
    let (input_tokens, output_tokens) = tokens;
    let payload = wire_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "terminal": terminal,
        "fidelity": "session_enriched",
        "latest_key": msg_id,
        "events": [{
            "source_event_id": format!("{terminal}:{msg_id}"),
            "kind": {
                "name": "agent.observed",
                "detail": {
                    "terminal_address": terminal,
                    "engine": "claude",
                    "native_session_id": "nat-xhost",
                    "fidelity": "session_enriched",
                    "origins": ["native_session"],
                    "event_kind": "model_usage",
                    "observed_at_ms": now_ms(),
                    "metadata": {
                        "message_id": msg_id,
                        "model": "claude-opus-5-5",
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "cache_write_tokens": 0,
                        "cache_read_tokens": 0
                    }
                }
            }
        }]
    }));
    let s = *seq;
    *seq += 1;
    let reply = h.post(signer, "/node/v1/agent-events", s, &payload);
    assert_eq!(
        reply.status,
        200,
        "agent-events {}: {}",
        msg_id,
        reply.json()
    );
    reply.verify(&signer.node_id, &signer.boot_id, s);
}

/// Node A edits README.md, builds the delta tree/snapshot on top of the base
/// closure, proves `have` sees exactly the three new objects missing, PUTs
/// only the delta (< 5% of the workspace), and posts the turn-end checkpoint.
fn push_node_a_delta_checkpoint(
    client_a: &mut NodeClient<'_>,
    store_a: &Store,
    base: &SharedWorkspace,
    edited_readme: &[u8],
) -> Digest {
    let edited_digest = store_a.put_bytes(NS_BLOB, edited_readme).unwrap();
    let new_tree = Tree::from_entries(vec![
        TreeEntry::file(
            b"README.md".to_vec(),
            &edited_digest,
            u64::try_from(edited_readme.len()).unwrap(),
        ),
        TreeEntry::file(
            b"src_lib.rs".to_vec(),
            &base.lib_digest,
            u64::try_from(base.lib_payload.len()).unwrap(),
        ),
        TreeEntry::file(
            b"weights.bin".to_vec(),
            &base.large_digest,
            u64::try_from(base.large_payload.len()).unwrap(),
        ),
    ])
    .unwrap();
    let tree_bytes = new_tree.encode().unwrap();
    let tree_digest = store_a.put_tree(&new_tree).unwrap();
    let snap = Snapshot {
        tree: tree_digest.clone(),
        parents: vec![base.base_snap.clone()],
        commit_body: b"author Test <t@example.com> 1700000010 +0000\n\ndelta\n".to_vec(),
    };
    let snap_bytes = snap.encode().unwrap();
    let snap_digest = store_a.put_merkle_snapshot(&snap).unwrap();

    let have = client_a.post_have(&[
        base.large_digest.to_string(),
        base.lib_digest.to_string(),
        edited_digest.to_string(),
        tree_digest.to_string(),
        snap_digest.to_string(),
    ]);
    assert_eq!(
        have.missing.len(),
        3,
        "only edited blob, new tree, new snap"
    );

    let mut uploaded: u64 = 0;
    for (d, kind, bytes) in [
        (&edited_digest, CasObjectKind::Blob, edited_readme),
        (&tree_digest, CasObjectKind::Tree, tree_bytes.as_slice()),
        (&snap_digest, CasObjectKind::Snapshot, snap_bytes.as_slice()),
    ] {
        let put = client_a.put_object(d, kind, bytes);
        assert_eq!(put.status, 200, "{}", put.json());
        uploaded += u64::try_from(bytes.len()).unwrap();
    }
    assert!(
        uploaded * 20 < base.total_bytes,
        "delta upload {uploaded} must be <5% of {}",
        base.total_bytes
    );

    let (ckpt_seq, ckpt) = client_a.post_checkpoint(&checkpoint_json(
        client_a.epoch,
        1,
        snap_digest.to_string(),
        format!("node-a:{}:ckpt-1", client_a.job_id),
        "idem-xhost-1",
        &json!({
            "parent_snapshot": base.base_snap.to_string(),
            "delta_bytes": uploaded,
            "reason": "turn_end",
        }),
    ));
    assert_eq!(ckpt.status, 200, "{}", ckpt.json());
    ckpt.verify(&client_a.signer.node_id, &client_a.signer.boot_id, ckpt_seq);
    snap_digest
}

/// Node B pulls the delta snapshot/tree and every tree entry it does not
/// already hold. The kind-less GET is the strict Go-parity whole-object route.
fn pull_delta_for_node_b(
    client_b: &mut NodeClient<'_>,
    store_b: &Store,
    snap_digest: &Digest,
) -> (Snapshot, u64) {
    let mut downloaded: u64 = 0;
    if !store_b.has(snap_digest) {
        let r = client_b.get_object(snap_digest);
        assert_eq!(
            r.status,
            200,
            "snap GET: {}",
            String::from_utf8_lossy(&r.body)
        );
        downloaded += u64::try_from(r.body.len()).unwrap();
        assert_eq!(store_b.put_bytes(NS_TREE, &r.body).unwrap(), *snap_digest);
    }
    let snap = store_b.read_merkle_snapshot(snap_digest).unwrap();
    if !store_b.has(&snap.tree) {
        let r = client_b.get_object(&snap.tree);
        assert_eq!(
            r.status,
            200,
            "tree GET: {}",
            String::from_utf8_lossy(&r.body)
        );
        downloaded += u64::try_from(r.body.len()).unwrap();
        assert_eq!(store_b.put_bytes(NS_TREE, &r.body).unwrap(), snap.tree);
    }
    let tree = store_b.read_tree(&snap.tree).unwrap();
    let entry_digests: Vec<String> = tree
        .entries
        .iter()
        .map(|e| Digest::from_raw_sha256(e.id).to_string())
        .collect();
    let have = client_b.post_have(&entry_digests);
    assert!(have.missing.is_empty(), "hub must have full tree closure");

    for entry in &tree.entries {
        let d = Digest::from_raw_sha256(entry.id);
        if !store_b.has_blob(&d) {
            let r = client_b.get_object(&d);
            assert_eq!(
                r.status,
                200,
                "blob GET {d}: {}",
                String::from_utf8_lossy(&r.body)
            );
            downloaded += u64::try_from(r.body.len()).unwrap();
            assert_eq!(store_b.put_bytes(NS_BLOB, &r.body).unwrap(), d);
        }
    }
    (snap, downloaded)
}

/// Projects the ledger's `nodes_v1()` rows into recovery planner candidates.
fn build_recovery_candidates(owner: &PostgresStore) -> Vec<NodeCandidate> {
    owner
        .nodes_v1()
        .unwrap()
        .into_iter()
        .filter_map(|n| {
            let nid = n.node_id?;
            let spec: NodeSpec = serde_json::from_value(n.spec?).ok()?;
            Some(NodeCandidate {
                node_id: nid,
                name: n.name,
                eligibility: NodeEligibility::from_flags(
                    matches!(n.status, NodeStatus::Active),
                    n.drained,
                    n.degraded,
                ),
                spec,
                warm_bases: n.warm_bases,
                free_engine_slots: 2,
                load1_milli: n.load1_milli.unwrap_or(100),
                mem_available_mb: n.mem_available_mb.unwrap_or(65_536),
            })
        })
        .collect()
}

/// Plans the cross-host failover to `to_node_id` and runs the owner-only
/// `spawn_remote_job_recover` with a COMPLETE runtime-2 recovery spec (the
/// SQL top-level jsonb merge replaces `inputs` wholesale). The snapshot
/// digest is carried by the durable checkpoint row the recover function
/// embeds into the successor spec; it must NOT appear under `inputs`, where
/// the R3 strict runtime-2 allowlist rejects unknown keys.
fn plan_and_recover_to_node_b(
    owner: &PostgresStore,
    from_node_id: &str,
    to_node_id: &str,
    old_job: &str,
    new_job: &str,
) {
    let ckpt = owner
        .remote_job_latest_checkpoint(old_job)
        .unwrap()
        .expect("latest checkpoint");
    let ckpt_state = RemoteCheckpointState {
        job_id: ckpt.job_id,
        lease_epoch: u64::try_from(ckpt.lease_epoch).unwrap(),
        turn_seq: u64::try_from(ckpt.turn_seq).unwrap(),
        node_id: ckpt.node_id,
        snapshot_digest: ckpt.snapshot_digest,
        tree_digest: ckpt.tree_digest,
        context_bundle_digest: ckpt.context_bundle_digest,
        transcript_tail_digest: ckpt.transcript_tail_digest,
        native_session_id: ckpt.native_session_id,
        summary: ckpt.summary,
        recorded_at_ms: ckpt.recorded_at_ms,
    };
    let candidates = build_recovery_candidates(owner);
    let plan = plan_recovery(
        from_node_id,
        HostHealth::LostOrRevoked,
        Some(&ckpt_state),
        &candidates,
        "claude",
        Attendance::Unattended,
        None,
    );
    match &plan {
        RemoteRecoveryPlan::CrossHostCheckpointFailover { target, .. } => {
            assert_eq!(target.node_id, to_node_id);
        }
        other => panic!("expected failover plan, got {other:?}"),
    }

    let rec = owner
        .remote_job_recover(
            old_job,
            new_job,
            Some(to_node_id),
            &json!({
                "inputs": {
                    "engine": "claude",
                    "terminal": new_job,
                    "workspace": {"repo": "spawn", "base": RUNTIME2_BASE},
                    "prompt_mode": "oneshot",
                    "initial_prompt": "resume cross-host failover",
                    "model": "claude-opus-5-5",
                    "turn_timeout_s": 900
                }
            }),
        )
        .unwrap();
    assert_eq!(rec["ok"], true, "recover must commit: {rec}");
}

/// After recovery fences A's epoch, both a stale PUT and a stale checkpoint
/// must be refused 409 `lease_fenced` before any CAS work.
fn verify_stale_node_a_fencing(client_a: &mut NodeClient<'_>, snap_digest: &Digest) {
    let stale_put = client_a.put_object(&sha256_of(b"stale"), CasObjectKind::Blob, b"stale");
    assert_eq!(
        (stale_put.status, stale_put.json()["error"].as_str()),
        (409, Some("lease_fenced"))
    );
    let (_s, stale_ckpt) = client_a.post_checkpoint(&checkpoint_json(
        client_a.epoch,
        2,
        snap_digest.to_string(),
        "evt-stale-xhost",
        "idem-stale-xhost",
        &json!({}),
    ));
    assert_eq!(
        (stale_ckpt.status, stale_ckpt.json()["error"].as_str()),
        (409, Some("lease_fenced"))
    );
}

/// Folds both nodes' usage through the owner-only `spawn_cost_record` and
/// asserts exactly the two messages with the summed token counts and a
/// positive USD value under the test prices. Execution ids are
/// `exec_<job_id>` (the SQL resolves `exec_` + job id, no suffix).
fn assert_failover_cost_folded(
    schema: &TestSchema,
    owner: &PostgresStore,
    job_a: &str,
    job_b: &str,
) {
    let prices = json!({"claude-opus-5-5": {
        "input": 4.0,
        "output": 20.0,
        "cache_write": 5.0,
        "cache_read": 0.2
    }});
    let folded = owner.cost_record(&prices).expect("spawn_cost_record fold");
    assert_eq!(folded, 2, "two distinct model.usage messages must fold");
    let mut admin = admin_client(schema);
    let row = admin
        .query_one(
            "select count(*)::bigint, \
                    coalesce(sum(input_tokens), 0)::bigint, \
                    coalesce(sum(output_tokens), 0)::bigint, \
                    coalesce(sum(usd)::float8, 0.0) \
               from spawn_cost_messages \
              where execution_id in ($1, $2)",
            &[&format!("exec_{job_a}"), &format!("exec_{job_b}")],
        )
        .unwrap();
    let msg_count: i64 = row.get(0);
    let in_tok: i64 = row.get(1);
    let out_tok: i64 = row.get(2);
    let usd: f64 = row.get(3);
    assert_eq!((msg_count, in_tok, out_tok), (2, 2_000, 550));
    assert!(usd > 0.0, "combined cost must be positive, got {usd}");
}

#[test]
#[allow(clippy::too_many_lines)]
fn cross_host_minimal_bandwidth_failover_reconstructs_workspace_and_folds_usage() {
    let (schema, owner, h) = setup("gw_xhost_failover");
    let gw_cas = Store::open(h.cas_dir.clone()).expect("gw cas");
    let (_sa, store_a) = Scratch::open_store("xhost-a");
    let (_sb, store_b) = Scratch::open_store("xhost-b");
    let base = build_shared_workspace();
    seed_workspace_store(&gw_cas, &base);
    seed_workspace_store(&store_a, &base);
    seed_workspace_store(&store_b, &base);

    // Node A uses the golden fixture key (common signer); it produces the
    // delta checkpoint and the first usage episode.
    let signer_a = signer();
    let (spec_a, mut seq_a) = enroll_and_beat_agent(
        &owner,
        &h,
        &signer_a,
        &v("node_pubkey_b64u"),
        "node-xhost-a",
    );
    // Node B has a distinct deterministic key and is the recovery target.
    let signer_b = r2_node_signer(&[0x11; 32]);
    let spec_b = enroll_r2_node(&owner, &h, &signer_b, "node-xhost-b", [0x45; 32]);
    let mut seq_b = 2u64;

    let job_a = "agent-xhost-0001";
    let epoch_a = grant_pinned_agent_job(&owner, &h, &signer_a, &spec_a, &mut seq_a, job_a);
    let edited_readme = b"# Spawn Repo v2\nfixed cross-host recovery\n";
    let mut client_a = node_client(&h, &signer_a, job_a, epoch_a, seq_a);
    // The full base closure is observed via A before the delta checkpoint,
    // satisfying the PR#399 closure authorization for the whole lineage.
    upload_base_closure(&mut client_a, &base);
    let snap_digest = push_node_a_delta_checkpoint(&mut client_a, &store_a, &base, edited_readme);
    seq_a = client_a.seq;
    push_turn_usage(&h, &signer_a, &mut seq_a, job_a, "msg-a-1", (1_200, 340));

    let job_b = "agent-xhost-0002";
    plan_and_recover_to_node_b(&owner, &signer_a.node_id, &signer_b.node_id, job_a, job_b);

    // Recovery fences A's epoch; all further A CAS operations are refused.
    client_a.seq = seq_a;
    verify_stale_node_a_fencing(&mut client_a, &snap_digest);

    // B beats, wins the target-pinned recovered job, and pulls the delta.
    let epoch_b = grant_from_beat(&h, &signer_b, &spec_b, &mut seq_b);
    let mut client_b = node_client(&h, &signer_b, job_b, epoch_b, seq_b);
    let (pulled_snap, downloaded) = pull_delta_for_node_b(&mut client_b, &store_b, &snap_digest);
    assert!(
        downloaded * 20 < base.total_bytes,
        "delta download {downloaded} must be <5% of workspace {}",
        base.total_bytes
    );
    let tree_b = store_b.read_tree(&pulled_snap.tree).unwrap();
    let find_blob = |name: &[u8]| {
        let entry = tree_b.entries.iter().find(|e| e.name == name).unwrap();
        store_b
            .read_blob(&Digest::from_raw_sha256(entry.id))
            .unwrap()
    };
    assert_eq!(find_blob(b"README.md"), edited_readme);
    assert_eq!(find_blob(b"src_lib.rs"), base.lib_payload);
    assert_eq!(find_blob(b"weights.bin"), base.large_payload);

    seq_b = client_b.seq;
    push_turn_usage(&h, &signer_b, &mut seq_b, job_b, "msg-b-2", (800, 210));
    assert_failover_cost_folded(&schema, &owner, job_a, job_b);
}

// ===== Track 2B: spawn-cas-batch-v1 (SCB1) DB-backed E2E =====

const SCB1_BATCH_GET_PATH: &str = "/node/v1/cas/batch-get";

/// Allocate the next wire sequence number for one test's signer.
fn scb1_next_seq(seq: &mut u64) -> u64 {
    let current = *seq;
    *seq += 1;
    current
}

/// Send one signed request through the golden harness with an explicit seq.
fn scb1_send(
    h: &Harness,
    signer: &NodeSigner,
    method: Method,
    target: &str,
    seq: u64,
    body: &[u8],
) -> Reply {
    h.signed(
        signer,
        &common::Req {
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

/// The signed strict-JSON `batch-get` request body.
fn scb1_batch_get_json(job_id: &str, lease_epoch: u64, digests: &[Digest]) -> Vec<u8> {
    wire_json::to_vec(&json!({
        "v": 1,
        "job_id": job_id,
        "lease_epoch": lease_epoch,
        "digests": digests
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>(),
    }))
}

/// Encode SCB1 `batch-put` entries from `(digest, kind, payload)` triples.
fn scb1_batch_put_frame(entries: &[(Digest, CasObjectKind, Vec<u8>)]) -> Vec<u8> {
    encode_batch_put(
        &entries
            .iter()
            .map(|(digest, kind, payload)| CasBatchPutEntry {
                digest: digest.as_bytes(),
                kind: *kind,
                payload: payload.clone(),
            })
            .collect::<Vec<_>>(),
    )
}

fn scb1_batch_put_target(job_id: &str, epoch: u64) -> String {
    format!("/node/v1/cas/batch-put?job_id={job_id}&lease_epoch={epoch}")
}

#[test]
fn scb1_batch_put_dedup_and_batch_get_preserves_order_and_status() {
    let job_id = "agent-scb1-roundtrip";
    let (_schema, _owner, h, node, _spec_sha, epoch, mut seq) =
        boot_golden("scb1_roundtrip", "node-scb1-rt", job_id);

    let payloads: Vec<Vec<u8>> = vec![
        b"blob-zero".to_vec(),
        b"blob-one-content-".repeat(100),
        vec![0x7eu8; 4096],
    ];
    let digests: Vec<Digest> = payloads.iter().map(|p| sha256_of(p)).collect();
    let entries: Vec<_> = digests
        .iter()
        .cloned()
        .zip(payloads.iter().cloned())
        .map(|(d, p)| (d, CasObjectKind::Blob, p))
        .collect();
    let frame = scb1_batch_put_frame(&entries);
    let target = scb1_batch_put_target(job_id, epoch);

    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    assert_eq!(reply.status, 200, "batch put: {}", reply.json());
    reply.verify(&node.node_id, &node.boot_id, s);
    let resp: Scb1PutResponse = serde_json::from_slice(&reply.body).expect("batch put json");
    assert_eq!(resp.v, 1);
    assert_eq!(resp.stored, 3);
    assert_eq!(resp.deduped, 0);
    assert_eq!(
        resp.bytes,
        payloads.iter().map(|p| p.len() as u64).sum::<u64>()
    );

    // Re-send the identical batch: verification-aware dedup counts all three.
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    assert_eq!(reply.status, 200, "dedup batch: {}", reply.json());
    reply.verify(&node.node_id, &node.boot_id, s);
    let resp: Scb1PutResponse = serde_json::from_slice(&reply.body).expect("dedup json");
    assert_eq!(resp.stored, 0);
    assert_eq!(resp.deduped, 3);
    // `bytes` sums every entry's payload length whether stored or deduped.
    assert_eq!(
        resp.bytes,
        payloads.iter().map(|p| p.len() as u64).sum::<u64>()
    );

    // batch-get in request order with one unknown trailing digest.
    let unknown = sha256_of(b"never-uploaded-scb1");
    let mut get_digests = digests.clone();
    get_digests.push(unknown.clone());
    let get_body = scb1_batch_get_json(job_id, epoch, &get_digests);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Post, SCB1_BATCH_GET_PATH, s, &get_body);
    assert_eq!(reply.status, 200, "batch get status");
    assert_eq!(
        reply.header("Content-Type"),
        Some("application/octet-stream")
    );
    assert!(
        reply.header("Spawn-Primary-Sig").is_none(),
        "batch-get is unsigned like the single GET"
    );
    let records = decode_batch_get_response(&reply.body).expect("decode SCB1 response");
    assert_eq!(records.len(), 4);
    for (i, payload) in payloads.iter().enumerate() {
        assert_eq!(records[i].digest, digests[i].as_bytes());
        assert_eq!(records[i].status, CAS_BATCH_STATUS_FOUND);
        assert_eq!(records[i].payload, *payload);
    }
    assert_eq!(records[3].digest, unknown.as_bytes());
    assert_eq!(records[3].status, CAS_BATCH_STATUS_NOT_FOUND);
    assert!(records[3].payload.is_empty());
}

#[test]
fn scb1_batch_get_truncates_at_16mib_payload_cap_with_status_2() {
    let job_id = "agent-scb1-trunc";
    let (_schema, _owner, h, node, _spec_sha, epoch, mut seq) =
        boot_golden("scb1_trunc", "node-scb1-tr", job_id);

    // Four 4 MiB blobs: exactly the 16 MiB payload cap, legal in one batch.
    let big: Vec<Vec<u8>> = (0..4u8).map(|i| vec![0x40 + i; 4 * 1024 * 1024]).collect();
    let big_digests: Vec<Digest> = big.iter().map(|p| sha256_of(p)).collect();
    let entries: Vec<_> = big_digests
        .iter()
        .cloned()
        .zip(big.iter().cloned())
        .map(|(d, p)| (d, CasObjectKind::Blob, p))
        .collect();
    let frame = scb1_batch_put_frame(&entries);
    assert!(frame.len() <= spawn_node_proto::cas_batch::CAS_BATCH_MAX_BODY);
    let target = scb1_batch_put_target(job_id, epoch);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    assert_eq!(reply.status, 200, "big batch put: {}", reply.json());
    let resp: Scb1PutResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(resp.stored, 4);

    // A fifth tiny blob pushes the found payload total one byte over the cap.
    let tiny = b"fifth-tiny".to_vec();
    let tiny_d = sha256_of(&tiny);
    let tiny_frame = scb1_batch_put_frame(&[(tiny_d.clone(), CasObjectKind::Blob, tiny)]);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &tiny_frame);
    assert_eq!(reply.status, 200, "tiny put: {}", reply.json());
    let resp: Scb1PutResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(resp.stored, 1);

    let mut get_digests = big_digests.clone();
    get_digests.push(tiny_d.clone());
    let get_body = scb1_batch_get_json(job_id, epoch, &get_digests);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Post, SCB1_BATCH_GET_PATH, s, &get_body);
    assert_eq!(reply.status, 200);
    let records = decode_batch_get_response(&reply.body).expect("decode trunc response");
    assert_eq!(records.len(), 5);
    for i in 0..4 {
        assert_eq!(records[i].digest, big_digests[i].as_bytes());
        assert_eq!(records[i].status, CAS_BATCH_STATUS_FOUND);
        assert_eq!(records[i].payload.len(), 4 * 1024 * 1024);
    }
    assert_eq!(records[4].digest, tiny_d.as_bytes());
    assert_eq!(
        records[4].status, CAS_BATCH_STATUS_TRUNCATED_RETRY,
        "the object that would cross the cap and all later digests are status 2"
    );
    assert!(records[4].payload.is_empty());
    let encoded_payload: usize = records.iter().map(|r| r.payload.len()).sum();
    assert_eq!(encoded_payload, 16 * 1024 * 1024);
}

#[test]
fn scb1_batch_get_no_presence_oracle_for_unauthorized_disk_objects() {
    let job_id = "agent-scb1-oracle";
    let (_schema, _owner, h, node, _spec_sha, epoch, mut seq) =
        boot_golden("scb1_oracle", "node-scb1-or", job_id);

    let ours = b"authorized-batch-object".to_vec();
    let ours_d = sha256_of(&ours);
    let frame = scb1_batch_put_frame(&[(ours_d.clone(), CasObjectKind::Blob, ours.clone())]);
    let target = scb1_batch_put_target(job_id, epoch);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    assert_eq!(reply.status, 200, "ours put: {}", reply.json());

    // A foreign object written straight into the shared CAS directory exists
    // on disk but is outside this job's grant (no upload observation, no root).
    let gw_cas = Store::open(h.cas_dir.clone()).expect("gateway CAS handle");
    let foreign_payload = b"foreign-object-sitting-on-disk".to_vec();
    let foreign = gw_cas
        .put_blob(NS_BLOB, &mut foreign_payload.as_slice())
        .expect("foreign direct put");
    assert!(!foreign.chunked);
    let foreign_d = foreign.digest;
    assert_eq!(gw_cas.read(&foreign_d).unwrap(), foreign_payload);

    let random = sha256_of(b"does-not-exist-anywhere-scb1");
    let get_body = scb1_batch_get_json(job_id, epoch, &[ours_d, foreign_d.clone(), random]);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Post, SCB1_BATCH_GET_PATH, s, &get_body);
    assert_eq!(reply.status, 200);
    let records = decode_batch_get_response(&reply.body).expect("decode oracle response");
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].status, CAS_BATCH_STATUS_FOUND);
    assert_eq!(records[0].payload, ours);
    assert_eq!(
        records[1].status, CAS_BATCH_STATUS_NOT_FOUND,
        "a disk object outside the job grant must be reported not_found"
    );
    assert!(records[1].payload.is_empty());
    assert_eq!(records[1].digest, foreign_d.as_bytes());
    assert_eq!(records[2].status, CAS_BATCH_STATUS_NOT_FOUND);
    assert!(records[2].payload.is_empty());
}

#[test]
fn scb1_batch_put_chunks_before_chunk_index_verifies_in_order() {
    let job_id = "agent-scb1-chunks";
    let (_schema, _owner, h, node, _spec_sha, epoch, mut seq) =
        boot_golden("scb1_chunks", "node-scb1-ch", job_id);

    let (_scratch, local) = Scratch::open_store("scb1-chunk-client");
    let payload = deterministic_large_blob(4_718_592);
    let stored = local
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("local chunked put");
    assert!(stored.chunked);
    let file_d = stored.digest;
    let raw_idx = local
        .read_chunk_index_bytes(&file_d)
        .expect("raw chunk index");
    let idx = ChunkIndex::decode(&raw_idx).expect("decoded index");
    assert!(idx.chunks.len() >= 2);

    // Wire order: every Chunk entry first, the ChunkIndex last — the batch
    // processes strictly in order, so the index verifies against chunks that
    // earlier entries in the SAME batch just stored.
    let mut entries: Vec<(Digest, CasObjectKind, Vec<u8>)> = Vec::new();
    for chunk in &idx.chunks {
        let cbytes = local.read(&chunk.id).expect("chunk bytes");
        entries.push((chunk.id.clone(), CasObjectKind::Chunk, cbytes));
    }
    entries.push((file_d.clone(), CasObjectKind::ChunkIndex, raw_idx.clone()));
    let frame = scb1_batch_put_frame(&entries);
    let target = scb1_batch_put_target(job_id, epoch);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    assert_eq!(reply.status, 200, "chunk batch: {}", reply.json());
    reply.verify(&node.node_id, &node.boot_id, s);
    let resp: Scb1PutResponse = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(resp.stored, entries.len() as u64);
    assert_eq!(resp.deduped, 0);

    // batch-get the logical file digest serves the raw chunk-index bytes via
    // the same fallback as the single-object GET.
    let get_body = scb1_batch_get_json(job_id, epoch, std::slice::from_ref(&file_d));
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Post, SCB1_BATCH_GET_PATH, s, &get_body);
    assert_eq!(reply.status, 200);
    let records = decode_batch_get_response(&reply.body).expect("decode chunk get");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, CAS_BATCH_STATUS_FOUND);
    assert_eq!(records[0].payload, raw_idx);

    let gw_cas = Store::open(h.cas_dir.clone()).expect("gateway CAS handle");
    assert!(
        gw_cas.verify_stored_chunk_index(&file_d).is_ok(),
        "the gateway must verify the batch-installed index against its chunks"
    );
}

#[test]
fn scb1_batch_put_staging_budget_refuses_413_without_mutation() {
    let limits = StagingLimits::with_limits(64, 1024 * 1024, 600_000);
    let job_id = "agent-scb1-budget";
    let (_schema, _owner, h, node, _spec_sha, epoch, mut seq) =
        boot_golden_staging("scb1_budget", limits, "node-scb1-bud", job_id);

    let payload = vec![0x55u8; 128];
    let digest = sha256_of(&payload);
    let frame = scb1_batch_put_frame(&[(digest.clone(), CasObjectKind::Blob, payload)]);
    let target = scb1_batch_put_target(job_id, epoch);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    reply.assert_refused(Refusal::TooLarge, s);

    assert_eq!(h.gateway.staging_charged_bytes(job_id), 0);
    assert_eq!(h.gateway.cas_uploaded_len(job_id, epoch), 0);
    let gw_cas = Store::open(h.cas_dir.clone()).expect("gateway CAS handle");
    assert!(
        !gw_cas.has(&digest),
        "a budget-rejected batch must leave no object"
    );
}

#[test]
fn scb1_batch_routes_are_fenced_with_lease_fenced() {
    let job_id = "agent-scb1-fence";
    let (schema, owner, h, node, _spec_sha, epoch, mut seq) =
        boot_golden("scb1_fence", "node-scb1-fen", job_id);

    // Warm the job's process-local grant with one successful batch put.
    let payload = b"before-fence".to_vec();
    let digest = sha256_of(&payload);
    let frame = scb1_batch_put_frame(&[(digest.clone(), CasObjectKind::Blob, payload)]);
    let target = scb1_batch_put_target(job_id, epoch);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    assert_eq!(reply.status, 200, "warm put: {}", reply.json());

    fence_job_twice(&schema, &owner, job_id);

    // batch-get with the fenced epoch.
    let get_body = scb1_batch_get_json(job_id, epoch, std::slice::from_ref(&digest));
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Post, SCB1_BATCH_GET_PATH, s, &get_body);
    reply.assert_refused(Refusal::LeaseFenced, s);

    // batch-put with the fenced epoch query and a fully valid frame.
    let fenced_payload = b"after-fence".to_vec();
    let fenced_d = sha256_of(&fenced_payload);
    let fenced_frame = scb1_batch_put_frame(&[(fenced_d, CasObjectKind::Blob, fenced_payload)]);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &fenced_frame);
    reply.assert_refused(Refusal::LeaseFenced, s);
}

#[test]
fn scb1_batch_get_corrupt_object_is_status_zero_and_keeps_the_file_on_disk() {
    // Cross-repo audit fix: batch-get is a read-only query and must never
    // unlink a corrupt CAS slot. The single-object GET keeps the historical
    // `OnDamage::Remove` policy; the batch path passes `OnDamage::Keep` and
    // maps the hash mismatch to status `0` (no presence oracle), leaving the
    // damaged file on disk for a repair PUT / evidence.
    let job_id = "agent-scb1-corrupt";
    let (_schema, _owner, h, node, _spec_sha, epoch, mut seq) =
        boot_golden("scb1_corrupt", "node-scb1-cor", job_id);

    let payload = b"this-object-will-be-corrupted-on-disk".to_vec();
    let digest = sha256_of(&payload);
    let frame = scb1_batch_put_frame(&[(digest.clone(), CasObjectKind::Blob, payload.clone())]);
    let target = scb1_batch_put_target(job_id, epoch);
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Put, &target, s, &frame);
    assert_eq!(reply.status, 200, "put: {}", reply.json());
    let resp: Scb1PutResponse = serde_json::from_slice(&reply.body).expect("put json");
    assert_eq!(resp.stored, 1);

    // Physically corrupt the installed object through a second CAS handle on
    // the same root: same length, wrong hash (a real `CasError::Mismatch`).
    let gw_cas = Store::open(h.cas_dir.clone()).expect("gateway CAS handle");
    let object_path = gw_cas.object_path(&digest);
    assert!(
        object_path.is_file(),
        "batch-put must install the object at {object_path:?}"
    );
    let original = std::fs::read(&object_path).expect("object bytes");
    assert_eq!(original, payload);
    // CAS slots are installed read-only (mode 0444); the owner can chmod them
    // before overwriting to simulate physical corruption.
    let mut perms = std::fs::metadata(&object_path)
        .expect("object metadata")
        .permissions();
    perms.set_mode(0o644);
    std::fs::set_permissions(&object_path, perms).expect("chmod the CAS slot for corruption");
    let corrupted = vec![0xEE_u8; original.len()];
    std::fs::write(&object_path, &corrupted).expect("corrupt the object in place");

    // Authorized batch-get: the uploaded digest is still in this job's grant
    // view, so the read path (not the grant denial) handles the corruption.
    let get_body = scb1_batch_get_json(job_id, epoch, std::slice::from_ref(&digest));
    let s = scb1_next_seq(&mut seq);
    let reply = scb1_send(&h, &node, Method::Post, SCB1_BATCH_GET_PATH, s, &get_body);
    assert_eq!(reply.status, 200, "batch get status");
    let records = decode_batch_get_response(&reply.body).expect("decode corrupt response");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].digest, digest.as_bytes());
    assert_eq!(
        records[0].status, CAS_BATCH_STATUS_NOT_FOUND,
        "a corrupt authorized object is reported status 0 (not_found)"
    );
    assert!(records[0].payload.is_empty());

    // The read-only batch path must have KEPT the corrupt slot and its bytes
    // exactly as written. The old `cas.read` + `OnDamage::Remove` path
    // unlinked the file inside the verified read before the status-0 mapping.
    assert!(
        object_path.is_file(),
        "batch-get must not delete a corrupt object: {object_path:?}"
    );
    let on_disk = std::fs::read(&object_path).expect("corrupt file remains readable");
    assert_eq!(
        on_disk, corrupted,
        "the corrupt bytes must be left untouched"
    );
}
