//! End-to-end integration tests for cross-host D6 CAS incremental sync and
//! durable workspace checkpoints against live PostgreSQL + gateway HTTP server.

#![allow(clippy::disallowed_methods)]

#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_cas::{
    CHUNK_MAX, ChunkIndex, Digest, NS_BLOB, Snapshot, Store, Tree, TreeEntry, sha256_of,
};
use spawn_node_gateway::StagingLimits;
use spawn_node_proto::agent::{
    AGENT_JAIL, AGENT_RUNTIME, AGENT_RUNTIME_VERSION, HERDR_VERSION, SANDBOX_LABEL, SANDBOX_POOL,
};
use spawn_node_proto::cas_sync::{
    CasHaveResponse, CasObjectKind, CasObjectPutResponse, CheckpointResponse, cas_object_path,
    checkpoint_path,
};
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::{Method, NodeSigner, Refusal, codec, json as wire_json};
use spawn_postgres::testing::{TestSchema, test_passfile};
use spawn_postgres::{ConnectOptions, PostgresStore, RemoteJobKind, RemoteJobSpec};

use common::{Harness, Reply, boot_id, node_id, now_ms, primary_key, signer, v};

struct Scratch(PathBuf);

impl Scratch {
    fn open_store(name: &str) -> (Self, Store) {
        let dir = std::env::temp_dir().join(format!("gw-cas-{name}-{}", std::process::id()));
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

    fn get_object(&mut self, digest: &Digest, kind: Option<CasObjectKind>) -> Reply {
        let target = match kind {
            Some(k) => cas_object_path(&digest.to_string(), self.job_id, self.epoch, k),
            None => format!(
                "/node/v1/cas/objects/{digest}?job_id={}&lease_epoch={}",
                self.job_id, self.epoch
            ),
        };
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
    let beat_bytes = wire_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "state": "idle",
        "spec_sha256": spec_sha,
        "capacities": {
            SANDBOX_POOL: {"free": 4, "total": 4},
            "agent_claude": {"free": 2, "total": 2}
        },
        "tmpfs_budget_mb": {"free": 65_536, "total": 65_536},
        "edge": "timer"
    }));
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

    let beat_bytes = wire_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "state": "idle",
        "spec_sha256": spec_sha,
        "capacities": {
            SANDBOX_POOL: {"free": 4, "total": 4},
            "agent_claude": {"free": 2, "total": 2}
        },
        "tmpfs_budget_mb": {"free": 65_536, "total": 65_536},
        "edge": "boot"
    }));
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
    };
    owner.remote_job_enqueue(&spec).expect("enqueue agent");

    let beat_bytes = wire_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "state": "idle",
        "spec_sha256": spec_sha,
        "capacities": {
            SANDBOX_POOL: {"free": 4, "total": 4},
            "agent_claude": {"free": 2, "total": 2}
        },
        "tmpfs_budget_mb": {"free": 65_536, "total": 65_536},
        "edge": "timer"
    }));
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
    let get_with_kind = client.get_object(file_digest, Some(CasObjectKind::ChunkIndex));
    assert_eq!(get_with_kind.status, 200);
    assert_eq!(get_with_kind.body, raw_idx);

    let get_no_kind = client.get_object(file_digest, None);
    assert_eq!(get_no_kind.status, 200);
    assert_eq!(get_no_kind.body, raw_idx);

    let decoded_idx = ChunkIndex::decode(&get_with_kind.body).expect("decode idx");
    for chunk in &decoded_idx.chunks {
        let g = client.get_object(&chunk.id, Some(CasObjectKind::Chunk));
        assert_eq!(g.status, 200);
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
    let (seq_used, bad) = client.post_checkpoint(&json!({
        "lease_epoch": client.epoch,
        "turn_seq": 1,
        "snapshot": built.snap_digest.to_string(),
        "source_event_id": "evt-bad",
        "idempotency_key": "ckpt-incomplete"
    }));
    bad.assert_refused(Refusal::BadRequest, seq_used);

    let mut admin = admin_client(schema);
    let rows: i64 = admin
        .query_one("select count(*) from spawn_remote_checkpoints", &[])
        .unwrap()
        .get(0);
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

    let req = json!({
        "lease_epoch": client.epoch,
        "turn_seq": 1,
        "snapshot": built.snap_digest.to_string(),
        "source_event_id": "evt-001",
        "idempotency_key": "idem-001"
    });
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
    let fenced_get = client.get_object(seed_digest, Some(CasObjectKind::Blob));
    fenced_get.assert_refused(Refusal::LeaseFenced, get_seq);

    let put_seq = client.seq;
    let fenced_put = client.put_object(&sha256_of(b"fenced"), CasObjectKind::Blob, b"fenced");
    fenced_put.assert_refused(Refusal::LeaseFenced, put_seq);

    let (ckpt_seq, fenced_ckpt) = client.post_checkpoint(&json!({
        "lease_epoch": client.epoch,
        "turn_seq": 2,
        "snapshot": snap_digest.to_string(),
        "source_event_id": "evt-002",
        "idempotency_key": "idem-002"
    }));
    fenced_ckpt.assert_refused(Refusal::LeaseFenced, ckpt_seq);
}

#[test]
fn cas_sync_have_chunked_roundtrip_merkle_closure_checkpoint_and_fencing() {
    let (schema, owner, h) = setup("gw_cas_sync_e2e");
    let node = signer();
    let (spec_sha, mut seq) =
        enroll_and_beat_agent(&owner, &h, &node, &v("node_pubkey_b64u"), "node-cas-1");
    let job_id = "agent-cassync-0001";
    let epoch = grant_agent_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);

    let (_local_scratch, local) = Scratch::open_store("client1");
    let gw_cas = Store::open(h.cas_dir.clone()).expect("open gateway cas");
    let seed_digest = gw_cas
        .put_bytes(NS_BLOB, b"shared-seed-object")
        .expect("seed");
    let new_digest = sha256_of(b"brand-new-file");
    let missing_chunked = sha256_of(&deterministic_large_blob(4_718_592));

    let mut client = NodeClient {
        h: &h,
        signer: &node,
        job_id,
        epoch,
        seq,
    };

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
    let oversized_digest = sha256_of(&oversized);
    let too_large = client.put_object(&oversized_digest, CasObjectKind::Blob, &oversized);
    too_large.assert_refused(Refusal::TooLarge, client.seq - 1);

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
    let (_schema, owner, h) = setup_with_staging("pr399_cap_no_write", limits);
    let node = signer();
    let (spec_sha, mut seq) =
        enroll_and_beat_agent(&owner, &h, &node, &v("node_pubkey_b64u"), "node-pr399-cap");
    let job_id = "agent-pr399-cap-01";
    let epoch = grant_agent_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);
    let mut client = NodeClient {
        h: &h,
        signer: &node,
        job_id,
        epoch,
        seq,
    };

    // 100 bytes against a 16-byte per-job cap; digest matches the body so
    // the request reaches the budget check rather than payload validation.
    let body = deterministic_large_blob(100);
    let digest = sha256_of(&body);
    let put_seq = client.seq;
    let reply = client.put_object(&digest, CasObjectKind::Blob, &body);
    reply.assert_refused(Refusal::TooLarge, put_seq);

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
    let (_schema, owner, h) = setup_with_staging("pr399_release_retry", limits);
    let node = signer();
    let (spec_sha, mut seq) =
        enroll_and_beat_agent(&owner, &h, &node, &v("node_pubkey_b64u"), "node-pr399-rel");
    let job_id = "agent-pr399-rel-01";
    let epoch = grant_agent_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);
    let mut client = NodeClient {
        h: &h,
        signer: &node,
        job_id,
        epoch,
        seq,
    };

    let body = vec![0x5a_u8; 64]; // exactly the per-job cap
    let digest = sha256_of(&body);
    let tmp = h.cas_dir.join("tmp");
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o555)).expect("chmod tmp ro");

    let fail_seq = client.seq;
    let failed = client.put_object(&digest, CasObjectKind::Blob, &body);
    failed.assert_refused(Refusal::Unavailable, fail_seq);

    // Restore the write bit; the handler's error path must already have
    // returned the 64 reserved bytes to the budget.
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("chmod tmp rw");

    let ok_seq = client.seq;
    let retry = client.put_object(&digest, CasObjectKind::Blob, &body);
    assert_eq!(
        retry.status,
        200,
        "retry after write-error release: {}",
        retry.json()
    );
    retry.verify(&node_id(), &boot_id(), ok_seq);
    let ack = CasObjectPutResponse::parse(&retry.body).expect("put ack");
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
    let mut client = NodeClient {
        h: &h,
        signer: &node,
        job_id,
        epoch: epoch1,
        seq,
    };

    // A complete small closure uploaded under epoch 1: 400-byte blob plus
    // its tree and snapshot (all count against the 2000-byte per-job cap).
    let blob = deterministic_large_blob(400);
    let blob_digest = sha256_of(&blob);
    let blob_reply = client.put_object(&blob_digest, CasObjectKind::Blob, &blob);
    assert_eq!(blob_reply.status, 200, "blob: {}", blob_reply.json());
    blob_reply.verify(&node_id(), &boot_id(), client.seq - 1);
    assert!(
        CasObjectPutResponse::parse(&blob_reply.body)
            .unwrap()
            .stored
    );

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
    let stale_digest = sha256_of(&stale_body);
    let put_seq = client.seq;
    let fenced_put = client.put_object(&stale_digest, CasObjectKind::Blob, &stale_body);
    fenced_put.assert_refused(Refusal::LeaseFenced, put_seq);

    // The checkpoint reaches the ledger (its closure is fully present) and
    // is refused fenced; the second terminal-clear arm runs as well.
    let (ckpt_seq, fenced_ckpt) = client.post_checkpoint(&json!({
        "lease_epoch": epoch1,
        "turn_seq": 1,
        "snapshot": built.snap_digest.to_string(),
        "source_event_id": "evt-fence-1",
        "idempotency_key": "idem-fence-1"
    }));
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
    let full_digest = sha256_of(&full_body);
    let full_seq = client.seq;
    let full_reply = client.put_object(&full_digest, CasObjectKind::Blob, &full_body);
    assert_eq!(
        full_reply.status,
        200,
        "cap-sized PUT after rollover: {}",
        full_reply.json()
    );
    full_reply.verify(&node_id(), &boot_id(), full_seq);
    let ack = CasObjectPutResponse::parse(&full_reply.body).expect("put ack");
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
    let (schema, owner, h) = setup_with_staging("pr399_ttl_resume", limits);
    let node = signer();
    let (spec_sha, mut seq) =
        enroll_and_beat_agent(&owner, &h, &node, &v("node_pubkey_b64u"), "node-pr399-ttl");
    let job_id = "agent-pr399-ttl-01";
    let epoch = grant_agent_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);
    let mut client = NodeClient {
        h: &h,
        signer: &node,
        job_id,
        epoch,
        seq,
    };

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
        &json!({
            "lease_epoch": epoch,
            "turn_seq": 1,
            "snapshot": built.snap_digest.to_string(),
            "source_event_id": "evt-ttl-1",
            "idempotency_key": "idem-ttl-1"
        }),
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
    let rows: i64 = admin
        .query_one("select count(*) from spawn_remote_checkpoints", &[])
        .unwrap()
        .get(0);
    assert_eq!(rows, 1, "exactly one durable checkpoint row");
}
