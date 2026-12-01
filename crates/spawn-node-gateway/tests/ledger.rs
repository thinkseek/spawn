//! The gateway over a real ledger (PostgreSQL, `SPAWN_TEST_DATABASE_URL`, a
//! schema per test), logged in as the schema's restricted
//! `spawn_node_gateway` login (`spawn_postgres::role_url_with_passfile`), with the
//! fixtures' node and primary keys: enroll with the fixture token, beats,
//! a signed grant, a streamed result and its `lease_fenced` twin (whose
//! files are removed), spec, replay, verify-then-commit's rollback, a
//! cache hit's zero database calls, range GETs, revoke and an unknown node.

// Each test binary uses part of the shared helpers.
#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use common::{
    Harness, Reply, Req, boot_id, node_id, now_ms, primary_key, read, signer, stranger, v,
};
use serde_json::json;
use spawn_node_gateway::config::DEFAULT_WORKERS;
use spawn_node_gateway::http::Timeouts;
use spawn_node_gateway::{NodeAgentEventsAnswer, ResultAnswer, SpecAnswer};
use spawn_node_proto::enroll::{EnrollAnswer, EnrollToken};
use spawn_node_proto::grant::JobKind;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::result::ResultMeta;
use spawn_node_proto::{Method, NodeSigner, Refusal, SigningKey};
use spawn_postgres::testing::{TestDatabase, TestSchema};
use spawn_postgres::{
    ConnectOptions, NodeAction, PostgresStore, RemoteJobKind, RemoteJobProgress, RemoteJobSpec,
    RemoteJobState,
};

const JOB: &str = "gate-0123456789ab-k3x9q2ma";

/// The test URL with `schema` as its search path.
fn schema_url(schema: &TestSchema) -> String {
    let url = schema.url();
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}options=-csearch_path%3D{}", schema.name())
}

/// The owner's store in a fresh schema and a gateway logged in as the
/// schema's `spawn_node_gateway` login.
fn setup(case: &str) -> (TestSchema, PostgresStore, Harness) {
    let schema = TestSchema::new(case);
    let owner = schema.store();
    let gateway_url =
        spawn_postgres::role_url_with_passfile(&schema_url(&schema), "spawn_node_gateway", None)
            .expect("the login's URL");
    let harness = Harness::start(
        case,
        Arc::new(move || {
            PostgresStore::connect_with_options(&gateway_url, &ConnectOptions::default())
                .map_err(|error| error.to_string())
        }),
    );
    (schema, owner, harness)
}

fn token() -> EnrollToken {
    EnrollToken::from_file_contents(&String::from_utf8(read("enroll.token.txt")).unwrap()).unwrap()
}

fn enroll_body(spec: &[u8]) -> Vec<u8> {
    let mut body = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{}\",\"spec\":",
        token().as_str(),
        v("node_pubkey_b64u")
    )
    .into_bytes();
    body.extend_from_slice(spec);
    body.push(b'}');
    body
}

/// Enroll the fixture node as `n252`.
fn enroll(owner: &PostgresStore, harness: &Harness) -> Reply {
    let token_sha: [u8; 32] = spawn_node_proto::codec::sha256(token().as_str().as_bytes());
    owner
        .node_enroll_token("n252", None, &token_sha, 600_000)
        .expect("a token");
    harness.post(
        &signer(),
        "/node/v1/enroll",
        0,
        &enroll_body(&read("spec.json")),
    )
}

fn beat(harness: &Harness, signer: &NodeSigner, seq: u64) -> Reply {
    harness.post(signer, "/node/v1/heartbeat", seq, v("beat_body").as_bytes())
}

fn job(id: &str) -> RemoteJobSpec {
    RemoteJobSpec {
        job_id: id.to_string(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"timeout_s": 600}),
        requires: BTreeMap::from([("pg".to_string(), "16".to_string())]),
        cost: BTreeMap::from([("gate_sandbox".to_string(), 1)]),
        base_commit: None,
        max_attempts: None,
        queue_wait_ms: None,
    }
}

fn result_body(job_id: &str, epoch: u64, log: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let meta = ResultMeta {
        v: 1,
        job_id: job_id.to_string(),
        lease_epoch: epoch,
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        self_fenced: false,
        seconds: 12,
        verdict_raw: None,
        stdout_bytes: 0,
        log_bytes: log.len() as u64,
        log_sha256: spawn_node_proto::codec::sha256_hex(log),
        truncated: None,
        inputs: None,
        env: None,
        wrapper_error: None,
    };
    let line = meta.to_bytes();
    let body = spawn_node_proto::result::build_body(&line, log);
    (line, body)
}

fn post_result(harness: &Harness, seq: u64, job_id: &str, line: &[u8], body: &[u8]) -> Reply {
    harness.signed(
        &signer(),
        &Req {
            method: Method::Post,
            target: &format!("/node/v1/jobs/{job_id}/result"),
            seq,
            ts_ms: now_ms(),
            signed_body: line,
            body: Some(body),
        },
        &[],
    )
}

#[test]
fn enroll_beat_grant_result_and_their_refusals() {
    let (_schema, owner, harness) = setup("gw_flow");
    enroll_and_first_beats(&owner, &harness);
    granted(&owner, &harness);
    results(&owner, &harness);
    let digest = spec_and_artifacts(&harness);
    replay_rollback_and_revoke(&owner, &harness, &digest);
}

/// Enroll (proof of possession, the token consumed, the primary pinned),
/// a first beat, and a cache hit's forged beat.
fn enroll_and_first_beats(owner: &PostgresStore, harness: &Harness) {
    let node = signer();
    // Enroll: proof of possession, the token consumed, the primary pinned.
    let enrolled = enroll(owner, harness);
    assert_eq!(enrolled.status, 200, "{}", enrolled.json());
    enrolled.verify(&node_id(), &boot_id(), 0);
    let answer: EnrollAnswer = serde_json::from_slice(&enrolled.body).unwrap();
    assert_eq!(
        token().accept_primary(&answer.primary_pubkey).unwrap(),
        primary_key().public_key()
    );
    let row = owner.node_v1("n252").unwrap().unwrap();
    assert_eq!(row.node_id.as_deref(), Some(node_id().as_str()));
    assert_eq!(
        row.spec_sha256.as_deref(),
        Some(v("spec_sha256").as_str()),
        "the spec's bytes as received are hashed"
    );
    // The token is good once.
    let again = harness.post(
        &node,
        "/node/v1/enroll",
        0,
        &enroll_body(&read("spec.json")),
    );
    again.assert_refused(Refusal::UnknownNode, 0);

    // A first beat: nothing queued, the spec held.
    let first = beat(harness, &node, 1);
    assert_eq!(first.status, 200, "{}", first.json());
    first.verify(&node_id(), &boot_id(), 1);
    let ack = Ack::parse(&first.body).unwrap();
    assert!(!ack.need_spec && ack.grants.is_empty());

    // A cache hit refuses a bad signature with no database call.
    let calls = harness.gateway.db_calls();
    let forged = forged_beat(harness, 2);
    forged.assert_refused(Refusal::BadSignature, 2);
    assert_eq!(harness.gateway.db_calls(), calls, "zero database calls");
}

/// A queued job, granted with its exact bytes signed.
fn granted(owner: &PostgresStore, harness: &Harness) {
    let node = signer();
    // A job: granted, its exact bytes signed.
    owner.remote_job_enqueue(&job(JOB)).unwrap();
    let granted = beat(harness, &node, 3);
    assert_eq!(granted.status, 200);
    granted.verify(&node_id(), &boot_id(), 3);
    let ack = Ack::parse(&granted.body).unwrap();
    assert_eq!(ack.grants.len(), 1);
    assert_eq!(ack.next_beat_ms, 5_000);
    let (_, grant) = ack.grants[0]
        .open(&primary_key().public_key(), &node_id(), now_ms())
        .expect("a grant signed by the primary, for this node, not expired");
    assert_eq!(
        (grant.job_id.as_str(), grant.lease_epoch, grant.kind),
        (JOB, 1, JobKind::Gate)
    );
    assert_eq!(grant.timeout_s, Some(600));
    assert_eq!(
        grant
            .cost
            .as_ref()
            .and_then(|cost| cost.get("gate_sandbox")),
        Some(&1)
    );
    let ttl_remaining = grant.expires_ms - now_ms();
    assert!(
        (15_000..=35_000).contains(&ttl_remaining),
        "expected ~30s default lease ttl remaining, got {ttl_remaining}ms"
    );
}

/// The result streamed, stored and completed; again; fenced; mismatched.
fn results(owner: &PostgresStore, harness: &Harness) {
    // The result: 3 MiB streamed to disk, checked, then completed.
    let log: Vec<u8> = (0..3 * 1024 * 1024_u32)
        .map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let (line, body) = result_body(JOB, 1, &log);
    let done = post_result(harness, 4, JOB, &line, &body);
    assert_eq!(done.status, 200, "{}", done.json());
    done.verify(&node_id(), &boot_id(), 4);
    let answer: ResultAnswer = serde_json::from_slice(&done.body).unwrap();
    assert_eq!((answer.job_id.as_str(), answer.lease_epoch), (JOB, 1));
    let dir = harness.results.join(format!("{JOB}.1"));
    assert_eq!(std::fs::read(dir.join("log")).unwrap(), log);
    assert_eq!(std::fs::read(dir.join("meta.json")).unwrap(), line);
    assert!(!dir.join("log.part").exists());
    let stored = owner.remote_job(JOB).unwrap().unwrap();
    assert_eq!(stored.state(), RemoteJobState::Completed);
    let RemoteJobProgress::Completed { completion, .. } = &stored.progress else {
        panic!("expected completed job progress, got {:?}", stored.progress);
    };
    assert_eq!(completion.log_bytes, i64::try_from(log.len()).unwrap());
    assert_eq!(
        completion.result_sha256.as_str(),
        spawn_node_proto::codec::sha256_hex(&line).as_str()
    );
    // The same result again: accepted, nothing rewritten.
    let twice = post_result(harness, 5, JOB, &line, &body);
    assert_eq!(twice.status, 200);

    // A result at an epoch the job never had: the files go again.
    let (line2, body2) = result_body(JOB, 2, b"other log");
    let fenced = post_result(harness, 6, JOB, &line2, &body2);
    fenced.assert_refused(Refusal::LeaseFenced, 6);
    assert!(
        !harness.results.join(format!("{JOB}.2")).exists(),
        "partial files removed"
    );
    // A log that does not match its metadata.
    let (line3, mut body3) = result_body(JOB, 1, b"abc");
    *body3.last_mut().unwrap() = b'x';
    post_result(harness, 7, JOB, &line3, &body3).assert_refused(Refusal::BadRequest, 7);
    assert_eq!(
        std::fs::read(dir.join("log")).unwrap(),
        log,
        "the stored result is untouched"
    );
}

/// Spec, and ranged artifact GETs on the cached key; the artifact's
/// address.
fn spec_and_artifacts(harness: &Harness) -> spawn_cas::Digest {
    let node = signer();
    // Spec: the same bytes change nothing.
    let spec = harness.post(&node, "/node/v1/spec", 8, &read("spec.json"));
    assert_eq!(spec.status, 200);
    spec.verify(&node_id(), &boot_id(), 8);
    let spec: SpecAnswer = serde_json::from_slice(&spec.body).unwrap();
    assert!(!spec.changed);

    // Range GET of an artifact on the cached key.
    let content = b"0123456789abcdef".repeat(1000);
    let digest = spawn_cas::sha256_of(&content);
    let path = harness.artifacts.join("sha256").join(digest.shard());
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join(digest.hex()), &content).unwrap();
    let calls = harness.gateway.db_calls();
    let part = harness.get(
        &node,
        &spawn_node_proto::artifact_path(&digest),
        9,
        &[("Range".into(), "bytes=15990-".into())],
    );
    assert_eq!(part.status, 206);
    assert_eq!(part.body, &content[15_990..]);
    assert_eq!(
        part.header("Content-Range"),
        Some("bytes 15990-15999/16000")
    );
    let whole = harness.get(&node, &spawn_node_proto::artifact_path(&digest), 10, &[]);
    spawn_cas::verify_reader(&mut whole.body.as_slice(), &digest).unwrap();
    assert_eq!(
        harness.gateway.db_calls(),
        calls,
        "artifacts never reach the ledger"
    );
    digest
}

/// Replay, verify-then-commit's rollback, revoke.
fn replay_rollback_and_revoke(
    owner: &PostgresStore,
    harness: &Harness,
    digest: &spawn_cas::Digest,
) {
    let node = signer();
    // Replay: a beat seq at or below the stored one.
    beat(harness, &node, 3).assert_refused(Refusal::Replay, 3);

    // Verify-then-commit: on a cache miss the forged beat reaches the
    // ledger, whose work is rolled back.
    harness.gateway.keys().evict(&node_id());
    let before = owner.node_v1("n252").unwrap().unwrap();
    let calls = harness.gateway.db_calls();
    forged_beat(harness, 50).assert_refused(Refusal::BadSignature, 50);
    assert!(harness.gateway.db_calls() > calls, "a miss asks the ledger");
    let after = owner.node_v1("n252").unwrap().unwrap();
    assert_eq!(after.beat_seq, before.beat_seq, "rolled back");
    assert_eq!(after.last_beat_ms, before.last_beat_ms, "rolled back");
    assert!(
        harness.gateway.keys().get(&node_id()).is_none(),
        "a forgery is not cached"
    );

    // Revoked: refused, and the cache forgets the key.
    assert_eq!(beat(harness, &node, 51).status, 200, "a good beat");
    assert!(harness.gateway.keys().get(&node_id()).is_some());
    assert!(owner.node_admin("n252", NodeAction::Revoke).unwrap());
    beat(harness, &node, 52).assert_refused(Refusal::Revoked, 52);
    assert!(harness.gateway.keys().get(&node_id()).is_none(), "evicted");
    harness
        .get(&node, &spawn_node_proto::artifact_path(digest), 53, &[])
        .assert_refused(Refusal::BeatFirst, 53);
}

#[test]
fn agent_events_ingest_over_gateway_isolates_prefix_redacts_and_deduplicates() {
    use spawn_core::event::{EventKind, GlobalPosition};
    use spawn_core::port::EventLog;
    use spawn_core::redact::REDACTED;

    let (_schema, owner, harness) = setup("gw_agent_events");
    let enr = enroll(&owner, &harness);
    assert_eq!(enr.status, 200, "{}", enr.json());
    let node = signer();
    let payload = serde_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "terminal": "t7",
        "fidelity": "session_enriched",
        "latest_key": "k-obs-1",
        "events": [{
            "source_event_id": "gw-obs-1",
            "kind": {
                "name": "agent.observed",
                "detail": {
                    "terminal_address": "other/t1",
                    "managed_session_id": "session_evil",
                    "engine": "claude",
                    "fidelity": "session_enriched",
                    "origins": ["native_session"],
                    "event_kind": "tool_started",
                    "summary": "export TOKEN=ghp_0123456789abcdefghij012345",
                    "metadata": {}
                }
            }
        }]
    }))
    .unwrap();
    let ok1 = harness.post(&node, "/node/v1/agent-events", 1, &payload);
    assert_eq!(ok1.status, 200, "{}", ok1.json());
    ok1.verify(&node_id(), &boot_id(), 1);
    let ans1: NodeAgentEventsAnswer = serde_json::from_slice(&ok1.body).unwrap();
    assert_eq!(ans1.terminal_address, "n252/t7");
    assert_eq!((ans1.received, ans1.inserted, ans1.deduplicated), (1, 1, 0));

    let ok2 = harness.post(&node, "/node/v1/agent-events", 2, &payload);
    assert_eq!(ok2.status, 200);
    let ans2: NodeAgentEventsAnswer = serde_json::from_slice(&ok2.body).unwrap();
    assert_eq!((ans2.inserted, ans2.deduplicated), (0, 1));

    let spoof_term = serde_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "terminal": "other/t7",
        "events": []
    }))
    .unwrap();
    harness
        .post(&node, "/node/v1/agent-events", 3, &spoof_term)
        .assert_refused(Refusal::BadRequest, 3);

    harness.gateway.keys().evict(&node_id());
    assert!(owner.node_admin("n252", NodeAction::Revoke).unwrap());
    harness
        .post(&node, "/node/v1/agent-events", 4, &payload)
        .assert_refused(Refusal::Revoked, 4);

    let events = owner.read_global(GlobalPosition::default(), 50).unwrap();
    let obs = events
        .into_iter()
        .find(|e| matches!(e.event.kind, EventKind::AgentObserved { .. }))
        .expect("persisted agent.observed");
    match obs.event.kind {
        EventKind::AgentObserved {
            terminal_address,
            managed_session_id,
            summary,
            ..
        } => {
            assert_eq!(terminal_address, "n252/t7");
            assert_eq!(managed_session_id, None);
            let s = summary.unwrap_or_default();
            assert!(!s.contains("ghp_012345") && s.contains(REDACTED));
        }
        other => panic!("unexpected event {other:?}"),
    }
}

fn agent_node_spec(name: &str) -> serde_json::Value {
    use spawn_node_proto::agent::{HERDR_VERSION, SANDBOX_LABEL, SANDBOX_POOL};
    json!({
        "v": 1,
        "name": name,
        "cell_id": "c0",
        "labels": ["linux", "x86_64", SANDBOX_LABEL],
        "resources_total": {"cores": 192, "mem_mb": 2_063_000, "disk_mb": 3_460_000},
        "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 2},
        "tmpfs_budget_mb": 262_144,
        "holds": {},
        "versions": {HERDR_VERSION: "0.4.1"}
    })
}

fn enroll_agent_node(
    owner: &PostgresStore,
    harness: &Harness,
    name: &str,
    spec: &serde_json::Value,
) -> String {
    let token_sha: [u8; 32] = spawn_node_proto::codec::sha256(token().as_str().as_bytes());
    owner
        .node_enroll_token(name, None, &token_sha, 600_000)
        .expect("token");
    let spec_bytes = serde_json::to_vec(spec).unwrap();
    let spec_sha = spawn_node_proto::codec::sha256_hex(&spec_bytes);
    let mut enroll_bytes = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{}\",\"spec\":",
        token().as_str(),
        v("node_pubkey_b64u")
    )
    .into_bytes();
    enroll_bytes.extend_from_slice(&spec_bytes);
    enroll_bytes.push(b'}');
    let enr = harness.post(&signer(), "/node/v1/enroll", 0, &enroll_bytes);
    assert_eq!(enr.status, 200, "{}", enr.json());
    spec_sha
}

fn assert_agent_usage_and_cost(
    schema: &TestSchema,
    owner: &PostgresStore,
    harness: &Harness,
    node: &NodeSigner,
    job_id: &str,
) {
    use spawn_core::event::{EventKind, GlobalPosition};
    use spawn_core::port::EventLog;

    let now = now_ms();
    let push_payload = serde_json::to_vec(&json!({
        "v": 1, "cell_id": "c0", "terminal": "t7", "fidelity": "session_enriched", "latest_key": "k-usage-1",
        "events": [{
            "source_event_id": "n252:t7:k-usage-1",
            "kind": {"name": "agent.observed", "detail": {
                "terminal_address": "t7", "engine": "claude", "native_session_id": "nat-demo",
                "fidelity": "session_enriched", "origins": ["native_session"],
                "event_kind": "model_usage", "observed_at_ms": now,
                "metadata": {"message_id": "msg_gw_demo_01", "model": "claude-opus-5-5",
                             "input_tokens": 2000, "output_tokens": 500,
                             "cache_write_tokens": 1000, "cache_read_tokens": 40000}
            }}
        }]
    }))
    .unwrap();
    let push_reply = harness.post(node, "/node/v1/agent-events", 2, &push_payload);
    assert_eq!(push_reply.status, 200, "{}", push_reply.json());
    let ans: NodeAgentEventsAnswer = serde_json::from_slice(&push_reply.body).unwrap();
    assert_eq!((ans.inserted, ans.deduplicated), (1, 0));

    let bad_push = serde_json::to_vec(&json!({
        "v": 1, "cell_id": "c0", "terminal": "t7",
        "events": [{
            "source_event_id": "n252:t7:bad-usage",
            "kind": {"name": "agent.observed", "detail": {
                "terminal_address": "t7", "fidelity": "session_enriched",
                "origins": ["native_session"], "event_kind": "model_usage", "observed_at_ms": now,
                "metadata": {"message_id": "", "model": "claude-opus-5-5",
                             "input_tokens": 10, "output_tokens": 10,
                             "cache_write_tokens": 0, "cache_read_tokens": 0}
            }}
        }]
    }))
    .unwrap();
    harness
        .post(node, "/node/v1/agent-events", 3, &bad_push)
        .assert_refused(Refusal::BadRequest, 3);

    let events = owner.read_global(GlobalPosition::default(), 50).unwrap();
    let expected_exec = format!("exec_{}_e1", job_id.replace('.', "_"));
    let usage = events
        .iter()
        .find(|e| matches!(e.event.kind, EventKind::ModelUsage { .. }))
        .expect("derived model.usage event");
    assert_eq!(
        usage
            .event
            .execution_id
            .as_ref()
            .map(spawn_core::id::ExecutionId::as_str),
        Some(expected_exec.as_str())
    );
    let obs = events
        .iter()
        .find(|e| matches!(e.event.kind, EventKind::AgentObserved { .. }))
        .expect("agent.observed event");
    assert_eq!(
        obs.event
            .execution_id
            .as_ref()
            .map(spawn_core::id::ExecutionId::as_str),
        Some(expected_exec.as_str())
    );

    let mut admin = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
    admin
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .unwrap();
    let folded: i32 = admin
        .query_one(
            "select spawn_cost_record($1)",
            &[&json!({"claude-opus-5-5": {"input": 4.0, "output": 20.0, "cache_write": 5.0, "cache_read": 0.2}})],
        )
        .unwrap()
        .get(0);
    assert_eq!(folded, 1);
    let usd: f64 = admin
        .query_one(
            "select coalesce(sum(usd)::float8, 0.0) from spawn_cost_messages where execution_id = $1",
            &[&expected_exec],
        )
        .unwrap()
        .get(0);
    assert!(usd > 0.0, "expected positive cost, got {usd}");
}

#[test]
fn gateway_dispatches_agent_grant_and_attaches_execution_id_and_model_usage() {
    use spawn_node_proto::agent::read_grant;

    let (schema, owner, harness) = setup("gw_agent_usage");
    let spec_sha = enroll_agent_node(&owner, &harness, "n252", &agent_node_spec("n252"));

    let job_id = "agent-0123456789ab-demo0001";
    let mut spec = RemoteJobSpec {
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
                "terminal": "t7",
                "working_dir": "spawn",
                "prompt_mode": "oneshot",
                "initial_prompt": "Fix the bug",
                "model": "claude-opus-5-5",
                "turn_timeout_s": 900
            },
            "env": {"LANG": "C.UTF-8"}
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("agent_claude".to_string(), 1)]),
        base_commit: None,
        max_attempts: None,
        queue_wait_ms: None,
    };
    spec.spec["inputs"]["terminal"] = json!("t7");
    owner.remote_job_enqueue(&spec).expect("enqueue agent job");

    let node = signer();
    let beat_payload = serde_json::to_vec(&json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
        "capacities": {"gate_sandbox": {"free": 4, "total": 4}, "agent_claude": {"free": 2, "total": 2}},
        "tmpfs_budget_mb": {"free": 65536, "total": 262_144},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
    }))
    .unwrap();
    let beaten = harness.post(&node, "/node/v1/heartbeat", 1, &beat_payload);
    assert_eq!(beaten.status, 200, "{}", beaten.json());
    let ack = Ack::parse(&beaten.body).unwrap();
    assert_eq!(ack.grants.len(), 1);
    let (raw, grant) = ack.grants[0]
        .open(&primary_key().public_key(), &node_id(), now_ms())
        .expect("a grant signed by the primary, for this node, not expired");
    assert_eq!(
        (grant.kind, grant.job_id.as_str()),
        (JobKind::Agent, job_id)
    );
    assert_eq!(read_grant(&raw).expect("read_grant"), grant);

    assert_agent_usage_and_cost(&schema, &owner, &harness, &node, job_id);
}

/// A beat under the node's id signed by another key.
fn forged_beat(harness: &Harness, seq: u64) -> Reply {
    let beat = v("beat_body");
    let envelope = stranger()
        .sign(
            Method::Post,
            "/node/v1/heartbeat",
            seq,
            now_ms(),
            beat.as_bytes(),
        )
        .unwrap();
    let mut headers: Vec<(String, String)> = envelope
        .to_headers()
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
    headers[0].1 = node_id();
    harness.send(
        "POST",
        "/node/v1/heartbeat",
        &headers,
        Some(beat.as_bytes()),
    )
}

#[test]
fn unknown_nodes_bad_tokens_and_a_result_before_any_beat() {
    let (_schema, _owner, harness) = setup("gw_unknown");
    let unknown = NodeSigner::new(SigningKey::from_seed(&[5; 32]).unwrap(), &boot_id()).unwrap();
    let reply = beat(&harness, &unknown, 1);
    assert_eq!(
        (reply.status, reply.json()["error"].as_str().unwrap()),
        (401, "unknown_node")
    );
    reply.verify(&unknown.node_id, &boot_id(), 1);

    // A token the ledger never stored.
    harness
        .post(
            &signer(),
            "/node/v1/enroll",
            0,
            &enroll_body(&read("spec.json")),
        )
        .assert_refused(Refusal::UnknownNode, 0);

    // Proof of possession: the body's key must sign the request.
    let body = enroll_body(&read("spec.json"));
    let envelope = stranger()
        .sign(Method::Post, "/node/v1/enroll", 0, now_ms(), &body)
        .unwrap();
    let mut headers: Vec<(String, String)> = envelope
        .to_headers()
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
    headers[0].1 = node_id();
    let calls = harness.gateway.db_calls();
    harness
        .send("POST", "/node/v1/enroll", &headers, Some(&body))
        .assert_refused(Refusal::BadSignature, 0);
    assert_eq!(harness.gateway.db_calls(), calls);

    // A result from a node whose key the gateway does not hold.
    let (line, body) = result_body(JOB, 1, b"log");
    post_result(&harness, 2, JOB, &line, &body).assert_refused(Refusal::BeatFirst, 2);
    assert_eq!(harness.gateway.db_calls(), calls);
}

fn gw_percentile_ms(sorted_us: &[u128], num: usize, den: usize) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() - 1) * num) / den;
    Duration::from_micros(u64::try_from(sorted_us[idx]).unwrap_or(u64::MAX)).as_secs_f64() * 1000.0
}

fn enroll_stress_nodes(
    owner: &PostgresStore,
    harness: &Harness,
    spec_bytes: &[u8],
    beat_bytes: &[u8],
    boot: &str,
    nodes: usize,
) -> Vec<Arc<NodeSigner>> {
    let primary_pub = primary_key().public_key();
    let mut signers = Vec::with_capacity(nodes);
    for idx in 0..nodes {
        let idx_u64 = u64::try_from(idx).unwrap();
        let mut seed = [0_u8; 32];
        seed[0..8].copy_from_slice(&(idx_u64 + 10).to_le_bytes());
        let sk = SigningKey::from_seed(&seed).unwrap();
        let pubkey_b64 = sk.public_key().to_b64u();
        let node_signer = NodeSigner::new(sk, boot).unwrap();

        let mut tok_secret = [0_u8; 32];
        tok_secret[0..8].copy_from_slice(&(idx_u64 + 1000).to_le_bytes());
        let tok = EnrollToken::new(tok_secret, &primary_pub);
        let token_sha: [u8; 32] = spawn_node_proto::codec::sha256(tok.as_str().as_bytes());
        owner
            .node_enroll_token(&format!("stress-n{idx:03}"), None, &token_sha, 600_000)
            .expect("enroll token");

        let mut body = format!(
            "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{}\",\"spec\":",
            tok.as_str(),
            pubkey_b64
        )
        .into_bytes();
        body.extend_from_slice(spec_bytes);
        body.push(b'}');

        let xff = vec![(
            "X-Forwarded-For".to_string(),
            format!("198.51.99.{}", idx + 1),
        )];
        let enr_env = node_signer
            .sign(Method::Post, "/node/v1/enroll", 0, now_ms(), &body)
            .unwrap();
        let mut enr_hdrs: Vec<(String, String)> = enr_env
            .to_headers()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        enr_hdrs.extend(xff.clone());
        let enrolled = harness.send("POST", "/node/v1/enroll", &enr_hdrs, Some(&body));
        assert_eq!(enrolled.status, 200, "enroll {idx}: {}", enrolled.json());

        let beat_env = node_signer
            .sign(Method::Post, "/node/v1/heartbeat", 1, now_ms(), beat_bytes)
            .unwrap();
        let mut beat_hdrs: Vec<(String, String)> = beat_env
            .to_headers()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        beat_hdrs.extend(xff);
        let ack = harness.send("POST", "/node/v1/heartbeat", &beat_hdrs, Some(beat_bytes));
        assert_eq!(ack.status, 200, "beat {idx}: {}", ack.json());

        signers.push(Arc::new(node_signer));
    }
    signers
}

fn build_signed_spec_wire(
    signer: &NodeSigner,
    spec_bytes: &[u8],
    seq: u64,
    ts_ms: u64,
    client_ip: &str,
) -> Vec<u8> {
    use std::fmt::Write as _;
    let envelope = signer
        .sign(Method::Post, "/node/v1/spec", seq, ts_ms, spec_bytes)
        .unwrap();
    let mut head = String::from("POST /node/v1/spec HTTP/1.1\r\nHost: gateway\r\n");
    for (name, value) in envelope.to_headers() {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    let _ = write!(head, "X-Forwarded-For: {client_ip}\r\n");
    let _ = write!(head, "Content-Length: {}\r\n", spec_bytes.len());
    head.push_str("Connection: close\r\n\r\n");
    let mut wire = head.into_bytes();
    wire.extend_from_slice(spec_bytes);
    wire
}

fn spawn_gw_activity_sampler(
    mut observer: postgres::Client,
    sampling: &Arc<AtomicBool>,
) -> std::thread::JoinHandle<(usize, i64, i64)> {
    let sampling_flag = Arc::clone(sampling);
    std::thread::spawn(move || {
        let mut samples = 0usize;
        let mut peak_total = 0_i64;
        let mut peak_gw = 0_i64;
        loop {
            let row = observer
                .query_one(
                    "select count(*)::bigint,
                            count(*) filter (
                                where application_name = 'spawn_gw_stress_1000'
                                  and usename like 'spawn_node_gateway%'
                            )::bigint
                       from pg_stat_activity
                      where datname = current_database()",
                    &[],
                )
                .expect("sample pg_stat_activity");
            samples += 1;
            peak_total = peak_total.max(row.get::<_, i64>(0));
            peak_gw = peak_gw.max(row.get::<_, i64>(1));
            if !sampling_flag.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        (samples, peak_total, peak_gw)
    })
}

fn run_gw_stress_burst(
    harness: &Harness,
    spec_bytes: &[u8],
    signers: &[Arc<NodeSigner>],
    boot: &str,
    concurrency: usize,
) -> (Vec<u128>, usize, Vec<(u16, String)>, usize, Duration) {
    let nodes = signers.len();
    let ts_ms = now_ms();
    let mut prepared = Vec::with_capacity(concurrency);
    for i in 0..concurrency {
        let stream = std::net::TcpStream::connect(harness.addr).expect("pre-connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .expect("write timeout");
        let seq = u64::try_from(i / nodes + 2).unwrap();
        let node_signer = Arc::clone(&signers[i % nodes]);
        let wire = build_signed_spec_wire(
            &node_signer,
            spec_bytes,
            seq,
            ts_ms,
            &format!("198.51.100.{}", (i % 200) + 1),
        );
        prepared.push((stream, wire, node_signer, seq));
    }

    let barrier = Arc::new(Barrier::new(concurrency));
    let begun = Instant::now();
    let handles: Vec<_> = prepared
        .into_iter()
        .map(|(mut stream, wire, node_signer, seq)| {
            let barrier = Arc::clone(&barrier);
            let boot = boot.to_string();
            std::thread::spawn(move || {
                barrier.wait();
                let t0 = Instant::now();
                let _ = stream.write_all(&wire);
                let reply = Reply::read_from(&mut stream);
                let lat_us = t0.elapsed().as_micros();
                let ok_sig = if reply.status == 200 {
                    reply.verify(&node_signer.node_id, &boot, seq);
                    true
                } else {
                    false
                };
                (
                    reply.status,
                    ok_sig,
                    lat_us,
                    String::from_utf8_lossy(&reply.body).into_owned(),
                )
            })
        })
        .collect();

    let mut latencies_us = Vec::with_capacity(concurrency);
    let mut ok = 0usize;
    let mut failures = Vec::new();
    let mut too_many_clients = 0usize;
    for h in handles {
        let (status, ok_sig, lat_us, body) = h.join().expect("gateway client thread");
        latencies_us.push(lat_us);
        if body
            .to_ascii_lowercase()
            .contains("too many clients already")
        {
            too_many_clients += 1;
        }
        if status == 200 && ok_sig {
            ok += 1;
        } else if failures.len() < 10 {
            failures.push((status, body));
        }
    }
    (
        latencies_us,
        ok,
        failures,
        too_many_clients,
        begun.elapsed(),
    )
}

#[test]
fn thousand_concurrent_gateway_requests_stay_bounded_under_1c1g_pg() {
    const NODES: usize = 100;
    const CONCURRENCY: usize = 1000;

    // The sampler counts every backend in `current_database()`. The shared
    // `SPAWN_TEST_DATABASE_URL` database also carries the other parallel
    // ledger cases and the rest of the workspace's suites, which polluted
    // the count past the 22 bound (the base run read 81). This test owns a
    // database of its own: the guard creates it, migrates it (provisioning
    // the four per-database logins) and drops it with those logins when the
    // test ends, including after a panic. The bound then covers only this
    // gateway's whole footprint (workers, owner and observer).
    let database = TestDatabase::new("gw1k");
    let owner = database.store();
    let base_gw_url =
        spawn_postgres::role_url_with_passfile(database.url(), "spawn_node_gateway", None)
            .expect("gateway url");
    let sep = if base_gw_url.contains('?') { '&' } else { '?' };
    let gateway_url = format!("{base_gw_url}{sep}application_name=spawn_gw_stress_1000");

    let opened_conns = Arc::new(AtomicUsize::new(0));
    let opened_counter = Arc::clone(&opened_conns);
    let harness = Arc::new(Harness::start_with_workers(
        "gw_stress_1000",
        Arc::new(move || {
            let store =
                PostgresStore::connect_with_options(&gateway_url, &ConnectOptions::default())
                    .map_err(|e| e.to_string())?;
            opened_counter.fetch_add(1, Ordering::AcqRel);
            Ok(store)
        }),
        "",
        Timeouts::default(),
        DEFAULT_WORKERS,
    ));

    let spec_bytes = Arc::new(read("spec.json"));
    let beat_bytes = v("beat_body").into_bytes();
    let boot = boot_id();
    let signers = enroll_stress_nodes(&owner, &harness, &spec_bytes, &beat_bytes, &boot, NODES);

    let observer = postgres::Client::connect(database.url(), postgres::NoTls).expect("observer pg");
    let sampling = Arc::new(AtomicBool::new(true));
    let monitor = spawn_gw_activity_sampler(observer, &sampling);
    let (mut latencies_us, ok, failures, too_many_clients, elapsed) =
        run_gw_stress_burst(&harness, &spec_bytes, &signers, &boot, CONCURRENCY);
    sampling.store(false, Ordering::Release);
    let (sample_count, peak_total, peak_gw) = monitor.join().expect("gateway activity sampler");

    latencies_us.sort_unstable();
    let p50 = gw_percentile_ms(&latencies_us, 50, 100);
    let p95 = gw_percentile_ms(&latencies_us, 95, 100);
    let p99 = gw_percentile_ms(&latencies_us, 99, 100);
    let rps = f64::from(u32::try_from(CONCURRENCY).unwrap_or(u32::MAX)) / elapsed.as_secs_f64();
    let opened = opened_conns.load(Ordering::Acquire);

    eprintln!(
        "[stress:spawn-node-gateway-1000] reqs={CONCURRENCY} ok={ok} failures={} \
         too_many_clients={too_many_clients} workers={DEFAULT_WORKERS} opened_conns={opened}/{DEFAULT_WORKERS} \
         samples={sample_count} peak_gw_pg_conns={peak_gw}/{DEFAULT_WORKERS} peak_pg_stat_activity={peak_total}/22 \
         elapsed_ms={:.1} rps={rps:.1} p50_ms={p50:.2} p95_ms={p95:.2} p99_ms={p99:.2}",
        CONCURRENCY - ok,
        elapsed.as_secs_f64() * 1000.0
    );

    assert_eq!(too_many_clients, 0, "must never hit max_connections");
    assert_eq!(ok, CONCURRENCY, "sample failures: {failures:?}");
    assert!(
        sample_count > 0,
        "pg_stat_activity sampler recorded 0 samples"
    );
    assert!(
        opened <= DEFAULT_WORKERS,
        "gateway opened {opened} conns > DEFAULT_WORKERS={DEFAULT_WORKERS}"
    );
    assert!(
        peak_gw > 0 && peak_gw <= i64::try_from(DEFAULT_WORKERS).unwrap_or(i64::MAX),
        "peak gateway pg conns {peak_gw} must be in 1..={DEFAULT_WORKERS}"
    );
    assert!(
        peak_total > 0 && peak_total <= 22,
        "total pg_stat_activity {peak_total} must be in 1..=22"
    );
}
