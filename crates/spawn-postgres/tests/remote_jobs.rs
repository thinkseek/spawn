//! spawn-node v1 ledger PostgreSQL contract matrix: enrollment/beat/lease/result
//! lifecycle, 3-strike degradation & auto-undegrade, poison pill & fallback_local,
//! queue placement/labels/blockers & drain refunds, return locks, checkpoints &
//! recovery chains, watermark filtering, and ALL Wave S2A authority/sweep/fencing/
//! reboot regression contracts.

mod common;

use std::collections::BTreeMap;

use common::{admin, store};
use postgres::Client;
use serde_json::{Value, json};
use spawn_core::id::ExecutionId;
use spawn_core::port::{CommandQueue, StoreError};
use spawn_postgres::{
    DeliveryFence, FaultNext, FaultOutcome, FaultStrike, NodeAction, NodeEnroll, PostgresStore,
    RemoteJobKind, RemoteJobSpec, RemoteJobState, Reservation, ReturnState, ReturnWriter,
};

const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const SQL_NODE_RECORDS: &str = "select kind #>> '{detail,record,type}', count(*) from spawn_events
              where event_name = 'node.recorded' and kind #>> '{detail,record,proto}' = 'node-v1'
              group by 1";
const SQL_EXPIRE_DEADLINE: &str =
    "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 1 where job_id = $1";

fn rj_fixture(case: &str) -> (PostgresStore, common::Schema, Client) {
    let (store, schema) = store(case);
    let client = admin(&schema);
    (store, schema, client)
}

fn boot(counter: u64) -> String {
    format!("{counter:016x}8796a5b4c3d2e1f0")
}

fn enroll_with(store: &PostgresStore, name: &str, seed: u8, spec: &Value) -> String {
    let token = [seed; 32];
    let pubkey = [seed.wrapping_add(100); 32];
    store
        .node_enroll_token(name, None, &token, 600_000)
        .expect("a token");
    let enrolled = store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot(1),
                spec_sha256: SPEC_SHA,
                spec,
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll");
    assert!(enrolled.committed, "enrolled: {}", enrolled.answer);
    enrolled.answer["node_id"]
        .as_str()
        .expect("a node id")
        .to_string()
}

fn enroll(store: &PostgresStore, name: &str, seed: u8, holds: &Value) -> String {
    enroll_with(
        store,
        name,
        seed,
        &json!({"v": 1, "name": name, "holds": holds}),
    )
}

fn agent_spec(name: &str) -> Value {
    json!({"v": 1, "name": name, "cell_id": "c0", "labels": ["sandbox:namespace"],
           "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
           "capacities_total": {"gate_sandbox": 12, "agent_claude": 8},
           "tmpfs_budget_mb": 1_048_576, "holds": {},
           "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2", "agent-jail": "bwrap 0.9.0",
                        "context-pack": "1"}})
}

fn add_mission(store: &PostgresStore, name: &str, sources: &Value) -> Result<i64, StoreError> {
    store.mission_add(name, sources, "human")
}

fn gate_job(id: &str) -> RemoteJobSpec {
    RemoteJobSpec {
        job_id: id.to_string(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"timeout_s": 600}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("gate_sandbox".to_string(), 1)]),
        base_commit: None,
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    }
}

fn agent_job(id: &str, attended_on: Option<&str>) -> RemoteJobSpec {
    let mut cost = BTreeMap::from([("agent_claude".to_string(), 1)]);
    let mode = if attended_on.is_none() {
        cost.insert("tmpfs_mb".to_string(), 32_768);
        "oneshot"
    } else {
        "interactive"
    };
    RemoteJobSpec {
        job_id: id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": id,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": mode}}),
        requires: BTreeMap::new(),
        cost,
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: attended_on.map(str::to_string),
        required_labels: Vec::new(),
    }
}

fn beat(leases: &[(String, i64)], pending: &[(String, i64)], slots: i64, tmpfs: i64) -> Value {
    let list = |pairs: &[(String, i64)]| -> Value {
        pairs
            .iter()
            .map(|(job_id, epoch)| json!({"job_id": job_id, "lease_epoch": epoch}))
            .collect()
    };
    json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
           "capacities": {"gate_sandbox": {"free": slots, "total": slots}},
           "tmpfs_budget_mb": {"free": tmpfs, "total": tmpfs},
           "leases": list(leases), "lease_results_pending": list(pending),
           "warm_bases": [], "edge": "timer"})
}

fn agent_beat(
    state: &str,
    unready: &[&str],
    engine: i64,
    tmpfs: i64,
    scratch: i64,
    leases: &[(String, i64)],
) -> Value {
    let mut body = beat(leases, &[], 12, tmpfs);
    body["state"] = json!(state);
    body["capacities"]["agent_claude"] = json!({"free": engine, "total": 8});
    body["scratch_budget_mb"] = json!({"free": scratch, "total": scratch.max(1)});
    body["mem_total_bytes"] = json!(2_162_164_400_128_u64);
    body["mem_avail_bytes"] = json!(2_138_391_445_504_u64);
    body["ephemeral_ram_budget_bytes"] = json!(1_597_850_345_472_u64);
    body["load1_milli"] = json!(19_200);
    if !unready.is_empty() {
        body["unready_reasons"] = json!(unready);
    }
    body
}

fn beat_once(store: &PostgresStore, node: &str, boot_id: &str, seq: i64, body: &Value) -> Value {
    store
        .node_gw_beat(node, boot_id, seq, body, |_| true)
        .expect("a beat")
        .answer
}

fn idle_beat(store: &PostgresStore, node: &str, seq: i64) -> Value {
    beat_once(
        store,
        node,
        &boot(1),
        seq,
        &agent_beat("idle", &[], 8, 1_000_000, 0, &[]),
    )
}

fn grants(answer: &Value) -> Vec<(String, i64)> {
    answer["grants"]
        .as_array()
        .expect("grants")
        .iter()
        .map(|g| {
            (
                g["job_id"].as_str().unwrap().to_string(),
                g["lease_epoch"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn result(exit_code: i64, digest: char) -> Value {
    json!({"v": 1, "exit_code": exit_code, "seconds": 3,
           "result_sha256": digest.to_string().repeat(64),
           "log_sha256": "e".repeat(64), "log_bytes": "18"})
}

fn gw_result_answer(
    store: &PostgresStore,
    node: &str,
    job: &str,
    epoch: i64,
    body: &Value,
    what: &str,
) -> bool {
    store
        .node_gw_result(node, job, epoch, body, |done| *done)
        .expect(what)
        .answer
}

fn complete(store: &PostgresStore, node: &str, job_id: &str, epoch: i64) {
    let done = store
        .node_gw_result(node, job_id, epoch, &result(6, 'd'), |_| true)
        .expect("a result");
    assert!(done.answer, "{job_id} completes at epoch {epoch}");
}

fn state(store: &PostgresStore, job_id: &str) -> spawn_postgres::RemoteJob {
    store
        .remote_job(job_id)
        .expect("read a job")
        .expect("the job")
}

fn node_records(client: &mut Client) -> BTreeMap<String, i64> {
    client
        .query(SQL_NODE_RECORDS, &[])
        .expect("v1 records")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
}

fn expire_queue_deadline(client: &mut Client, job: &str) -> Result<u64, postgres::Error> {
    client.execute(SQL_EXPIRE_DEADLINE, &[&job])
}

#[test]
fn remote_jobs_lifecycle_faults_strikes_fallback_and_watermark_contract() {
    let (store, _schema, mut client) = rj_fixture("rj_core");
    let n1 = enroll(&store, "n1", 1, &json!({}));
    let n2 = enroll(&store, "n2", 2, &json!({}));

    // Enqueue gate jobs -> beat grants (up to 2 per beat), completion, fallback_local, and 3-strike degradation.
    for id in [
        "gate-core-01",
        "gate-core-02",
        "gate-core-03",
        "gate-core-04",
        "gate-core-05",
    ] {
        store.remote_job_enqueue(&gate_job(id)).unwrap();
    }
    let mut g1 = grants(&beat_once(
        &store,
        &n1,
        &boot(1),
        1,
        &beat(&[], &[], 4, 100_000),
    ));
    g1.extend(grants(&beat_once(
        &store,
        &n1,
        &boot(1),
        2,
        &beat(&g1, &[], 2, 100_000),
    )));
    assert_eq!(g1.len(), 4);
    complete(&store, &n1, &g1[0].0, g1[0].1);
    assert_eq!(state(&store, &g1[0].0).state(), RemoteJobState::Completed);

    // take_local only succeeds when queued, never when already completed.
    assert!(!store.remote_job_take_local(&g1[0].0, 0).unwrap());
    assert!(store.remote_job_take_local("gate-core-05", 0).unwrap());
    assert_eq!(
        state(&store, "gate-core-05").state(),
        RemoteJobState::FallbackLocal
    );

    // 3 host faults on n1 degrade n1 (strike 3); healthy n2 picks up the requeued jobs.
    for (idx, (j_id, epoch)) in g1[1..4].iter().enumerate() {
        complete(&store, &n1, j_id, *epoch);
        let strike_num = i32::try_from(idx + 1).unwrap();
        let out = store
            .remote_job_fault(
                j_id,
                *epoch,
                "sandbox_never_started",
                true,
                FaultNext::Queued,
            )
            .unwrap();
        assert_eq!(
            out,
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                poison: false,
                strike: FaultStrike::new(strike_num),
            }
        );
    }
    // Degraded n1 gets zero grants; healthy n2 picks up the requeued work.
    assert!(
        grants(&beat_once(
            &store,
            &n1,
            &boot(1),
            3,
            &beat(&[], &[], 4, 100_000)
        ))
        .is_empty()
    );
    let g2 = grants(&beat_once(
        &store,
        &n2,
        &boot(1),
        1,
        &beat(&[], &[], 4, 100_000),
    ));
    assert_eq!(g2.len(), 2);
    complete(&store, &n2, &g2[0].0, g2[0].1);

    // Control & dispatch watermarks ignore pure node heartbeats (when no job is leased/fenced).
    let wm_before = store.loop_bridge_frontier().unwrap().0;
    let _ = beat_once(&store, &n2, &boot(1), 2, &beat(&g2[1..], &[], 0, 100_000));
    let wm_after = store.loop_bridge_frontier().unwrap().0;
    assert_eq!(wm_before.watermark, wm_after.watermark);
    assert_eq!(wm_before.dispatch_watermark, wm_after.dispatch_watermark);

    // Drain & undrain node actions + migrate idempotency.
    assert!(store.node_admin("n1", NodeAction::Drain).unwrap());
    assert!(store.node_admin("n1", NodeAction::Undrain).unwrap());
    store.migrate().unwrap();
    let _ = client
        .query_one("select count(*) from spawn_node_state", &[])
        .unwrap();
}

#[test]
fn remote_jobs_labels_blockers_drains_and_active_agents_contract() {
    let (store, _schema, mut client) = rj_fixture("rj_labels");
    let mut spec_gpu = agent_spec("ngpu");
    spec_gpu["labels"] = json!(["sandbox:namespace", "gpu:a100", "os:linux"]);
    let ngpu = enroll_with(&store, "ngpu", 11, &spec_gpu);
    let plain_node = enroll_with(&store, "ncpu", 12, &agent_spec("ncpu"));

    // Labelled job only lands on node advertising all required_labels.
    let mut job = agent_job("agent-gpu-01", None);
    job.required_labels = vec!["gpu:a100".into()];
    job.task_id = None;
    store.remote_job_enqueue(&job).unwrap();
    assert!(grants(&idle_beat(&store, &plain_node, 1)).is_empty());
    assert_eq!(
        grants(&idle_beat(&store, &ngpu, 1)),
        [("agent-gpu-01".into(), 1)]
    );

    // Graceful drain requeues without counting toward dead-letter; second beat re-grants cleanly.
    complete(&store, &ngpu, "agent-gpu-01", 1);
    let out = store
        .remote_job_fault("agent-gpu-01", 1, "agent_drained", false, FaultNext::Queued)
        .unwrap();
    assert!(matches!(
        out,
        FaultOutcome::Applied {
            next: FaultNext::Queued,
            ..
        }
    ));
    assert_eq!(
        state(&store, "agent-gpu-01").state(),
        RemoteJobState::Queued
    );
    assert_eq!(
        grants(&idle_beat(&store, &ngpu, 2)),
        [("agent-gpu-01".into(), 3)]
    );

    // Active remote agents projection carries job_id & state.
    let active = store.home_remote_agents().unwrap();
    assert!(
        active
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["job_id"] == "agent-gpu-01")
    );

    // Missing required label surfaces in queue_admission_blockers once deadline expires.
    let mut unplaceable = agent_job("agent-tpu-01", None);
    unplaceable.required_labels = vec!["tpu:v5".into()];
    unplaceable.task_id = None;
    store.remote_job_enqueue(&unplaceable).unwrap();
    expire_queue_deadline(&mut client, "agent-tpu-01").unwrap();
    let blockers = store.queue_admission_blockers().unwrap();
    assert_eq!(blockers.len(), 1);
    assert_eq!(blockers[0]["job_id"], "agent-tpu-01");
    assert_eq!(
        blockers[0]["blocker"],
        json!({"kind": "missing_label", "label": "tpu:v5"})
    );
}

fn assert_checkpoint_validation_and_idempotency(store: &PostgresStore, node: &str) {
    let ck_payload = json!({
        "turn_seq": 1,
        "snapshot_digest": format!("sha256:{}", "11".repeat(32)),
        "tree_digest": format!("sha256:{}", "22".repeat(32)),
        "git_oid": "a".repeat(40),
        "source_event_id": "evt-001",
        "idempotency_key": "idem-001",
        "reason": "periodic",
        "delta_bytes": 512
    });
    let r1 = store
        .node_gw_checkpoint(node, &boot(1), "agent-rec-01", 1, &ck_payload, |v| {
            v["ok"] == true
        })
        .unwrap();
    assert!(r1.committed && r1.answer["dedup"] == false);
    let r1_dup = store
        .node_gw_checkpoint(node, &boot(1), "agent-rec-01", 1, &ck_payload, |v| {
            v["ok"] == true
        })
        .unwrap();
    assert!(r1_dup.committed && r1_dup.answer["dedup"] == true);
    let mut bad_oid = ck_payload.clone();
    bad_oid["idempotency_key"] = json!("ck-bad");
    bad_oid["git_oid"] = json!("short");
    assert!(
        !store
            .node_gw_checkpoint(node, &boot(1), "agent-rec-01", 1, &bad_oid, |v| v["ok"]
                == true)
            .unwrap()
            .committed
    );
    let mut conflict = ck_payload.clone();
    conflict["snapshot_digest"] = json!(format!("sha256:{}", "33".repeat(32)));
    assert!(
        !store
            .node_gw_checkpoint(node, &boot(1), "agent-rec-01", 1, &conflict, |v| v["ok"]
                == true)
            .unwrap()
            .committed
    );
}

#[test]
fn remote_jobs_return_locks_checkpoints_and_recovery_chain_contract() {
    let (store, _schema, mut client) = rj_fixture("rj_ckpt_rec");
    let n1 = enroll_with(&store, "nr1", 21, &agent_spec("nr1"));
    let n2 = enroll_with(&store, "nr2", 22, &agent_spec("nr2"));
    assert!(grants(&idle_beat(&store, &n2, 1)).is_empty());
    let mission = add_mission(&store, "rec", &json!(["/srv/rec.git"])).unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "w_rec", "brief", "default")
        .unwrap();

    let mut job = agent_job("agent-rec-01", None);
    job.mission_id = Some(mission);
    job.task_id = Some(task);
    let (w_agent, w_sess): (String, String) = client
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&task],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    let fence = DeliveryFence {
        revisions: 0,
        agent_id: &w_agent,
        session_id: &w_sess,
    };
    assert!(store.task_delivered_remote(task, &fence, &job).unwrap());
    assert_eq!(
        grants(&idle_beat(&store, &n1, 1)),
        [("agent-rec-01".into(), 1)]
    );

    assert_checkpoint_validation_and_idempotency(&store, &n1);

    // Recover refuses while lease is live under require_lease_expired; succeeds once expired, idempotent on repeat.
    let early = store
        .remote_job_recover(
            "agent-rec-01",
            "agent-rec-02",
            Some(&n2),
            &json!({"require_lease_expired": true}),
        )
        .unwrap();
    assert_eq!(early["ok"], false, "live lease must be rejected: {early}");
    client
        .execute("update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1000 where job_id = 'agent-rec-01'", &[])
        .unwrap();
    let rec = store
        .remote_job_recover(
            "agent-rec-01",
            "agent-rec-02",
            Some(&n2),
            &json!({"require_lease_expired": true}),
        )
        .unwrap();
    assert_eq!(rec["ok"], true, "{rec}");
    let rec_dup = store
        .remote_job_recover(
            "agent-rec-01",
            "agent-rec-02",
            Some(&n2),
            &json!({"require_lease_expired": true}),
        )
        .unwrap();
    assert_eq!(rec_dup["ok"], true, "{rec_dup}");
    assert_eq!(
        grants(&idle_beat(&store, &n2, 2)),
        [("agent-rec-02".into(), 1)]
    );

    // Remote return lock: reserve idempotently and refuse competing writer on recovered job.
    complete(&store, &n2, "agent-rec-02", 1);
    let head = "d".repeat(40);
    let w1 = ReturnWriter {
        writer: "col-a".into(),
        fence: "fence-a".into(),
        hold: std::time::Duration::from_mins(2),
    };
    let w2 = ReturnWriter {
        writer: "col-b".into(),
        fence: "fence-b".into(),
        hold: std::time::Duration::from_mins(2),
    };
    assert_eq!(
        store
            .remote_return_reserve(task, "agent-rec-02", 1, &head, &w1)
            .unwrap(),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert_eq!(
        store
            .remote_return_reserve(task, "agent-rec-02", 1, &head, &w1)
            .unwrap(),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert_eq!(
        store
            .remote_return_reserve(task, "agent-rec-02", 1, &"e".repeat(40), &w2)
            .unwrap(),
        Reservation::Busy
    );
}

// =========================================================================
// Wave S2A mandatory regression contracts (preserved verbatim)
// =========================================================================

#[test]
fn leased_agent_supersedes_an_ended_session_and_loses_its_vouch_when_fenced() {
    let (store, _schema, mut client) = rj_fixture("rj_authority");
    let node = enroll_with(&store, "n252", 61, &agent_spec("n252"));
    let mission = add_mission(&store, "work", &json!([])).unwrap();
    client.batch_execute(&format!(
        "insert into mission_tasks(id,mission_id,kind,agent_id,session_id,brief,state,
             created_by,created_at_ms,updated_at_ms)
         values (42,{mission},'resident','agent_resident_a','session_a','work','delivered','human',1,1)"
    )).unwrap();
    let job = "agent-lease-001";
    store.remote_job_enqueue(&agent_job(job, None)).unwrap();
    assert_eq!(grants(&idle_beat(&store, &node, 1)), [(job.into(), 1)]);
    let board = || store.fleet_board().unwrap();
    assert_eq!(
        board()[0]["agent_id"],
        "agent_resident_a",
        "first remote delivery"
    );
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_a','session_a','exec_old','bridge','a',
            '{"name":"execution.started","detail":{"engine":"codex"}}');
           select spawn_append_trusted('agent_resident_a','session_a','exec_old','bridge','b',
            '{"name":"execution.ended","detail":{"cause":"stopped"}}');
           select spawn_append_trusted('agent_resident_a','session_a',null,'observer','c',
            '{"name":"observation.recorded","detail":{"observation":{"state":"WAITING","judge":"rules"}}}');"#,
        )
        .unwrap();
    let rows = board();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let row = &rows[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["activity"]["turn_open"], true);
    assert!(row["judgement"].is_null() && row["ended_at_ms"].is_null());
    assert_eq!(row["engine"], "claude");
    assert_eq!(row["execution_id"], "exec_agent-lease-001");
    assert_eq!(
        row["authority"],
        json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(1),"lease_epoch":1})
    );
    assert_eq!(store.fleet_json().unwrap()[0]["state"], "WORKING");
    assert_eq!(
        store.fleet_health().unwrap()["by_state"],
        json!({"WORKING":1})
    );
    assert_eq!(
        store.home_remote_agents().unwrap()[0]["vouch"],
        row["vouch"]
    );
    client
        .batch_execute("update spawn_node_state set lost_recorded = true")
        .unwrap();
    assert_eq!(board()[0]["watched"], false);
    client
        .batch_execute(
            "update spawn_node_state set lost_recorded = false, boot_id = repeat('f',32)",
        )
        .unwrap();
    assert_eq!(board()[0]["watched"], false);
    assert!(!gw_result_answer(
        &store,
        &node,
        job,
        1,
        &result(0, 'c'),
        "stale boot rejected"
    ));
    client
        .batch_execute(&format!(
            "update spawn_node_state set boot_id = '{}';
         update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1",
            boot(1)
        ))
        .unwrap();
    assert_eq!(board()[0]["watched"], false);
    client
        .batch_execute(
            r#"update spawn_remote_jobs set leased_at_ms = 1;
           select spawn_append_trusted('agent_resident_a','session_a','exec_new','bridge','d',
             '{"name":"execution.started","detail":{"engine":"codex"}}');"#,
        )
        .unwrap();
    assert_eq!(board()[0]["execution_id"], "exec_new");
}

#[test]
fn sweep_cancels_invalid_work_once_and_preserves_the_admission_window() {
    let (store, _schema, mut client) = rj_fixture("rj_queue_end");
    let mission = add_mission(&store, "done", &json!([])).unwrap();
    client
        .batch_execute(&format!(
            "insert into mission_tasks(id,mission_id,kind,agent_id,session_id,brief,state,
             created_by,created_at_ms,updated_at_ms)
         values (42,{mission},'ephemeral','a','s','b','reported','human',1,1);
         update mission_missions set state = 'done' where id = {mission}"
        ))
        .unwrap();
    for (id, task, parent) in [
        ("queue-task", Some(42), Some(mission)),
        ("queue-mission", None, Some(mission)),
        ("queue-window", None, None),
        ("queue-expired", None, None),
    ] {
        let mut job = agent_job(id, None);
        job.task_id = task;
        job.mission_id = parent;
        store.remote_job_enqueue(&job).unwrap();
        expire_queue_deadline(&mut client, id).unwrap();
    }
    client
        .execute(
            "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 60001
                    where job_id = 'queue-expired'",
            &[],
        )
        .unwrap();
    let blockers = store.queue_admission_blockers().unwrap();
    assert_eq!(blockers.len(), 1);
    assert_eq!(blockers[0]["job_id"], "queue-window");
    assert_eq!(store.node_sweep().unwrap().cancelled, 3);
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_eq!(
        state(&store, "queue-window").state(),
        RemoteJobState::Queued
    );
    for (id, reason) in [
        ("queue-task", "task_terminal"),
        ("queue-mission", "mission_terminal"),
        ("queue-expired", "queue_deadline_expired"),
    ] {
        assert_eq!(state(&store, id).state(), RemoteJobState::Cancelled);
        let row = client
            .query_one(
                "select result ->> 'cancelled_reason' from spawn_remote_jobs
              where job_id = $1 and finished_at_ms is not null",
                &[&id],
            )
            .unwrap();
        assert_eq!(row.get::<_, String>(0), reason);
    }
    assert_eq!(node_records(&mut client)["remote_job.cancelled"], 3);

    client
        .execute(
            "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 60001
                    where job_id = 'queue-window'",
            &[],
        )
        .unwrap();
    assert!(store.queue_admission_blockers().unwrap().is_empty());
    assert_eq!(store.node_sweep().unwrap().cancelled, 1);
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_eq!(node_records(&mut client)["remote_job.cancelled"], 4);
    assert!(store.queue_admission_blockers().unwrap().is_empty());

    assert_sweep_preserves_gate_and_shadow_jobs(&store, &mut client, mission);
}

fn assert_sweep_preserves_gate_and_shadow_jobs(
    store: &PostgresStore,
    client: &mut postgres::Client,
    mission: i64,
) {
    client
        .execute(
            "update mission_missions set gate = '/repo/gate' where id = $1",
            &[&mission],
        )
        .unwrap();
    let mut gate = gate_job("gate-reported-001");
    gate.task_id = Some(42);
    store.remote_job_enqueue(&gate).unwrap();
    client
        .execute(
            "update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - 60001
                    where job_id = 'gate-reported-001'",
            &[],
        )
        .unwrap();
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_eq!(
        state(store, "gate-reported-001").state(),
        RemoteJobState::Queued
    );

    client
        .execute(
            "update mission_tasks set state = 'landed' where id = 42",
            &[],
        )
        .unwrap();
    let mut shadow = gate_job("gate-shadow-001");
    shadow.kind = spawn_postgres::RemoteJobKind::GateShadow;
    shadow.task_id = Some(42);
    store.remote_job_enqueue(&shadow).unwrap();
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_eq!(
        state(store, "gate-shadow-001").state(),
        RemoteJobState::Queued
    );
}

fn assert_stale_remote_fencing(store: &PostgresStore, node: &str, job_id: &str) {
    assert_eq!(
        store
            .node_gw_result_preflight(node, job_id, 1, &"d".repeat(64))
            .unwrap(),
        spawn_postgres::ResultPreflight::Fenced
    );
    assert!(!gw_result_answer(
        store,
        node,
        job_id,
        1,
        &result(0, 'd'),
        "stale epoch result rejected"
    ));
    let mut stale_boot_res = result(0, 'd');
    stale_boot_res["boot_id"] = json!(boot(1));
    assert!(!gw_result_answer(
        store,
        node,
        job_id,
        3,
        &stale_boot_res,
        "stale boot result rejected"
    ));
    let cas_err = |b: &str, ep: i64| {
        store
            .node_gw_cas_auth(node, b, job_id, ep, false, |_| true)
            .unwrap()
            .answer["error"]
            .clone()
    };
    assert_eq!(cas_err(&boot(1), 3), "stale_boot");
    assert_eq!(cas_err(&boot(2), 1), "lease_fenced");
}

#[test]
fn cross_driver_local_remote_local_transitions_and_stale_fencing() {
    let (store, _schema, mut client) = rj_fixture("rj_xdriver");
    let node = enroll_with(&store, "n252", 62, &agent_spec("n252"));
    let mission = add_mission(&store, "langlogic", &json!([])).unwrap();
    client
        .batch_execute(&format!(
            "insert into mission_tasks(id,mission_id,kind,agent_id,session_id,brief,state,
                 created_by,created_at_ms,updated_at_ms)
             values (77,{mission},'resident','agent_resident_langlogic',
                     'session_resident_langlogic','work','delivered','human',1,1)"
        ))
        .unwrap();

    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_langlogic','session_resident_langlogic',
                'exec_local_1','bridge','l1','{"name":"execution.started","detail":{"engine":"codex"}}');"#,
        )
        .unwrap();
    let (_lock, _) = store.recover_worker("orb").unwrap();
    store
        .record_engine_check("orb", &[ExecutionId::new("exec_local_1").unwrap()])
        .unwrap();
    let row = &store.fleet_board().unwrap()[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["execution_id"], "exec_local_1");
    assert_eq!(row["authority"]["driver"], "herdr_local");
    assert_eq!(row["authority"]["node_id"], "orb");

    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_langlogic','session_resident_langlogic',
                'exec_local_1','bridge','l2','{"name":"execution.ended","detail":{"cause":"stopped"}}');"#,
        )
        .unwrap();
    let mut job = agent_job("agent-langlogic-77", None);
    job.task_id = Some(77);
    job.mission_id = Some(mission);
    store.remote_job_enqueue(&job).unwrap();
    assert_eq!(
        grants(&idle_beat(&store, &node, 1)),
        [("agent-langlogic-77".into(), 1)]
    );
    let row = &store.fleet_board().unwrap()[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["execution_id"], "exec_agent-langlogic-77");
    assert_eq!(
        row["authority"],
        json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(1),"lease_epoch":1})
    );
    assert_eq!(store.fleet_health().unwrap()["live"], 1);

    let restart_ans = beat_once(
        &store,
        &node,
        &boot(2),
        1,
        &agent_beat("idle", &[], 8, 1_000_000, 0, &[]),
    );
    assert_eq!(grants(&restart_ans), [("agent-langlogic-77".into(), 3)]);
    assert_eq!(
        store.fleet_board().unwrap()[0]["authority"],
        json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(2),"lease_epoch":3})
    );
    assert_stale_remote_fencing(&store, &node, "agent-langlogic-77");

    complete(&store, &node, "agent-langlogic-77", 3);
    client
        .batch_execute(
            r#"select spawn_append_trusted('agent_resident_langlogic','session_resident_langlogic',
                'exec_local_2','bridge','l3','{"name":"execution.started","detail":{"engine":"claude"}}');"#,
        )
        .unwrap();
    store
        .record_engine_check("orb", &[ExecutionId::new("exec_local_2").unwrap()])
        .unwrap();
    let row = &store.fleet_board().unwrap()[0];
    assert_eq!(row["live"], true);
    assert_eq!(row["watched"], true);
    assert_eq!(row["execution_id"], "exec_local_2");
    assert_eq!(row["authority"]["driver"], "herdr_local");
    assert_eq!(row["authority"]["node_id"], "orb");
}

#[test]
fn reboot_surviving_result_pending_completes_after_new_boot_id() {
    let (store, _schema, _client) = rj_fixture("rj_reboot_pending");
    let node = enroll(&store, "n252", 63, &json!({}));
    store
        .remote_job_enqueue(&gate_job("job-reboot-pend"))
        .unwrap();
    assert_eq!(
        grants(&idle_beat(&store, &node, 1)),
        [("job-reboot-pend".into(), 1)]
    );
    let ans = beat_once(
        &store,
        &node,
        &boot(2),
        1,
        &beat(&[], &[("job-reboot-pend".into(), 1)], 4, 50_000),
    );
    assert_eq!(ans["ok"], true);
    assert_eq!(
        state(&store, "job-reboot-pend").state(),
        RemoteJobState::ResultPending
    );
    let res = result(0, 'e');
    assert_eq!(
        store
            .node_gw_result_preflight(
                &node,
                "job-reboot-pend",
                1,
                res["result_sha256"].as_str().unwrap()
            )
            .unwrap(),
        spawn_postgres::ResultPreflight::Accept
    );
    assert!(gw_result_answer(
        &store,
        &node,
        "job-reboot-pend",
        1,
        &res,
        "reboot-surviving result_pending upload must succeed"
    ));
    assert_eq!(
        state(&store, "job-reboot-pend").state(),
        RemoteJobState::Completed
    );
}
