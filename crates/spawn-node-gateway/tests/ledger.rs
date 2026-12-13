//! The gateway over a real ledger (PostgreSQL, `SPAWN_TEST_DATABASE_URL`, a
//! schema per test), logged in as the schema's restricted
//! `spawn_node_gateway` login (`spawn_postgres::role_url_with_passfile`), with the
//! fixtures' node and primary keys: enroll with the fixture token, beats,
//! a signed grant, a streamed result and its `lease_fenced` twin (whose
//! files are removed), spec, replay, verify-then-commit's rollback, a
//! cache hit's zero database calls, range GETs, revoke and an unknown node.

mod common;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use common::{CoreHarness, Reply, Req, boot_id, node_id, now_ms, primary_key, read, signer, v};
use serde_json::json;
use spawn_node_gateway::config::DEFAULT_WORKERS;
use spawn_node_gateway::http::Timeouts;
use spawn_node_gateway::{
    Connector, Gateway, NodeAgentEventsAnswer, ResultAnswer, SpecAnswer, StagingLimits,
};
use spawn_node_proto::enroll::{EnrollAnswer, EnrollToken};
use spawn_node_proto::grant::JobKind;
use spawn_node_proto::heartbeat::Ack;
use spawn_node_proto::response::RefusalBody;
use spawn_node_proto::result::ResultMeta;
use spawn_node_proto::{Method, NodeSigner, Refusal, SigningKey};
use spawn_postgres::testing::{TestDatabase, TestSchema};
use spawn_postgres::{
    ConnectOptions, FaultNext, FaultOutcome, NodeAction, PostgresStore, RemoteJobKind,
    RemoteJobProgress, RemoteJobSpec, RemoteJobState,
};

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
    artifacts: PathBuf,
    results: PathBuf,
}

impl std::ops::Deref for Harness {
    type Target = CoreHarness;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Harness {
    fn start(name: &str, connector: Connector) -> Self {
        Self::start_with_workers(name, connector, "", Timeouts::default(), 4)
    }

    fn start_with_workers(
        name: &str,
        connector: Connector,
        prefix: &str,
        timeouts: Timeouts,
        workers: usize,
    ) -> Self {
        let (inner, gateway, _) = CoreHarness::start_inner(
            name,
            connector,
            prefix,
            timeouts,
            workers,
            StagingLimits::default(),
        );
        let artifacts = inner.root.join("artifacts");
        let results = inner.root.join("results");
        Self {
            inner,
            gateway,
            artifacts,
            results,
        }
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
        attended_on: None,
        required_labels: Vec::new(),
    }
}

fn result_body(job_id: &str, epoch: u64, log: &[u8]) -> (Vec<u8>, Vec<u8>) {
    result_body_with(job_id, epoch, log, |_| {})
}

/// [`result_body`], its metadata changed by `tweak` first.
fn result_body_with(
    job_id: &str,
    epoch: u64,
    log: &[u8],
    tweak: impl FnOnce(&mut ResultMeta),
) -> (Vec<u8>, Vec<u8>) {
    let mut meta = ResultMeta {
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
        agent_return: None,
        tmpfs_peak_mb: None,
    };
    tweak(&mut meta);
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

/// A retry of a result the ledger completed and the integrator judged
/// and reclaimed since (its answer lost) is answered `200` from the
/// ledger alone: no spool room asked, even with the spool full, and the
/// reclaimed result never written back. Another result at that epoch is
/// a conflict (`409`, or `400` when its body does not match its line),
/// never the full spool's `503`; the epoch the judging moved the row to
/// is fenced at once.
#[test]
fn a_retry_of_a_judged_and_reclaimed_result_is_answered_without_the_spool() {
    let (_schema, owner, harness) = setup("gw_retry_reclaimed");
    let node = signer();
    assert_eq!(enroll(&owner, &harness).status, 200);
    assert_eq!(beat(&harness, &node, 1).status, 200);
    owner.remote_job_enqueue(&job(JOB)).unwrap();
    let granted = beat(&harness, &node, 2);
    assert_eq!(Ack::parse(&granted.body).unwrap().grants.len(), 1);
    let (line, body) = result_body(JOB, 1, b"the gate's log");
    let done = post_result(&harness, 3, JOB, &line, &body);
    assert_eq!(done.status, 200, "{}", done.json());
    // Judged, then reclaimed from the gateway's disk.
    assert!(owner.remote_job_valid(JOB, 1).unwrap());
    let dir = harness.results.join(format!("{JOB}.1"));
    std::fs::remove_dir_all(&dir).unwrap();
    // The spool full: a sparse file the size of its cap.
    let filler = harness.results.join("filler-0000000000.1");
    std::fs::create_dir_all(&filler).unwrap();
    std::fs::File::create(filler.join("log"))
        .unwrap()
        .set_len(spawn_node_gateway::results::SPOOL_CAP_BYTES)
        .unwrap();

    let again = post_result(&harness, 4, JOB, &line, &body);
    assert_eq!(again.status, 200, "{}", again.json());
    again.verify(&node_id(), &boot_id(), 4);
    let answer: ResultAnswer = serde_json::from_slice(&again.body).unwrap();
    assert_eq!((answer.job_id.as_str(), answer.lease_epoch), (JOB, 1));
    assert!(!dir.exists(), "the reclaimed result is not written back");

    // Another result at that epoch: a conflict, refused once its body
    // checks, from the ledger alone (never the full spool's 503).
    let (other, other_body) = result_body(JOB, 1, b"another log");
    post_result(&harness, 5, JOB, &other, &other_body).assert_refused(Refusal::LeaseFenced, 5);
    assert!(!dir.exists());

    // The result's claim comes before the ledger lookup: while another
    // request (an upload, the admin bridge's reclaim) holds it, a retry is
    // refused with no database call, never answered from a stale lookup.
    let in_flight = harness.gateway.in_flight();
    let held = in_flight
        .claim(&format!("{JOB}.1"))
        .expect("the claim is free");
    let calls = harness.gateway.db_calls();
    post_result(&harness, 6, JOB, &line, &body).assert_refused(Refusal::RateLimited, 6);
    assert_eq!(
        harness.gateway.db_calls(),
        calls,
        "no lookup without the claim"
    );
    drop(held);
    assert_eq!(post_result(&harness, 7, JOB, &line, &body).status, 200);
    assert!(!dir.exists());

    // A conflicting result whose body does not match its own line: the
    // sender's error first, read and never written.
    let (corrupt, mut corrupt_body) = result_body(JOB, 1, b"a corrupt log");
    *corrupt_body.last_mut().unwrap() = b'x';
    post_result(&harness, 8, JOB, &corrupt, &corrupt_body).assert_refused(Refusal::BadRequest, 8);
    assert!(!dir.exists());
    // The epoch the judging moved the row to was never this node's lease:
    // fenced at once, its body unread (a corrupt one too).
    let (next, mut next_body) = result_body(JOB, 2, b"a corrupt log");
    *next_body.last_mut().unwrap() = b'x';
    post_result(&harness, 9, JOB, &next, &next_body).assert_refused(Refusal::LeaseFenced, 9);
    assert!(!harness.results.join(format!("{JOB}.2")).exists());
    std::fs::remove_dir_all(&filler).unwrap();
}

/// A metadata line holding a NUL (`\u0000`) anywhere, which the ledger's
/// jsonb refuses, is `400` before a byte is stored: in an agent's report
/// (refused by the line's own rules) or in any other string (by the
/// gateway's). The same lease then takes a valid result.
#[test]
fn a_result_line_holding_a_nul_is_refused_before_the_spool() {
    let (_schema, owner, harness) = setup("gw_result_nul");
    let node = signer();
    assert_eq!(enroll(&owner, &harness).status, 200);
    assert_eq!(beat(&harness, &node, 1).status, 200);
    owner.remote_job_enqueue(&job(JOB)).unwrap();
    let granted = beat(&harness, &node, 2);
    assert_eq!(Ack::parse(&granted.body).unwrap().grants.len(), 1);
    let dir = harness.results.join(format!("{JOB}.1"));
    let log = b"the gate's log";
    let (report, report_body) = result_body_with(JOB, 1, log, |meta| {
        meta.agent_return = Some(spawn_node_proto::result::AgentReturn {
            base: "c".repeat(40),
            head: "c".repeat(40),
            bundle_bytes: 0,
            bundle_sha256: spawn_node_proto::codec::sha256_hex(b""),
            report: "done\0".to_string(),
        });
    });
    assert!(String::from_utf8_lossy(&report).contains("\\u0000"));
    post_result(&harness, 3, JOB, &report, &report_body).assert_refused(Refusal::BadRequest, 3);
    let (env, env_body) = result_body_with(JOB, 1, log, |meta| {
        meta.env = Some([("host", "n252\0".to_string())].into_iter().collect());
    });
    post_result(&harness, 4, JOB, &env, &env_body).assert_refused(Refusal::BadRequest, 4);
    assert!(!dir.exists(), "nothing stored");
    assert_eq!(
        owner.remote_job(JOB).unwrap().unwrap().state(),
        RemoteJobState::Leased
    );

    let (line, body) = result_body(JOB, 1, log);
    let done = post_result(&harness, 5, JOB, &line, &body);
    assert_eq!(done.status, 200, "{}", done.json());
    assert!(dir.join("meta.json").exists());
}

/// The longest metadata line a gateway takes (256 KiB, its strings
/// escaped: `\u0001` is six bytes on the wire, and as jsonb writes it back)
/// is stored and completed: the ledger's bound on the stored result holds
/// it with `result_sha256`, the stamped epoch and jsonb's spaces, so the
/// lease is never wedged by a valid line.
#[test]
fn the_longest_metadata_line_is_stored_and_completed() {
    let (_schema, owner, harness) = setup("gw_result_longest_line");
    let node = signer();
    assert_eq!(enroll(&owner, &harness).status, 200);
    assert_eq!(beat(&harness, &node, 1).status, 200);
    owner.remote_job_enqueue(&job(JOB)).unwrap();
    let granted = beat(&harness, &node, 2);
    assert_eq!(Ack::parse(&granted.body).unwrap().grants.len(), 1);
    let log = b"the gate's log";
    let with_host = |host: String| {
        result_body_with(JOB, 1, log, move |meta| {
            meta.env = Some([("host", host)].into_iter().collect());
        })
    };
    let limit = spawn_node_proto::Limit::ResultMeta.bytes();
    let (empty, _) = with_host(String::new());
    let (line, body) = with_host("\u{1}".repeat((limit - empty.len()) / 6));
    assert!(
        line.len() <= limit && line.len() > limit - 6,
        "{} bytes",
        line.len()
    );
    let done = post_result(&harness, 3, JOB, &line, &body);
    assert_eq!(done.status, 200, "{}", done.json());
    let stored = owner.remote_job(JOB).unwrap().unwrap();
    assert_eq!(stored.state(), RemoteJobState::Completed);
    let RemoteJobProgress::Completed { completion, .. } = &stored.progress else {
        panic!("expected completed job progress, got {:?}", stored.progress);
    };
    assert_eq!(
        completion.result["env"]["host"].as_str().map(str::len),
        Some((limit - empty.len()) / 6)
    );
}

/// A retry for an epoch the ledger moved past (a W3 spill requeued the
/// job on L1 at the next epoch; the integrator reclaimed the old result)
/// is `409 lease_fenced` from the ledger alone: no spool room asked, even
/// with the spool full, and nothing written back.
#[test]
fn a_retry_for_a_spilled_epoch_is_fenced_without_the_spool() {
    let (_schema, owner, harness) = setup("gw_retry_spilled");
    let node = signer();
    assert_eq!(enroll(&owner, &harness).status, 200);
    assert_eq!(beat(&harness, &node, 1).status, 200);
    let id = "gate-0123456789ab-w3spill1";
    let mut spec = job(id);
    spec.cost.insert("tmpfs_mb".to_string(), 1024);
    owner.remote_job_enqueue(&spec).unwrap();
    let granted = beat(&harness, &node, 2);
    assert_eq!(Ack::parse(&granted.body).unwrap().grants.len(), 1);
    let (line, body) = result_body(id, 1, b"killed for its RAM tier");
    let done = post_result(&harness, 3, id, &line, &body);
    assert_eq!(done.status, 200, "{}", done.json());
    // W3: the watchdog's kill judged, the job queued again spilled.
    let spill = owner
        .remote_job_fault(id, 1, "tmpfs_budget_exceeded", false, FaultNext::Queued)
        .unwrap();
    assert!(
        matches!(
            spill,
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                ..
            }
        ),
        "{spill:?}"
    );
    let row = owner.remote_job(id).unwrap().unwrap();
    assert_eq!((row.state(), row.lease_epoch), (RemoteJobState::Queued, 2));
    let dir = harness.results.join(format!("{id}.1"));
    std::fs::remove_dir_all(&dir).unwrap();
    let filler = harness.results.join("filler-0000000000.1");
    std::fs::create_dir_all(&filler).unwrap();
    std::fs::File::create(filler.join("log"))
        .unwrap()
        .set_len(spawn_node_gateway::results::SPOOL_CAP_BYTES)
        .unwrap();

    post_result(&harness, 4, id, &line, &body).assert_refused(Refusal::LeaseFenced, 4);
    assert!(!dir.exists(), "nothing written back");
    std::fs::remove_dir_all(&filler).unwrap();
}

/// An agent job of `job_id` held by the fixture node: the terminal resolves
/// its execution only for a job this node holds (or held), and a queued row
/// with no holder drops its usage.
fn held_agent_job(owner: &PostgresStore, schema: &TestSchema, job_id: &str) {
    owner
        .remote_job_enqueue(&RemoteJobSpec {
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
                    "engine": "agy",
                    "terminal": job_id,
                    "workspace": {"repo": "spawn", "base": "a".repeat(40)},
                    "prompt_mode": "oneshot",
                    "initial_prompt": "run",
                    "model": "gemini-4-neon",
                    "turn_timeout_s": 900
                }
            }),
            requires: BTreeMap::new(),
            cost: BTreeMap::from([
                ("agent_agy".to_string(), 1),
                ("scratch_mb".to_string(), 1024),
            ]),
            base_commit: None,
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: None,
            required_labels: Vec::new(),
        })
        .expect("an agent job");
    postgres::Client::connect(&schema_url(schema), postgres::NoTls)
        .unwrap()
        .execute(
            "update spawn_remote_jobs set node_id = $1, holders = array[$1] where job_id = $2",
            &[&node_id(), &job_id],
        )
        .expect("hold the job");
}

/// One six-field `model_usage` entry and one usage report for `job_id`.
fn usage_report_payload(job_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "terminal": job_id,
        "fidelity": "session_enriched",
        "latest_key": "n:t7:usage-report:1",
        "events": [
            {
                "source_event_id": format!("{job_id}-usage-1"),
                "kind": {"name": "agent.observed", "detail": {
                    "terminal_address": job_id,
                    "engine": "claude",
                    "fidelity": "session_enriched",
                    "event_kind": "model_usage",
                    "observed_at_ms": now_ms(),
                    "metadata": {"message_id": "msg_01", "model": "claude-opus-5-5",
                                 "input_tokens": 1200, "output_tokens": 340,
                                 "cache_write_tokens": 5000, "cache_read_tokens": 80000}
                }}
            },
            {
                "source_event_id": format!("{job_id}-report-1"),
                "kind": {"name": "agent.observed", "detail": {
                    "terminal_address": job_id,
                    "engine": "agy",
                    "fidelity": "control_only",
                    "origins": ["spawn_control"],
                    "event_kind": "usage_report",
                    "observed_at_ms": now_ms(),
                    "metadata": {"attempt": 1, "source": "unavailable",
                                 "reason": "no_native_usage", "account": "keep:0123456789abcdef",
                                 "fault": "rate_limited", "sampled_at_ms": now_ms(),
                                 "unknown_member": true}
                }}
            }
        ]
    }))
    .unwrap()
}

/// A usage report and the six-field usage entries ingest together: the
/// gateway advertises the extension in its answer, the six-member cost
/// message is unchanged and booked under the job's execution, the report is
/// stored normalized (unknown members dropped), and a duplicate delivery
/// deduplicates both.
#[test]
fn usage_report_and_six_field_usage_ingest_together() {
    use spawn_core::event::{EventKind, GlobalPosition};
    use spawn_core::port::EventLog;

    let (schema, owner, harness) = setup("gw_usage_report");
    assert_eq!(enroll(&owner, &harness).status, 200);
    let node = signer();
    let reply = beat(&harness, &node, 1);
    assert_eq!(reply.status, 200, "{}", reply.json());
    let ack = Ack::parse(&reply.body).expect("a beat answer");
    assert_eq!(
        ack.features.as_ref().and_then(|f| f.get("usage-report")),
        Some(&1),
        "the gateway advertises the report extension"
    );

    let job_id = "agent-0123456789ab-usage01";
    held_agent_job(&owner, &schema, job_id);
    let payload = usage_report_payload(job_id);
    let first = harness.post(&node, "/node/v1/agent-events", 2, &payload);
    assert_eq!(first.status, 200, "{}", first.json());
    let ans: NodeAgentEventsAnswer = serde_json::from_slice(&first.body).unwrap();
    assert_eq!((ans.received, ans.inserted, ans.deduplicated), (2, 2, 0));
    assert_eq!(
        ans.execution_id.as_deref(),
        Some("exec_agent-0123456789ab-usage01")
    );
    assert_eq!((ans.usage_inserted, ans.usage_dropped), (Some(1), Some(0)));

    let again = harness.post(&node, "/node/v1/agent-events", 3, &payload);
    assert_eq!(again.status, 200);
    let ans: NodeAgentEventsAnswer = serde_json::from_slice(&again.body).unwrap();
    assert_eq!((ans.inserted, ans.deduplicated), (0, 2));
    assert_eq!((ans.usage_inserted, ans.usage_dropped), (Some(0), Some(0)));

    let events = owner.read_global(GlobalPosition::default(), 50).unwrap();
    let report = events
        .iter()
        .find_map(|e| match &e.event.kind {
            EventKind::AgentObserved {
                event_kind,
                metadata,
                ..
            } if event_kind == "usage_report" => Some(metadata.clone()),
            _ => None,
        })
        .expect("the report is stored");
    assert_eq!(report.get("reason"), Some(&json!("no_native_usage")));
    assert_eq!(report.get("account"), Some(&json!("keep:0123456789abcdef")));
    assert!(report.get("unknown_member").is_none(), "{report}");
    let usage = events
        .iter()
        .find_map(|e| match &e.event.kind {
            EventKind::ModelUsage { message_id, .. } => Some(message_id.clone()),
            _ => None,
        })
        .expect("the cost entry is stored");
    assert_eq!(usage, "remote:agent-0123456789ab-usage01:msg_01");
}

/// A terminal with no job this node holds drops its usage, and the answer
/// says so: dropped is never read as zero cost.
#[test]
fn usage_for_a_terminal_without_a_held_job_is_reported_dropped() {
    let (_schema, owner, harness) = setup("gw_usage_dropped");
    assert_eq!(enroll(&owner, &harness).status, 200);
    let node = signer();
    assert_eq!(beat(&harness, &node, 1).status, 200);
    let payload = serde_json::to_vec(&json!({
        "v": 1,
        "cell_id": "c0",
        "terminal": "t9",
        "events": [{
            "source_event_id": "t9-usage-1",
            "kind": {"name": "agent.observed", "detail": {
                "terminal_address": "t9",
                "engine": "claude",
                "fidelity": "session_enriched",
                "event_kind": "model_usage",
                "observed_at_ms": now_ms(),
                "metadata": {"message_id": "msg_09", "model": "claude-opus-5-5",
                             "input_tokens": 1, "output_tokens": 1,
                             "cache_write_tokens": 0, "cache_read_tokens": 0}
            }}
        }]
    }))
    .unwrap();
    let reply = harness.post(&node, "/node/v1/agent-events", 2, &payload);
    assert_eq!(reply.status, 200, "{}", reply.json());
    let ans: NodeAgentEventsAnswer = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(ans.execution_id, None);
    assert_eq!((ans.usage_inserted, ans.usage_dropped), (Some(0), Some(1)));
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

fn ws_upgrade_headers() -> Vec<(String, String)> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL;

    vec![
        ("Connection".to_string(), "Upgrade".to_string()),
        ("Upgrade".to_string(), "websocket".to_string()),
        ("Sec-WebSocket-Version".to_string(), "13".to_string()),
        (
            "Sec-WebSocket-Key".to_string(),
            BASE64.encode(b"0123456789abcdef"),
        ),
        (
            "Sec-WebSocket-Protocol".to_string(),
            BRIDGE_WS_SUBPROTOCOL.to_string(),
        ),
    ]
}

fn write_valid_manifest(artifacts: &std::path::Path) {
    std::fs::write(
        artifacts.join("registry-manifest.json"),
        format!(
            r#"{{"registry":"{}","pack":{{"digest":"sha256:{}","size":1234}}}}"#,
            "e".repeat(64),
            "a".repeat(64),
        ),
    )
    .unwrap();
}

fn open_terminal_bridge_ws(
    addr: std::net::SocketAddr,
    signer: &NodeSigner,
    seq: u64,
) -> std::net::TcpStream {
    use std::fmt::Write as _;
    use std::io::Read as _;
    use std::net::TcpStream;

    let envelope = signer
        .sign(Method::Get, "/node/v1/terminal-bridge", seq, now_ms(), b"")
        .unwrap();
    let mut raw_req = format!("GET /node/v1/terminal-bridge HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in ws_upgrade_headers() {
        let _ = write!(raw_req, "{k}: {v}\r\n");
    }
    for (k, v) in envelope.to_headers() {
        let _ = write!(raw_req, "{k}: {v}\r\n");
    }
    raw_req.push_str("\r\n");

    let mut ws_tcp = TcpStream::connect(addr).unwrap();
    ws_tcp
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    ws_tcp
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    ws_tcp.write_all(raw_req.as_bytes()).unwrap();
    ws_tcp.flush().unwrap();

    let mut resp = Vec::new();
    let mut buf = [0u8; 2048];
    while !resp.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = ws_tcp.read(&mut buf).unwrap();
        assert!(n > 0, "unexpected EOF waiting for 101");
        resp.extend_from_slice(&buf[..n]);
    }
    let head = std::str::from_utf8(&resp).unwrap();
    assert!(
        head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{head}"
    );
    ws_tcp
}

fn sync_bridge_ws_ping(stream: &mut std::net::TcpStream, ts_ms: u64) {
    use spawn_node_proto::terminal_bridge::{BridgeFrame, encode_bridge_frame, parse_bridge_frame};
    use std::io::Read as _;

    let payload = encode_bridge_frame(&BridgeFrame::Ping { ts_ms }).unwrap();
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x81);
    if payload.len() <= 125 {
        frame.push(0x80 | u8::try_from(payload.len()).unwrap());
    } else {
        frame.push(0x80 | 0x7e);
        frame.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
    }
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream.write_all(&frame).unwrap();
    stream.flush().unwrap();

    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).unwrap();
    assert_eq!(hdr[0], 0x81);
    let len = match hdr[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).unwrap();
            usize::from(u16::from_be_bytes(ext))
        }
        n => usize::from(n),
    };
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).unwrap();
    assert!(matches!(
        parse_bridge_frame(&body).unwrap(),
        BridgeFrame::Pong { ts_ms: got } if got == ts_ms
    ));
}

#[test]
fn enroll_requires_beat_before_terminal_bridge_upgrade() {
    let (_schema, owner, harness) = setup("gw_enroll_beat_first");
    write_valid_manifest(&harness.artifacts);
    let node = signer();

    let enrolled = enroll(&owner, &harness);
    assert_eq!(enrolled.status, 200, "{}", enrolled.json());
    assert!(harness.gateway.keys().get(&node_id()).is_none());

    // A valid POST /node/v1/spec before the first heartbeat succeeds but must NOT populate KeyCache.
    let spec_reply = harness.post(&node, "/node/v1/spec", 1, &read("spec.json"));
    assert_eq!(spec_reply.status, 200, "{}", spec_reply.json());
    spec_reply.verify(&node_id(), &boot_id(), 1);
    assert!(harness.gateway.keys().get(&node_id()).is_none());

    let headers = ws_upgrade_headers();
    harness
        .get(&node, "/node/v1/terminal-bridge", 2, &headers)
        .assert_refused(Refusal::BeatFirst, 2);
    harness
        .get(&node, "/node/v1/registry-manifest", 3, &[])
        .assert_refused(Refusal::BeatFirst, 3);

    let beaten = beat(&harness, &node, 4);
    assert_eq!(beaten.status, 200, "{}", beaten.json());

    let manifest = harness.get(&node, "/node/v1/registry-manifest", 5, &[]);
    assert_eq!(manifest.status, 200, "{}", manifest.json());
    let ws_tcp = open_terminal_bridge_ws(harness.addr, &node, 6);
    drop(ws_tcp);
    harness
        .gateway
        .terminal_bridge()
        .drain(Duration::from_secs(2));
}

#[test]
fn same_key_reenrollment_evicts_live_bridge_and_requires_beat_first() {
    use std::io::Read as _;

    let (_schema, owner, harness) = setup("gw_same_key_reenroll");
    write_valid_manifest(&harness.artifacts);
    let node = signer();
    assert_eq!(enroll(&owner, &harness).status, 200);
    assert_eq!(beat(&harness, &node, 1).status, 200);

    let mut live_ws = open_terminal_bridge_ws(harness.addr, &node, 2);
    sync_bridge_ws_ping(&mut live_ws, 42);

    let tok2 = EnrollToken::new([0x5au8; 32], &primary_key().public_key());
    let tok2_sha: [u8; 32] = spawn_node_proto::codec::sha256(tok2.as_str().as_bytes());
    owner
        .node_enroll_token("n252", None, &tok2_sha, 600_000)
        .expect("fresh token");
    let mut re_body = format!(
        "{{\"v\":1,\"token\":\"{}\",\"pubkey\":\"{}\",\"spec\":",
        tok2.as_str(),
        v("node_pubkey_b64u")
    )
    .into_bytes();
    re_body.extend_from_slice(&read("spec.json"));
    re_body.push(b'}');
    let re_enrolled = harness.post(&node, "/node/v1/enroll", 0, &re_body);
    assert_eq!(re_enrolled.status, 200, "{}", re_enrolled.json());

    assert!(harness.gateway.keys().get(&node_id()).is_none());
    let mut eof_buf = [0u8; 32];
    assert_eq!(live_ws.read(&mut eof_buf).unwrap_or(0), 0);

    let headers = ws_upgrade_headers();
    harness
        .get(&node, "/node/v1/terminal-bridge", 3, &headers)
        .assert_refused(Refusal::BeatFirst, 3);
    harness
        .get(&node, "/node/v1/registry-manifest", 4, &[])
        .assert_refused(Refusal::BeatFirst, 4);

    let other_boot = NodeSigner::new(common::node_key(), &"f".repeat(32)).unwrap();
    let other_up = harness.get(&other_boot, "/node/v1/terminal-bridge", 1, &headers);
    assert_eq!(other_up.status, 409);
    assert_eq!(other_up.json()["error"].as_str(), Some("beat_first"));
    other_up.verify(&node_id(), &other_boot.boot_id, 1);

    let other_man = harness.get(&other_boot, "/node/v1/registry-manifest", 2, &[]);
    assert_eq!(other_man.status, 409);
    assert_eq!(other_man.json()["error"].as_str(), Some("beat_first"));
    other_man.verify(&node_id(), &other_boot.boot_id, 2);

    assert_eq!(beat(&harness, &node, 1).status, 200);
    assert_eq!(
        harness
            .get(&node, "/node/v1/registry-manifest", 2, &[])
            .status,
        200
    );
    let next_ws = open_terminal_bridge_ws(harness.addr, &node, 3);
    drop(next_ws);
    harness
        .gateway
        .terminal_bridge()
        .drain(Duration::from_secs(2));
}
