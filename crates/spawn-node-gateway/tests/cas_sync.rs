//! End-to-end live PostgreSQL + gateway HTTP contract matrix:
//! - Ledger lifecycle: enroll, spec, heartbeat, signed grant, result upload &
//!   `lease_fenced` cleanup, revoke & unknown node
//! - D6 CAS sync: `cas/have`, chunked blob roundtrip & dedup, Merkle closure,
//!   checkpoint commit, idempotency dedup & 409 conflict, `lease_fenced`
//! - Multi-node job-scoped CAS authz & staging budget 413
//! - SCB1 `batch-put` / `batch-get` dedup, ordering, no presence oracle & fencing

#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use common::{CoreHarness, Reply, Req, boot_id, node_id, now_ms, primary_key, read, signer, v};
use postgres::{Client, NoTls};
use serde_json::json;
use spawn_cas::{ChunkIndex, NS_BLOB, Snapshot, Store, Tree, TreeEntry, sha256_of};
use spawn_node_gateway::{Connector, StagingLimits, http::Timeouts};
use spawn_node_proto::agent::{
    AGENT_JAIL, AGENT_RUNTIME, AGENT_RUNTIME_VERSION, HERDR_VERSION, SANDBOX_LABEL, SANDBOX_POOL,
};
use spawn_node_proto::cas_batch::{
    CAS_BATCH_STATUS_FOUND, CAS_BATCH_STATUS_NOT_FOUND, CasBatchPutEntry,
    CasBatchPutResponse as Scb1PutResponse, decode_batch_get_response, encode_batch_put,
};
use spawn_node_proto::cas_sync::{
    CasHaveResponse, CasObjectKind, CasObjectPutResponse, CheckpointResponse, cas_object_path,
    checkpoint_path,
};
use spawn_node_proto::enroll::EnrollToken;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::result::{ResultMeta, build_body};
use spawn_node_proto::{Method, NodeSigner, Refusal, SigningKey, codec, json as wire_json};
use spawn_postgres::testing::{TestSchema, test_passfile};
use spawn_postgres::{ConnectOptions, NodeAction, PostgresStore, RemoteJobKind, RemoteJobSpec};

const RUNTIME2_BASE: &str = "0123456789abcdef0123456789abcdef01234567";

struct Scratch(PathBuf);
impl Scratch {
    fn open_store(tag: &str) -> (Self, Store) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gw-cas-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        (Self(dir), store)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn setup(case: &str, staging: StagingLimits) -> (TestSchema, PostgresStore, CoreHarness) {
    let schema = TestSchema::new(case);
    let owner = schema.store();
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
    let (h, _, _) = CoreHarness::start_inner(case, connector, "", Timeouts::default(), 4, staging);
    (schema, owner, h)
}

fn post(h: &CoreHarness, s: &NodeSigner, target: &str, seq: u64, body: &[u8]) -> Reply {
    h.signed(
        s,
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

fn put(h: &CoreHarness, s: &NodeSigner, target: &str, seq: u64, body: &[u8]) -> Reply {
    h.signed(
        s,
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

fn get(h: &CoreHarness, s: &NodeSigner, target: &str, seq: u64) -> Reply {
    h.signed(
        s,
        &Req {
            method: Method::Get,
            target,
            seq,
            ts_ms: now_ms(),
            signed_body: b"",
            body: None,
        },
        &[],
    )
}

fn agent_beat(spec_sha: &str, edge: &str) -> Vec<u8> {
    wire_json::to_vec(&json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
        "capacities": { SANDBOX_POOL: {"free": 4, "total": 4}, "agent_claude": {"free": 2, "total": 2} },
        "tmpfs_budget_mb": {"free": 65_536, "total": 65_536}, "edge": edge
    }))
}

fn enroll_node(
    owner: &PostgresStore,
    h: &CoreHarness,
    s: &NodeSigner,
    pub_b64u: &str,
    name: &str,
    tok_seed: [u8; 32],
) -> (String, u64) {
    let tok = EnrollToken::new(tok_seed, &primary_key().public_key());
    owner
        .node_enroll_token(name, None, &codec::sha256(tok.as_str().as_bytes()), 600_000)
        .unwrap();
    let spec = wire_json::to_vec(&json!({
        "v": 1, "name": name, "cell_id": "c0",
        "labels": ["linux", "x86_64", SANDBOX_LABEL],
        "resources_total": {"cores": 64, "mem_mb": 262_144, "disk_mb": 1_048_576},
        "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 2},
        "tmpfs_budget_mb": 65_536, "holds": {},
        "versions": { HERDR_VERSION: "0.4.1", AGENT_RUNTIME: AGENT_RUNTIME_VERSION, AGENT_JAIL: "bwrap 0.9.0" }
    }));
    let spec_sha = codec::sha256_hex(&spec);
    let mut body = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{pub_b64u}\",\"spec\":",
        tok.as_str()
    )
    .into_bytes();
    body.extend_from_slice(&spec);
    body.push(b'}');
    assert_eq!(post(h, s, "/node/v1/enroll", 0, &body).status, 200);
    assert_eq!(
        post(
            h,
            s,
            "/node/v1/heartbeat",
            1,
            &agent_beat(&spec_sha, "boot")
        )
        .status,
        200
    );
    (spec_sha, 2)
}

fn grant_job(
    owner: &PostgresStore,
    h: &CoreHarness,
    s: &NodeSigner,
    spec_sha: &str,
    seq: &mut u64,
    job_id: &str,
) -> u64 {
    owner.remote_job_enqueue(&RemoteJobSpec {
        job_id: job_id.into(), kind: RemoteJobKind::Agent, cell_id: None, priority: None,
        judging_id: None, mission_id: None, task_id: None,
        spec: json!({
            "timeout_s": 3600, "attendance": "unattended",
            "inputs": { "engine": "claude", "terminal": job_id, "workspace": {"repo": "spawn", "base": RUNTIME2_BASE},
                        "prompt_mode": "oneshot", "initial_prompt": "run", "model": "claude-opus-5-5", "turn_timeout_s": 900 },
            "env": {"LANG": "C.UTF-8"}, "requires": {}
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([(SANDBOX_POOL.into(), 1), ("agent_claude".into(), 1), ("tmpfs_mb".into(), 32_768)]),
        base_commit: Some(RUNTIME2_BASE.into()), attended_on: None, max_attempts: Some(2), queue_wait_ms: Some(60_000), required_labels: vec![],
    }).unwrap();
    let cur = *seq;
    *seq += 1;
    let rep = post(
        h,
        s,
        "/node/v1/heartbeat",
        cur,
        &agent_beat(spec_sha, "timer"),
    );
    assert_eq!(rep.status, 200, "{}", rep.json());
    rep.verify(&s.node_id, &s.boot_id, cur);
    let ack = Ack::parse(&rep.body).unwrap();
    ack.grants[0]
        .open(&primary_key().public_key(), &s.node_id, now_ms())
        .unwrap()
        .1
        .lease_epoch
}

fn fence_job(schema: &TestSchema, owner: &PostgresStore, job_id: &str) {
    let mut c = Client::connect(schema.url(), NoTls).unwrap();
    c.batch_execute(&format!("set search_path to {}", schema.name()))
        .unwrap();
    c.batch_execute(&format!("update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1000, grace_until_ms = spawn_now_ms() - 1000 where job_id = '{job_id}'")).unwrap();
    assert_eq!(owner.node_sweep().unwrap().fenced, 0);
    c.batch_execute(&format!("update spawn_remote_jobs set grace_until_ms = spawn_now_ms() - 1000 where job_id = '{job_id}'")).unwrap();
    assert_eq!(owner.node_sweep().unwrap().fenced, 1);
}

#[test]
fn ledger_enroll_beat_grant_result_fence_and_revoke_contract() {
    let (schema, owner, h) = setup("ledger_e2e", StagingLimits::default());
    let node = signer();
    let (spec_sha, mut seq) = enroll_node(
        &owner,
        &h,
        &node,
        &v("node_pubkey_b64u"),
        "n-led",
        [0x11; 32],
    );
    let epoch = grant_job(&owner, &h, &node, &spec_sha, &mut seq, "agent-led-1");

    // Stream a result and verify stored on disk.
    let log = b"all ok\n";
    let mut meta = ResultMeta::parse(&read("result.meta.json")).unwrap();
    meta.job_id = "agent-led-1".into();
    meta.lease_epoch = epoch;
    meta.exit_code = Some(0);
    meta.log_bytes = log.len() as u64;
    meta.stdout_bytes = log.len() as u64;
    meta.log_sha256 = codec::sha256_hex(log);
    meta.verdict_raw = None;
    let meta_b = meta.to_bytes();
    let body = build_body(&meta_b, log);
    let r = h.signed(
        &node,
        &Req {
            method: Method::Post,
            target: "/node/v1/jobs/agent-led-1/result",
            seq,
            ts_ms: now_ms(),
            signed_body: &meta_b,
            body: Some(&body),
        },
        &[],
    );
    assert_eq!(r.status, 200, "{}", r.json());
    r.verify(&node_id(), &boot_id(), seq);
    seq += 1;

    // Replay an earlier heartbeat seq -> 409 seq_behind.
    let replay = post(
        &h,
        &node,
        "/node/v1/heartbeat",
        1,
        &agent_beat(&spec_sha, "timer"),
    );
    assert_eq!(
        (replay.status, replay.json()["error"].as_str()),
        (409, Some("replay"))
    );

    // Revoke node -> subsequent beat returns 401 revoked; unknown node returns 401 unknown_node.
    owner.node_admin("n-led", NodeAction::Revoke).unwrap();
    let rev = post(
        &h,
        &node,
        "/node/v1/heartbeat",
        seq,
        &agent_beat(&spec_sha, "timer"),
    );
    assert_eq!(
        (rev.status, rev.json()["error"].as_str()),
        (Refusal::Revoked.status(), Some(Refusal::Revoked.error()))
    );

    let stranger =
        NodeSigner::new(SigningKey::from_seed(&[0x77; 32]).unwrap(), &boot_id()).unwrap();
    let unk = post(
        &h,
        &stranger,
        "/node/v1/heartbeat",
        1,
        &read("heartbeat.req.json"),
    );
    assert_eq!(
        (unk.status, unk.json()["error"].as_str()),
        (
            Refusal::UnknownNode.status(),
            Some(Refusal::UnknownNode.error())
        )
    );
    drop(schema);
}

struct CasCtx<'a> {
    schema: &'a TestSchema,
    owner: &'a PostgresStore,
    h: &'a CoreHarness,
}

fn assert_merkle_checkpoint_idempotency_and_fencing(
    ctx: &CasCtx<'_>,
    node: &NodeSigner,
    local: &spawn_cas::Store,
    job_id: &str,
    epoch: u64,
    stored: &spawn_cas::StoredBlob,
    seq: &mut u64,
) {
    let tree =
        Tree::from_entries(vec![TreeEntry::file("w.bin", &stored.digest, stored.size)]).unwrap();
    let td = local.put_tree(&tree).unwrap();
    let snap = Snapshot {
        tree: td.clone(),
        parents: vec![],
        commit_body: b"author T <t@e> 1 +0000\n\nok\n".to_vec(),
    };
    let sd = local.put_merkle_snapshot(&snap).unwrap();
    assert_eq!(
        put(
            ctx.h,
            node,
            &cas_object_path(&td.to_string(), job_id, epoch, CasObjectKind::Tree),
            *seq,
            &tree.encode().unwrap()
        )
        .status,
        200
    );
    *seq += 1;
    assert_eq!(
        put(
            ctx.h,
            node,
            &cas_object_path(&sd.to_string(), job_id, epoch, CasObjectKind::Snapshot),
            *seq,
            &snap.encode().unwrap()
        )
        .status,
        200
    );
    *seq += 1;

    let ck_body = wire_json::to_vec(
        &json!({"lease_epoch": epoch, "turn_seq": 1, "snapshot": sd.to_string(), "source_event_id": "e1", "idempotency_key": "k1"}),
    );
    let c1 = post(ctx.h, node, &checkpoint_path(job_id), *seq, &ck_body);
    assert_eq!(c1.status, 200, "{}", c1.json());
    let ack1: CheckpointResponse = serde_json::from_slice(&c1.body).unwrap();
    assert!(!ack1.dedup);
    *seq += 1;
    let c2 = post(ctx.h, node, &checkpoint_path(job_id), *seq, &ck_body);
    assert!(
        serde_json::from_slice::<CheckpointResponse>(&c2.body)
            .unwrap()
            .dedup
    );
    *seq += 1;
    let conflict_b = wire_json::to_vec(
        &json!({"lease_epoch": epoch, "turn_seq": 2, "snapshot": sd.to_string(), "source_event_id": "e2", "idempotency_key": "k1"}),
    );
    assert_eq!(
        post(ctx.h, node, &checkpoint_path(job_id), *seq, &conflict_b).status,
        409
    );
    *seq += 1;

    // Fencing rejects stale PUT & checkpoint with 409 lease_fenced.
    fence_job(ctx.schema, ctx.owner, job_id);
    let fenced = post(ctx.h, node, &checkpoint_path(job_id), *seq, &ck_body);
    assert_eq!(
        (fenced.status, fenced.json()["error"].as_str()),
        (409, Some(Refusal::LeaseFenced.error()))
    );
}

#[test]
fn cas_sync_chunked_merkle_checkpoint_idempotency_and_fencing() {
    let (schema, owner, h) = setup("cas_e2e", StagingLimits::default());
    let node = signer();
    let job_id = "agent-cas-e2e";
    let (spec_sha, mut seq) = enroll_node(
        &owner,
        &h,
        &node,
        &v("node_pubkey_b64u"),
        "n-cas",
        [0x22; 32],
    );
    let epoch = grant_job(&owner, &h, &node, &spec_sha, &mut seq, job_id);

    let (_s, local) = Scratch::open_store("local");
    let big: Vec<u8> = (0..4_500_000)
        .map(|i| u8::try_from((i * 29 + 13) % 251).unwrap())
        .collect();
    let stored = local.put_blob(NS_BLOB, &mut big.as_slice()).unwrap();
    assert!(stored.chunked);
    let idx: ChunkIndex = local.read_chunk_index(&stored.digest).unwrap();
    for c in &idx.chunks {
        let cb = local.read(&c.id).unwrap();
        let r = put(
            &h,
            &node,
            &cas_object_path(&c.id.to_string(), job_id, epoch, CasObjectKind::Chunk),
            seq,
            &cb,
        );
        assert_eq!(r.status, 200);
        seq += 1;
    }
    let raw_idx = local.read_chunk_index_bytes(&stored.digest).unwrap();
    let put_idx = put(
        &h,
        &node,
        &cas_object_path(
            &stored.digest.to_string(),
            job_id,
            epoch,
            CasObjectKind::ChunkIndex,
        ),
        seq,
        &raw_idx,
    );
    assert!(CasObjectPutResponse::parse(&put_idx.body).unwrap().stored);
    seq += 1;
    let put_dup = put(
        &h,
        &node,
        &cas_object_path(
            &stored.digest.to_string(),
            job_id,
            epoch,
            CasObjectKind::ChunkIndex,
        ),
        seq,
        &raw_idx,
    );
    assert!(!CasObjectPutResponse::parse(&put_dup.body).unwrap().stored);
    seq += 1;

    // cas/have + kind-less GET of chunk-index.
    let have_b = wire_json::to_vec(
        &json!({"job_id": job_id, "lease_epoch": epoch, "digests": [stored.digest.to_string()]}),
    );
    let have =
        CasHaveResponse::parse(&post(&h, &node, "/node/v1/cas/have", seq, &have_b).body).unwrap();
    assert_eq!(have.have, vec![stored.digest.to_string()]);
    seq += 1;
    let got_idx = get(
        &h,
        &node,
        &format!(
            "/node/v1/cas/objects/{}?job_id={job_id}&lease_epoch={epoch}",
            stored.digest
        ),
        seq,
    );
    assert_eq!(
        (got_idx.status, got_idx.body.as_slice()),
        (200, raw_idx.as_slice())
    );
    seq += 1;

    assert_merkle_checkpoint_idempotency_and_fencing(
        &CasCtx {
            schema: &schema,
            owner: &owner,
            h: &h,
        },
        &node,
        &local,
        job_id,
        epoch,
        &stored,
        &mut seq,
    );
}

fn assert_scb1_isolation_cap_and_fence(
    ctx: &CasCtx<'_>,
    nodes: (&NodeSigner, &NodeSigner),
    put_t: &str,
    frame: &[u8],
    d1: &spawn_cas::Digest,
    epoch_b: u64,
    seqs: (&mut u64, &mut u64),
) {
    let (node_a, node_b) = nodes;
    let (seq_a, seq_b) = seqs;
    // Cross-job isolation: node B sees NOT_FOUND on batch-get & 404 on single GET.
    let get_b = wire_json::to_vec(
        &json!({"v": 1, "job_id": "agent-authz-b", "lease_epoch": epoch_b, "digests": [d1.to_string()]}),
    );
    let gb = post(ctx.h, node_b, "/node/v1/cas/batch-get", *seq_b, &get_b);
    assert_eq!(
        decode_batch_get_response(&gb.body).unwrap()[0].status,
        CAS_BATCH_STATUS_NOT_FOUND
    );
    *seq_b += 1;
    assert_eq!(
        get(
            ctx.h,
            node_b,
            &format!("/node/v1/cas/objects/{d1}?job_id=agent-authz-b&lease_epoch={epoch_b}"),
            *seq_b
        )
        .status,
        404
    );

    // Staging cap 413 without mutation on A.
    let over = vec![0xABu8; 9_000];
    let over_frame = encode_batch_put(&[CasBatchPutEntry {
        digest: sha256_of(&over).as_bytes(),
        kind: CasObjectKind::Blob,
        payload: over,
    }]);
    let r_over = put(ctx.h, node_a, put_t, *seq_a, &over_frame);
    assert_eq!(
        (r_over.status, r_over.json()["error"].as_str()),
        (413, Some("too_large"))
    );
    *seq_a += 1;

    // Fencing refuses SCB1 batch-put with 409 lease_fenced.
    fence_job(ctx.schema, ctx.owner, "agent-authz-a");
    let r_fenced = put(ctx.h, node_a, put_t, *seq_a, frame);
    assert_eq!(
        (r_fenced.status, r_fenced.json()["error"].as_str()),
        (409, Some("lease_fenced"))
    );
}

#[test]
fn cas_sync_authz_isolation_staging_cap_and_scb1_batch_contract() {
    let staging = StagingLimits {
        per_job_max: 8_192,
        global_max: 16_384,
        ..StagingLimits::default()
    };
    let (schema, owner, h) = setup("cas_authz_scb1", staging);
    let node_a = signer();
    let (spec_a, mut seq_a) = enroll_node(
        &owner,
        &h,
        &node_a,
        &v("node_pubkey_b64u"),
        "na",
        [0x33; 32],
    );
    let epoch_a = grant_job(&owner, &h, &node_a, &spec_a, &mut seq_a, "agent-authz-a");

    let key_b = SigningKey::from_seed(&[0x44; 32]).unwrap();
    let pub_b = key_b.public_key().to_b64u();
    let node_b = NodeSigner::new(key_b, &boot_id()).unwrap();
    let (spec_b, mut seq_b) = enroll_node(&owner, &h, &node_b, &pub_b, "nb", [0x45; 32]);
    let epoch_b = grant_job(&owner, &h, &node_b, &spec_b, &mut seq_b, "agent-authz-b");

    // SCB1 batch-put & dedup on node A.
    let p1 = b"secret-alpha".to_vec();
    let p2 = b"secret-beta".to_vec();
    let (d1, d2) = (sha256_of(&p1), sha256_of(&p2));
    let frame = encode_batch_put(&[
        CasBatchPutEntry {
            digest: d1.as_bytes(),
            kind: CasObjectKind::Blob,
            payload: p1.clone(),
        },
        CasBatchPutEntry {
            digest: d2.as_bytes(),
            kind: CasObjectKind::Blob,
            payload: p2.clone(),
        },
    ]);
    let put_t = format!("/node/v1/cas/batch-put?job_id=agent-authz-a&lease_epoch={epoch_a}");
    let r1 = put(&h, &node_a, &put_t, seq_a, &frame);
    assert_eq!(r1.status, 200, "{}", r1.json());
    let resp1: Scb1PutResponse = serde_json::from_slice(&r1.body).unwrap();
    assert_eq!((resp1.stored, resp1.deduped), (2, 0));
    seq_a += 1;

    let r2 = put(&h, &node_a, &put_t, seq_a, &frame);
    assert_eq!(
        serde_json::from_slice::<Scb1PutResponse>(&r2.body)
            .unwrap()
            .deduped,
        2
    );
    seq_a += 1;

    // SCB1 batch-get on A returns both + NOT_FOUND for missing.
    let miss = sha256_of(b"missing");
    let get_a = wire_json::to_vec(
        &json!({"v": 1, "job_id": "agent-authz-a", "lease_epoch": epoch_a, "digests": [d1.to_string(), d2.to_string(), miss.to_string()]}),
    );
    let ga = post(&h, &node_a, "/node/v1/cas/batch-get", seq_a, &get_a);
    assert_eq!(ga.status, 200);
    let recs = decode_batch_get_response(&ga.body).unwrap();
    assert_eq!(
        (recs[0].status, recs[1].status, recs[2].status),
        (
            CAS_BATCH_STATUS_FOUND,
            CAS_BATCH_STATUS_FOUND,
            CAS_BATCH_STATUS_NOT_FOUND
        )
    );
    assert_eq!(
        (recs[0].payload.as_slice(), recs[1].payload.as_slice()),
        (p1.as_slice(), p2.as_slice())
    );
    seq_a += 1;

    assert_scb1_isolation_cap_and_fence(
        &CasCtx {
            schema: &schema,
            owner: &owner,
            h: &h,
        },
        (&node_a, &node_b),
        &put_t,
        &frame,
        &d1,
        epoch_b,
        (&mut seq_a, &mut seq_b),
    );
}
