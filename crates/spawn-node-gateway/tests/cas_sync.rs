//! End-to-end integration tests for cross-host D6 CAS incremental sync and
//! durable workspace checkpoints against live PostgreSQL + gateway HTTP server.

#![allow(clippy::disallowed_methods)]

#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_cas::{
    CHUNK_MAX, ChunkIndex, Digest, NS_BLOB, Snapshot, Store, Tree, TreeEntry, sha256_of,
};
use spawn_node_proto::agent::{HERDR_VERSION, SANDBOX_LABEL, SANDBOX_POOL};
use spawn_node_proto::cas_sync::{
    CasHaveResponse, CasObjectKind, CasObjectPutResponse, CheckpointResponse, cas_object_path,
    checkpoint_path,
};
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::{NodeSigner, Refusal, codec, json as wire_json};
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
        "versions": {HERDR_VERSION: "0.4.1"}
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
                "terminal": "t1",
                "working_dir": "spawn",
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
        ]),
        base_commit: None,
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
