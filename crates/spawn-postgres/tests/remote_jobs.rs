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
use spawn_core::port::CommandQueue;
use spawn_postgres::{
    DeliveryFence, FaultNext, FaultOutcome, FaultStrike, NodeAction, NodeEnroll, PostgresStore,
    RemoteJobKind, RemoteJobSpec, RemoteJobState, Reservation, ResultPreflight, ReturnState,
    ReturnWriter,
};

const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SQL_NODE_RECORDS: &str = "select kind #>> '{detail,record,type}', count(*) from spawn_events
    where event_name = 'node.recorded' and kind #>> '{detail,record,proto}' = 'node-v1' group by 1";

fn rj_fixture(case: &str) -> (PostgresStore, common::Schema, Client) {
    let (store, schema) = store(case);
    let client = admin(&schema);
    (store, schema, client)
}

fn boot(counter: u64) -> String {
    format!("{counter:016x}8796a5b4c3d2e1f0")
}

fn enroll_with(store: &PostgresStore, name: &str, seed: u8, spec: &Value) -> String {
    let (token, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store
        .node_enroll_token(name, None, &token, 600_000)
        .unwrap();
    let req = NodeEnroll {
        token_sha256: &token,
        pubkey: &pubkey,
        boot_id: &boot(1),
        spec_sha256: SPEC_SHA,
        spec,
    };
    let enrolled = store.node_gw_enroll(&req, |a| a["ok"] == true).unwrap();
    assert!(enrolled.committed, "enrolled: {}", enrolled.answer);
    enrolled.answer["node_id"].as_str().unwrap().to_string()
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
        "capacities_total": {"gate_sandbox": 12, "agent_claude": 8}, "tmpfs_budget_mb": 1_048_576, "holds": {},
        "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2", "agent-jail": "bwrap 0.9.0", "context-pack": "1"}})
}

fn gate_job(id: &str) -> RemoteJobSpec {
    RemoteJobSpec {
        job_id: id.into(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"timeout_s": 600}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([("gate_sandbox".into(), 1)]),
        base_commit: None,
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    }
}

fn agent_job(id: &str, attended_on: Option<&str>) -> RemoteJobSpec {
    let mut cost = BTreeMap::from([("agent_claude".into(), 1)]);
    let mode = if attended_on.is_none() {
        cost.insert("tmpfs_mb".into(), 32_768);
        "oneshot"
    } else {
        "interactive"
    };
    let base = "c".repeat(40);
    RemoteJobSpec {
        kind: RemoteJobKind::Agent,
        task_id: Some(42),
        spec: json!({"timeout_s": 14_400, "inputs": {"engine": "claude", "terminal": id,
            "workspace": {"repo": "spawn", "base": base}, "prompt_mode": mode}}),
        cost,
        base_commit: Some(base),
        attended_on: attended_on.map(str::to_string),
        ..gate_job(id)
    }
}

fn beat(leases: &[(String, i64)], pending: &[(String, i64)], slots: i64, tmpfs: i64) -> Value {
    let list = |pairs: &[(String, i64)]| -> Value {
        pairs
            .iter()
            .map(|(j, e)| json!({"job_id": j, "lease_epoch": e}))
            .collect()
    };
    json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
        "capacities": {"gate_sandbox": {"free": slots, "total": slots}},
        "tmpfs_budget_mb": {"free": tmpfs, "total": tmpfs},
        "leases": list(leases), "lease_results_pending": list(pending), "warm_bases": [], "edge": "timer"})
}

fn agent_beat(state: &str, engine: i64, tmpfs: i64, leases: &[(String, i64)]) -> Value {
    let mut body = beat(leases, &[], 12, tmpfs);
    body["state"] = json!(state);
    body["capacities"]["agent_claude"] = json!({"free": engine, "total": 8});
    body["scratch_budget_mb"] = json!({"free": 0, "total": 1});
    body["mem_total_bytes"] = json!(2_162_164_400_128_u64);
    body["mem_avail_bytes"] = json!(2_138_391_445_504_u64);
    body["ephemeral_ram_budget_bytes"] = json!(1_597_850_345_472_u64);
    body["load1_milli"] = json!(19_200);
    body["cpu_pct_tenths"] = json!(235);
    body
}

fn beat_once(store: &PostgresStore, node: &str, boot_id: &str, seq: i64, body: &Value) -> Value {
    store
        .node_gw_beat(node, boot_id, seq, body, |_| true)
        .unwrap()
        .answer
}

fn grants(answer: &Value) -> Vec<(String, i64)> {
    answer["grants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["job_id"].as_str().unwrap().into(),
                g["lease_epoch"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn idle_grants(store: &PostgresStore, node: &str, seq: i64) -> Vec<(String, i64)> {
    grants(&beat_once(
        store,
        node,
        &boot(1),
        seq,
        &agent_beat("idle", 8, 1_000_000, &[]),
    ))
}

fn gate_grants(
    store: &PostgresStore,
    node: &str,
    seq: i64,
    leases: &[(String, i64)],
    slots: i64,
) -> Vec<(String, i64)> {
    grants(&beat_once(
        store,
        node,
        &boot(1),
        seq,
        &beat(leases, &[], slots, 100_000),
    ))
}

fn result(exit_code: i64, digest: char) -> Value {
    json!({"v": 1, "exit_code": exit_code, "seconds": 3,
        "result_sha256": digest.to_string().repeat(64), "log_sha256": "e".repeat(64), "log_bytes": "18"})
}

fn gw_result(store: &PostgresStore, node: &str, job: &str, epoch: i64, body: &Value) -> bool {
    store
        .node_gw_result(node, job, epoch, body, |done| *done)
        .unwrap()
        .answer
}

fn complete(store: &PostgresStore, node: &str, job_id: &str, epoch: i64) {
    assert!(gw_result(store, node, job_id, epoch, &result(6, 'd')));
}

fn assert_state(store: &PostgresStore, job_id: &str, want: RemoteJobState) {
    assert_eq!(store.remote_job(job_id).unwrap().unwrap().state(), want);
}

fn node_records(client: &mut Client) -> BTreeMap<String, i64> {
    client
        .query(SQL_NODE_RECORDS, &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
}

fn set_deadline_offset(client: &mut Client, job: &str, ms_ago: i64) {
    client
        .execute("update spawn_remote_jobs set queue_deadline_ms = spawn_now_ms() - $2 where job_id = $1", &[&job, &ms_ago])
        .unwrap();
}

fn seed_task(
    client: &mut Client,
    id: i64,
    mission: i64,
    kind: &str,
    agent: &str,
    sess: &str,
    st: &str,
) {
    client
        .execute(
            "insert into mission_tasks(id,mission_id,kind,agent_id,session_id,brief,state,created_by,created_at_ms,updated_at_ms) \
             values ($1,$2,$3,$4,$5,'work',$6,'human',1,1)",
            &[&id, &mission, &kind, &agent, &sess, &st],
        )
        .unwrap();
}

fn append_trusted(
    client: &mut Client,
    agent: &str,
    sess: &str,
    exec: Option<&str>,
    src: &str,
    key: &str,
    kind: &Value,
) {
    client
        .query(
            "select spawn_append_trusted($1,$2,$3,$4,$5,$6)",
            &[&agent, &sess, &exec, &src, &key, kind],
        )
        .unwrap();
}

fn assert_board_live(row: &Value, exec_id: &str, authority: &Value) {
    assert_eq!(
        (&row["live"], &row["watched"], &row["execution_id"]),
        (&json!(true), &json!(true), &json!(exec_id))
    );
    assert_eq!(&row["authority"], authority);
}

#[test]
fn remote_jobs_lifecycle_faults_strikes_fallback_and_watermark_contract() {
    let (store, _schema, mut client) = rj_fixture("rj_core");
    let (n1, n2) = (
        enroll(&store, "n1", 1, &json!({})),
        enroll(&store, "n2", 2, &json!({})),
    );

    for i in 1..=5 {
        store
            .remote_job_enqueue(&gate_job(&format!("gate-core-0{i}")))
            .unwrap();
    }
    let mut g1 = gate_grants(&store, &n1, 1, &[], 4);
    g1.extend(gate_grants(&store, &n1, 2, &g1, 2));
    assert_eq!(g1.len(), 4);
    complete(&store, &n1, &g1[0].0, g1[0].1);
    assert_state(&store, &g1[0].0, RemoteJobState::Completed);

    // take_local only succeeds when queued, never when already completed.
    assert!(!store.remote_job_take_local(&g1[0].0, 0).unwrap());
    assert!(store.remote_job_take_local("gate-core-05", 0).unwrap());
    assert_state(&store, "gate-core-05", RemoteJobState::FallbackLocal);

    // 3 host faults on n1 degrade n1 (strike 3); healthy n2 picks up the requeued jobs.
    for (idx, (j_id, epoch)) in g1[1..4].iter().enumerate() {
        complete(&store, &n1, j_id, *epoch);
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
                strike: FaultStrike::new(i32::try_from(idx + 1).unwrap())
            }
        );
    }
    assert!(gate_grants(&store, &n1, 3, &[], 4).is_empty());
    let g2 = gate_grants(&store, &n2, 1, &[], 4);
    assert_eq!(g2.len(), 2);
    complete(&store, &n2, &g2[0].0, g2[0].1);

    // Control & dispatch watermarks ignore pure node heartbeats (when no job is leased/fenced).
    let wm_before = store.loop_bridge_frontier().unwrap().0;
    let _ = gate_grants(&store, &n2, 2, &g2[1..], 0);
    let wm_after = store.loop_bridge_frontier().unwrap().0;
    assert_eq!(
        (wm_before.watermark, wm_before.dispatch_watermark),
        (wm_after.watermark, wm_after.dispatch_watermark)
    );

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

    let enqueue_labeled = |id: &str, label: &str| {
        let mut job = agent_job(id, None);
        job.required_labels = vec![label.into()];
        job.task_id = None;
        store.remote_job_enqueue(&job).unwrap();
    };
    enqueue_labeled("agent-gpu-01", "gpu:a100");
    assert!(idle_grants(&store, &plain_node, 1).is_empty());
    assert_eq!(idle_grants(&store, &ngpu, 1), [("agent-gpu-01".into(), 1)]);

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
    assert_state(&store, "agent-gpu-01", RemoteJobState::Queued);
    assert_eq!(idle_grants(&store, &ngpu, 2), [("agent-gpu-01".into(), 3)]);

    assert!(
        store
            .home_remote_agents()
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["job_id"] == "agent-gpu-01")
    );

    // Missing required label surfaces in queue_admission_blockers once deadline expires.
    enqueue_labeled("agent-tpu-01", "tpu:v5");
    set_deadline_offset(&mut client, "agent-tpu-01", 1);
    let blockers = store.queue_admission_blockers().unwrap();
    assert_eq!(blockers.len(), 1);
    assert_eq!(
        (&blockers[0]["job_id"], &blockers[0]["blocker"]),
        (
            &json!("agent-tpu-01"),
            &json!({"kind": "missing_label", "label": "tpu:v5"})
        )
    );
}

fn assert_checkpoint_validation_and_idempotency(store: &PostgresStore, node: &str) {
    let ck = |payload: &Value| {
        store
            .node_gw_checkpoint(node, &boot(1), "agent-rec-01", 1, payload, |v| {
                v["ok"] == true
            })
            .unwrap()
    };
    let payload = json!({
        "turn_seq": 1, "snapshot_digest": format!("sha256:{}", "11".repeat(32)),
        "tree_digest": format!("sha256:{}", "22".repeat(32)), "git_oid": "a".repeat(40),
        "source_event_id": "evt-001", "idempotency_key": "idem-001", "reason": "periodic", "delta_bytes": 512
    });
    let r1 = ck(&payload);
    assert!(r1.committed && r1.answer["dedup"] == false);
    let r1_dup = ck(&payload);
    assert!(r1_dup.committed && r1_dup.answer["dedup"] == true);
    let mut bad_oid = payload.clone();
    bad_oid["idempotency_key"] = json!("ck-bad");
    bad_oid["git_oid"] = json!("short");
    assert!(!ck(&bad_oid).committed);
    let mut conflict = payload;
    conflict["snapshot_digest"] = json!(format!("sha256:{}", "33".repeat(32)));
    assert!(!ck(&conflict).committed);
}

#[test]
fn remote_jobs_return_locks_checkpoints_and_recovery_chain_contract() {
    let (store, _schema, mut client) = rj_fixture("rj_ckpt_rec");
    let n1 = enroll_with(&store, "nr1", 21, &agent_spec("nr1"));
    let n2 = enroll_with(&store, "nr2", 22, &agent_spec("nr2"));
    assert!(idle_grants(&store, &n2, 1).is_empty());
    let mission = store
        .mission_add("rec", &json!(["/srv/rec.git"]), "human")
        .unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "w_rec", "brief", "default")
        .unwrap();

    let mut job = agent_job("agent-rec-01", None);
    (job.mission_id, job.task_id) = (Some(mission), Some(task));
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
    let built = spawn_postgres::RemoteDeliveryFence::default();
    let ok = store.task_delivered_remote_as_built(task, &fence, &job, &built);
    assert!(ok.unwrap());
    assert_eq!(idle_grants(&store, &n1, 1), [("agent-rec-01".into(), 1)]);

    assert_checkpoint_validation_and_idempotency(&store, &n1);

    // Recover refuses while lease is live under require_lease_expired; succeeds once expired, idempotent on repeat.
    let recover = || {
        store
            .remote_job_recover(
                "agent-rec-01",
                "agent-rec-02",
                Some(&n2),
                &json!({"require_lease_expired": true}),
            )
            .unwrap()
    };
    assert_eq!(recover()["ok"], false);
    client.execute("update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1000 where job_id = 'agent-rec-01'", &[]).unwrap();
    assert_eq!(recover()["ok"], true);
    assert_eq!(recover()["ok"], true);
    assert_eq!(idle_grants(&store, &n2, 2), [("agent-rec-02".into(), 1)]);

    // Remote return lock: reserve idempotently and refuse competing writer on recovered job.
    complete(&store, &n2, "agent-rec-02", 1);
    let mk_w = |w: &str, f: &str| ReturnWriter {
        writer: w.into(),
        fence: f.into(),
        hold: std::time::Duration::from_mins(2),
    };
    let (w1, w2, head) = (
        mk_w("col-a", "fence-a"),
        mk_w("col-b", "fence-b"),
        "d".repeat(40),
    );
    let reserve = |h: &str, w: &ReturnWriter| {
        store
            .remote_return_reserve(task, "agent-rec-02", 1, h, w)
            .unwrap()
    };
    assert_eq!(
        reserve(&head, &w1),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert_eq!(
        reserve(&head, &w1),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert_eq!(reserve(&"e".repeat(40), &w2), Reservation::Busy);
}

// =========================================================================
// Wave S2A mandatory regression contracts (preserved verbatim)
// =========================================================================

/// A structured remote BLOCKED asks for a human on both reads, never via a stale local observation.
fn assert_remote_blocked_asks_a_human(store: &PostgresStore, client: &mut Client) {
    assert_eq!(store.fleet_json().unwrap()[0]["state"], "WORKING");
    let mut phase = |sql: &str| {
        client
            .batch_execute(&format!("update spawn_remote_jobs set {sql}"))
            .unwrap();
    };
    phase("runtime_phase = 'blocked', runtime_detail = 'approve?'");
    let fleet = &store.fleet_json().unwrap()[0];
    assert_eq!(
        (&fleet["state"], &fleet["attention"], &fleet["needs_human"]),
        (&json!("BLOCKED"), &json!(true), &json!(1))
    );
    assert!(fleet["judge"].is_null());
    let blocked = &store.fleet_board().unwrap()[0];
    assert_eq!(blocked["attention"], true);
    assert_eq!(
        (
            &blocked["judgement"]["needs_human"],
            &blocked["judgement"]["attention"]
        ),
        (&json!(1), &json!(true))
    );
    phase("runtime_phase = null, runtime_detail = null");
}

#[test]
fn leased_agent_supersedes_an_ended_session_and_loses_its_vouch_when_fenced() {
    let (store, _schema, mut client) = rj_fixture("rj_authority");
    let node = enroll_with(&store, "n252", 61, &agent_spec("n252"));
    let mission = store.mission_add("work", &json!([]), "human").unwrap();
    seed_task(
        &mut client,
        42,
        mission,
        "resident",
        "agent_resident_a",
        "session_a",
        "delivered",
    );
    let job = "agent-lease-001";
    store.remote_job_enqueue(&agent_job(job, None)).unwrap();
    assert_eq!(idle_grants(&store, &node, 1), [(job.into(), 1)]);
    let board = || store.fleet_board().unwrap();
    assert_eq!(board()[0]["agent_id"], "agent_resident_a");

    for (exec, src, key, kind) in [
        (
            Some("exec_old"),
            "bridge",
            "a",
            json!({"name":"execution.started","detail":{"engine":"codex"}}),
        ),
        (
            Some("exec_old"),
            "bridge",
            "b",
            json!({"name":"execution.ended","detail":{"cause":"stopped"}}),
        ),
        (
            None,
            "observer",
            "c",
            json!({"name":"observation.recorded","detail":{"observation":{"state":"WAITING","judge":"rules"}}}),
        ),
    ] {
        append_trusted(
            &mut client,
            "agent_resident_a",
            "session_a",
            exec,
            src,
            key,
            &kind,
        );
    }
    let rows = board();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let row = &rows[0];
    assert_board_live(
        row,
        "exec_agent-lease-001",
        &json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(1),"lease_epoch":1}),
    );
    assert_eq!(
        (&row["activity"]["turn_open"], &row["engine"]),
        (&json!(true), &json!("claude"))
    );
    assert!(row["judgement"].is_null() && row["ended_at_ms"].is_null());
    assert_eq!(
        store.fleet_health().unwrap()["by_state"],
        json!({"WORKING":1})
    );
    assert_eq!(
        store.home_remote_agents().unwrap()[0]["vouch"],
        row["vouch"]
    );
    assert_remote_blocked_asks_a_human(&store, &mut client);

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
    assert!(!gw_result(&store, &node, job, 1, &result(0, 'c')));
    client
        .batch_execute(&format!(
            "update spawn_node_state set boot_id = '{}'; update spawn_remote_jobs set lease_expires_ms = spawn_now_ms() - 1",
            boot(1)
        ))
        .unwrap();
    assert_eq!(board()[0]["watched"], false);
    client
        .batch_execute("update spawn_remote_jobs set leased_at_ms = 1")
        .unwrap();
    append_trusted(
        &mut client,
        "agent_resident_a",
        "session_a",
        Some("exec_new"),
        "bridge",
        "d",
        &json!({"name":"execution.started","detail":{"engine":"codex"}}),
    );
    assert_eq!(board()[0]["execution_id"], "exec_new");
}

#[test]
fn sweep_cancels_invalid_work_once_and_preserves_the_admission_window() {
    let (store, _schema, mut client) = rj_fixture("rj_queue_end");
    let mission = store.mission_add("done", &json!([]), "human").unwrap();
    seed_task(&mut client, 42, mission, "ephemeral", "a", "s", "reported");
    client
        .execute(
            "update mission_missions set state = 'done' where id = $1",
            &[&mission],
        )
        .unwrap();
    for (id, task, parent) in [
        ("queue-task", Some(42), Some(mission)),
        ("queue-mission", None, Some(mission)),
        ("queue-window", None, None),
        ("queue-expired", None, None),
    ] {
        let mut job = agent_job(id, None);
        (job.task_id, job.mission_id) = (task, parent);
        store.remote_job_enqueue(&job).unwrap();
        set_deadline_offset(&mut client, id, 1);
    }
    set_deadline_offset(&mut client, "queue-expired", 60_001);
    let blockers = store.queue_admission_blockers().unwrap();
    assert_eq!(
        (blockers.len(), &blockers[0]["job_id"]),
        (1, &json!("queue-window"))
    );
    assert_eq!(
        (
            store.node_sweep().unwrap().cancelled,
            store.node_sweep().unwrap().cancelled
        ),
        (3, 0)
    );
    assert_state(&store, "queue-window", RemoteJobState::Queued);
    for (id, reason) in [
        ("queue-task", "task_terminal"),
        ("queue-mission", "mission_terminal"),
        ("queue-expired", "queue_deadline_expired"),
    ] {
        assert_state(&store, id, RemoteJobState::Cancelled);
        let got: String = client
            .query_one("select result ->> 'cancelled_reason' from spawn_remote_jobs where job_id = $1 and finished_at_ms is not null", &[&id])
            .unwrap()
            .get(0);
        assert_eq!(got, reason);
    }
    assert_eq!(node_records(&mut client)["remote_job.cancelled"], 3);

    set_deadline_offset(&mut client, "queue-window", 60_001);
    assert!(store.queue_admission_blockers().unwrap().is_empty());
    assert_eq!(
        (
            store.node_sweep().unwrap().cancelled,
            store.node_sweep().unwrap().cancelled
        ),
        (1, 0)
    );
    assert_eq!(node_records(&mut client)["remote_job.cancelled"], 4);
    assert!(store.queue_admission_blockers().unwrap().is_empty());

    // Gate & gate_shadow jobs survive sweep on reported/landed tasks.
    client
        .execute(
            "update mission_missions set gate = '/repo/gate' where id = $1",
            &[&mission],
        )
        .unwrap();
    let mut gate = gate_job("gate-reported-001");
    gate.task_id = Some(42);
    store.remote_job_enqueue(&gate).unwrap();
    set_deadline_offset(&mut client, "gate-reported-001", 60_001);
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_state(&store, "gate-reported-001", RemoteJobState::Queued);

    client
        .execute(
            "update mission_tasks set state = 'landed' where id = 42",
            &[],
        )
        .unwrap();
    let mut shadow = gate_job("gate-shadow-001");
    (shadow.kind, shadow.task_id) = (RemoteJobKind::GateShadow, Some(42));
    store.remote_job_enqueue(&shadow).unwrap();
    assert_eq!(store.node_sweep().unwrap().cancelled, 0);
    assert_state(&store, "gate-shadow-001", RemoteJobState::Queued);
}

fn assert_fenced_result(store: &PostgresStore, node: &str, job_id: &str) {
    assert_eq!(
        store
            .node_gw_result_preflight(node, job_id, 1, &"d".repeat(64))
            .unwrap(),
        ResultPreflight::Fenced
    );
    assert!(!gw_result(store, node, job_id, 1, &result(0, 'd')));
}

fn assert_stale_remote_fencing(store: &PostgresStore, node: &str, job_id: &str) {
    assert_fenced_result(store, node, job_id);
    let mut stale_boot_res = result(0, 'd');
    stale_boot_res["boot_id"] = json!(boot(1));
    assert!(!gw_result(store, node, job_id, 3, &stale_boot_res));
    let cas_err = |b: &str, ep: i64| {
        store
            .node_gw_cas_auth(node, b, job_id, ep, false, |_| true)
            .unwrap()
            .answer["error"]
            .clone()
    };
    assert_eq!(
        (cas_err(&boot(1), 3), cas_err(&boot(2), 1)),
        (json!("stale_boot"), json!("lease_fenced"))
    );
}

fn assert_local_live(store: &PostgresStore, exec_id: &str) {
    let r = &store.fleet_board().unwrap()[0];
    assert_eq!(
        (&r["live"], &r["watched"], &r["execution_id"]),
        (&json!(true), &json!(true), &json!(exec_id))
    );
    assert_eq!(
        (&r["authority"]["driver"], &r["authority"]["node_id"]),
        (&json!("herdr_local"), &json!("orb"))
    );
}

#[test]
fn cross_driver_local_remote_local_transitions_and_stale_fencing() {
    let (store, _schema, mut client) = rj_fixture("rj_xdriver");
    let node = enroll_with(&store, "n252", 62, &agent_spec("n252"));
    let mission = store.mission_add("langlogic", &json!([]), "human").unwrap();
    let (ag, ss) = ("agent_resident_langlogic", "session_resident_langlogic");
    seed_task(&mut client, 77, mission, "resident", ag, ss, "delivered");

    append_trusted(
        &mut client,
        ag,
        ss,
        Some("exec_local_1"),
        "bridge",
        "l1",
        &json!({"name":"execution.started","detail":{"engine":"codex"}}),
    );
    let (_lock, _) = store.recover_worker("orb").unwrap();
    store
        .record_engine_check("orb", &[ExecutionId::new("exec_local_1").unwrap()])
        .unwrap();
    assert_local_live(&store, "exec_local_1");

    append_trusted(
        &mut client,
        ag,
        ss,
        Some("exec_local_1"),
        "bridge",
        "l2",
        &json!({"name":"execution.ended","detail":{"cause":"stopped"}}),
    );
    let mut job = agent_job("agent-langlogic-77", None);
    (job.task_id, job.mission_id) = (Some(77), Some(mission));
    store.remote_job_enqueue(&job).unwrap();
    assert_eq!(
        idle_grants(&store, &node, 1),
        [("agent-langlogic-77".into(), 1)]
    );
    assert_board_live(
        &store.fleet_board().unwrap()[0],
        "exec_agent-langlogic-77",
        &json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(1),"lease_epoch":1}),
    );
    assert_eq!(store.fleet_health().unwrap()["live"], 1);

    let restart_ans = beat_once(
        &store,
        &node,
        &boot(2),
        1,
        &agent_beat("idle", 8, 1_000_000, &[]),
    );
    assert_eq!(grants(&restart_ans), [("agent-langlogic-77".into(), 3)]);
    assert_eq!(
        store.fleet_board().unwrap()[0]["authority"],
        json!({"driver":"remote_sandbox","node_id":node,"boot_id":boot(2),"lease_epoch":3})
    );
    assert_stale_remote_fencing(&store, &node, "agent-langlogic-77");

    complete(&store, &node, "agent-langlogic-77", 3);
    append_trusted(
        &mut client,
        ag,
        ss,
        Some("exec_local_2"),
        "bridge",
        "l3",
        &json!({"name":"execution.started","detail":{"engine":"claude"}}),
    );
    store
        .record_engine_check("orb", &[ExecutionId::new("exec_local_2").unwrap()])
        .unwrap();
    assert_local_live(&store, "exec_local_2");
}

#[test]
fn reboot_surviving_result_pending_completes_after_new_boot_id() {
    let (store, _schema, _client) = rj_fixture("rj_reboot_pending");
    let node = enroll(&store, "n252", 63, &json!({}));
    store
        .remote_job_enqueue(&gate_job("job-reboot-pend"))
        .unwrap();
    assert_eq!(
        idle_grants(&store, &node, 1),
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
    assert_state(&store, "job-reboot-pend", RemoteJobState::ResultPending);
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
        ResultPreflight::Accept
    );
    assert!(gw_result(&store, &node, "job-reboot-pend", 1, &res));
    assert_state(&store, "job-reboot-pend", RemoteJobState::Completed);
}

#[test]
fn remote_placement_revise_without_prior_remote_job_is_eligible_for_redispatch() {
    let (store, _schema, mut client) = rj_fixture("rj_revise_remote_placement");
    let mission = store
        .mission_add(
            "remote placement revise test",
            &json!(["https://example.invalid/repo.git"]),
            "human",
        )
        .unwrap();
    client
        .execute(
            "update mission_missions set objectives = '{\"placement\":\"remote\"}'::jsonb where id = $1",
            &[&mission],
        )
        .unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "w_910", "fix conflict", "default")
        .unwrap();
    client
        .execute(
            "update mission_tasks set state = 'revise', revisions = 1, placement = 'remote', engine = 'claude', model_label = 'claude-sonnet' where id = $1",
            &[&task],
        )
        .unwrap();
    let facts = store.task_remote_facts(task).unwrap().expect("task facts");
    assert_eq!(facts["placement"], json!("remote"));
    assert!(facts["remote_job"].is_null());

    let waiting = store.remote_agent_revisions_waiting().unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].task_id, task);
    assert_eq!(waiting[0].engine.as_deref(), Some("claude"));
    assert_eq!(waiting[0].model.as_deref(), Some("claude-sonnet"));
}

#[test]
fn structured_grant_negotiates_only_with_the_actual_holder() {
    for enabled in [false, true] {
        let (store, _schema, mut client) = rj_fixture("structured_grant");
        let mut spec = agent_spec("node");
        if enabled {
            spec["versions"]["structured-driver"] = json!("1");
        }
        let node = enroll_with(&store, "node", 61, &spec);
        let mission = store.mission_add("work", &json!([]), "human").unwrap();
        seed_task(
            &mut client,
            42,
            mission,
            "ephemeral",
            "agent_worker_p",
            "session_worker_p",
            "delivered",
        );
        let mut job = agent_job("agent-structured", None);
        job.spec["inputs"]["initial_prompt"] = json!("work");
        store.remote_job_enqueue(&job).unwrap();
        let answer = beat_once(
            &store,
            &node,
            &boot(1),
            1,
            &agent_beat("idle", 8, 1_000_000, &[]),
        );
        let inputs = &answer["grants"][0]["spec"]["inputs"];
        assert_eq!(inputs["engine"], "claude");
        if enabled {
            assert_eq!(inputs["structured_driver"], true);
            assert_eq!(inputs["driver_kind"], "claude_stream");
            assert_eq!(inputs["session_id"], "session_worker_p");
        } else {
            assert_eq!(inputs, &job.spec["inputs"]);
        }
    }
}

#[test]
fn fleet_board_suppresses_stale_resident_attention_and_unknown_but_keeps_remote_blocked() {
    let (store, _schema, mut client) = rj_fixture("rj_resident_attn");
    let obs = |st: &str| json!({"name":"observation.recorded","detail":{"observation":{"state":st,"attention":true,"judge":"rules"}}});
    // 1. Live idle resident with stale observation.attention = true -> attention = false.
    let (ops_ag, ops_ss) = ("agent_resident_ops", "session_resident_ops");
    append_trusted(
        &mut client,
        ops_ag,
        ops_ss,
        Some("exec_ops_1"),
        "bridge",
        "ops-1",
        &json!({"name":"execution.started","detail":{"engine":"claude"}}),
    );
    append_trusted(
        &mut client,
        ops_ag,
        ops_ss,
        Some("exec_ops_1"),
        "claude",
        "ops-2",
        &json!({"name":"turn.stopped","detail":{}}),
    );
    append_trusted(
        &mut client,
        ops_ag,
        ops_ss,
        None,
        "observer",
        "ops-3",
        &obs("WAITING"),
    );

    // 2. Non-live resident with stale UNKNOWN + observation.attention = true -> WAITING & attention = false.
    let (rsi_ag, rsi_ss) = ("agent_resident_rsi", "session_resident_rsi");
    append_trusted(
        &mut client,
        rsi_ag,
        rsi_ss,
        Some("exec_rsi_1"),
        "bridge",
        "rsi-1",
        &json!({"name":"execution.started","detail":{"engine":"claude"}}),
    );
    append_trusted(
        &mut client,
        rsi_ag,
        rsi_ss,
        Some("exec_rsi_1"),
        "bridge",
        "rsi-2",
        &json!({"name":"execution.ended","detail":{"cause":"lost"}}),
    );
    append_trusted(
        &mut client,
        rsi_ag,
        rsi_ss,
        None,
        "observer",
        "rsi-3",
        &obs("UNKNOWN"),
    );

    // 3. Remote BLOCKED resident -> STILL projects attention = true.
    let node = enroll_with(&store, "n252", 71, &agent_spec("n252"));
    let mission = store.mission_add("res_attn", &json!([]), "human").unwrap();
    seed_task(
        &mut client,
        88,
        mission,
        "resident",
        "agent_resident_remote",
        "session_resident_remote",
        "delivered",
    );
    let mut job = agent_job("agent-res-blocked", None);
    job.task_id = Some(88);
    store.remote_job_enqueue(&job).unwrap();
    assert_eq!(
        idle_grants(&store, &node, 1),
        [("agent-res-blocked".into(), 1)]
    );
    client
        .batch_execute("update spawn_remote_jobs set runtime_phase = 'blocked', runtime_detail = 'approve?' where job_id = 'agent-res-blocked'")
        .unwrap();

    let board = store.fleet_board().unwrap();
    let rows = board.as_array().unwrap();
    let find = |aid: &str| rows.iter().find(|r| r["agent_id"] == aid).unwrap();
    let (ops, rsi, remote) = (find(ops_ag), find(rsi_ag), find("agent_resident_remote"));
    assert_eq!(
        (&ops["live"], &ops["state"], &ops["attention"]),
        (&json!(true), &json!("WAITING"), &json!(false))
    );
    assert!(ops["attention_since_ms"].is_null());
    assert_eq!(
        (&rsi["live"], &rsi["state"], &rsi["attention"]),
        (&json!(false), &json!("WAITING"), &json!(false))
    );
    assert!(rsi["attention_since_ms"].is_null());
    assert_eq!(
        (&remote["state"], &remote["attention"]),
        (&json!("BLOCKED"), &json!(true))
    );
}

fn node_counters(client: &mut Client, name: &str) -> (i32, i32, bool) {
    client
        .query_one(
            "select host_fault_strikes, gate_fault_strikes, degraded from spawn_node_state where name = $1",
            &[&name],
        )
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .unwrap()
}

fn mark_completed_on(client: &mut Client, job: &str, node_id: &str) {
    client
        .execute(
            "update spawn_remote_jobs set state = 'completed', node_id = $1, lease_epoch = 1 \
             where job_id = $2",
            &[&node_id, &job],
        )
        .unwrap();
}

#[test]
fn gate_strikes_survive_interleaved_successful_agent_jobs() {
    let (store, _schema, mut client) = rj_fixture("rj_gate_strike_split");
    let name = "split-n1";
    let node = enroll_with(&store, name, 21, &agent_spec(name));

    // Three gate faults interleaved with successful agent jobs (which call spawn_remote_job_valid).
    for i in 1..=3u8 {
        let gate_id = format!("gate-split-{i:02}");
        let agent_id = format!("agent-split-{i:02}");
        store.remote_job_enqueue(&gate_job(&gate_id)).unwrap();
        let mut aj = agent_job(&agent_id, None);
        aj.task_id = None;
        store.remote_job_enqueue(&aj).unwrap();

        mark_completed_on(&mut client, &gate_id, &node);
        let out = store
            .remote_job_fault(
                &gate_id,
                1,
                "forbidden_path_readable",
                true,
                FaultNext::Queued,
            )
            .unwrap();
        assert!(
            matches!(
                out,
                FaultOutcome::Applied {
                    next: FaultNext::Queued,
                    poison: false,
                    strike: Some(s)
                } if s.strikes() == i32::from(i)
            ),
            "gate fault {i}: {out:?}"
        );

        mark_completed_on(&mut client, &agent_id, &node);
        assert!(store.remote_job_valid(&agent_id, 1).unwrap());

        // A successful agent job resets only host strikes; the gate streak survives every interleave.
        assert_eq!(node_counters(&mut client, name), (0, i32::from(i), i >= 3));
    }

    // The combined projection keeps the legacy host_fault_strikes key meaningful for API consumers.
    assert_eq!(store.node_v1(name).unwrap().unwrap().host_fault_strikes, 3);

    // A host (agent) fault increments only host strikes; a gate valid clears only gate strikes.
    let mut host_job = agent_job("agent-host-strike-01", None);
    host_job.task_id = None;
    store.remote_job_enqueue(&host_job).unwrap();
    mark_completed_on(&mut client, "agent-host-strike-01", &node);
    let out = store
        .remote_job_fault(
            "agent-host-strike-01",
            1,
            "exit_125",
            true,
            FaultNext::Queued,
        )
        .unwrap();
    // The sole node is excluded and no peer admits the agent job -> immediate dead_letter (Fix 2),
    // but the host strike is still recorded before the requeue decision.
    assert!(matches!(
        out,
        FaultOutcome::Applied {
            next: FaultNext::DeadLetter,
            poison: false,
            strike: Some(s)
        } if s.strikes() == 1
    ));
    assert_eq!(node_counters(&mut client, name), (1, 3, true));

    store
        .remote_job_enqueue(&gate_job("gate-valid-clear-01"))
        .unwrap();
    mark_completed_on(&mut client, "gate-valid-clear-01", &node);
    assert!(store.remote_job_valid("gate-valid-clear-01", 1).unwrap());
    assert_eq!(node_counters(&mut client, name), (1, 0, true));

    let mut agent_clear = agent_job("agent-valid-clear-01", None);
    agent_clear.task_id = None;
    store.remote_job_enqueue(&agent_clear).unwrap();
    mark_completed_on(&mut client, "agent-valid-clear-01", &node);
    assert!(store.remote_job_valid("agent-valid-clear-01", 1).unwrap());
    assert_eq!(node_counters(&mut client, name), (0, 0, true));
}

#[test]
fn single_node_agent_fault_without_another_admitter_dead_letters() {
    let (store, _schema, mut client) = rj_fixture("rj_single_agent_exhaust");
    let node = enroll_with(&store, "only-agent", 31, &agent_spec("only-agent"));

    let mut job = agent_job("agent-solo-dead-01", None);
    job.task_id = None;
    store.remote_job_enqueue(&job).unwrap();
    mark_completed_on(&mut client, "agent-solo-dead-01", &node);
    let out = store
        .remote_job_fault(
            "agent-solo-dead-01",
            1,
            "exit_125",
            false,
            FaultNext::Queued,
        )
        .unwrap();
    assert_eq!(
        out,
        FaultOutcome::Applied {
            next: FaultNext::DeadLetter,
            poison: false,
            strike: None,
        }
    );
    assert_state(&store, "agent-solo-dead-01", RemoteJobState::DeadLetter);
}

#[test]
fn agent_fault_requeues_when_another_node_admits() {
    let (store, _schema, mut client) = rj_fixture("rj_agent_peer_admits");
    let first = enroll_with(&store, "pair-a", 41, &agent_spec("pair-a"));
    enroll_with(&store, "pair-b", 42, &agent_spec("pair-b"));

    let mut job = agent_job("agent-pair-requeue-01", None);
    job.task_id = None;
    store.remote_job_enqueue(&job).unwrap();
    mark_completed_on(&mut client, "agent-pair-requeue-01", &first);
    let out = store
        .remote_job_fault(
            "agent-pair-requeue-01",
            1,
            "exit_125",
            false,
            FaultNext::Queued,
        )
        .unwrap();
    assert_eq!(
        out,
        FaultOutcome::Applied {
            next: FaultNext::Queued,
            poison: false,
            strike: None,
        }
    );
    assert_state(&store, "agent-pair-requeue-01", RemoteJobState::Queued);
}

fn lease_job_on_node(client: &mut Client, job_id: &str, node_id: &str, epoch: i64) {
    client
        .execute(
            "update spawn_remote_jobs set state = 'leased', node_id = $2, boot_id = $3, \
             lease_epoch = $4, lease_expires_ms = spawn_now_ms() + 60000, \
             leased_at_ms = spawn_now_ms(), grant_seq = 1 \
             where job_id = $1",
            &[&job_id, &node_id, &boot(1), &epoch],
        )
        .unwrap();
}

fn job_cols(
    client: &mut Client,
    job_id: &str,
) -> (String, i64, Option<String>, Option<i64>, Option<String>) {
    client
        .query_one(
            "select state, lease_epoch, node_id, lease_expires_ms, result ->> 'cancelled_reason' \
             from spawn_remote_jobs where job_id = $1",
            &[&job_id],
        )
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .unwrap()
}

#[test]
fn cancelling_task_fences_leased_agent_job_and_heartbeat_reports_not_held() {
    let (store, _schema, mut client) = rj_fixture("rj_task_cancel_fence");
    let node = enroll_with(&store, "n-fence", 71, &agent_spec("n-fence"));
    let mission = store
        .mission_add("cancel-fence", &json!([]), "human")
        .unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "agent-fence", "work", "default")
        .unwrap();
    store.task_delivered(task, 1).unwrap();

    let job_id = "cancel-fence-job";
    let mut job = agent_job(job_id, None);
    job.task_id = Some(task);
    job.mission_id = Some(mission);
    store.remote_job_enqueue(&job).unwrap();

    let granted = beat_once(
        &store,
        &node,
        &boot(1),
        1,
        &agent_beat("idle", 8, 1_000_000, &[]),
    );
    assert_eq!(grants(&granted), vec![(job_id.to_string(), 1)]);
    assert_state(&store, job_id, RemoteJobState::Leased);

    // The task is cancelled through the real owner API: the live write hook fences the job.
    store.task_cancel(task).unwrap();
    let (state, epoch, node_id, expires, reason) = job_cols(&mut client, job_id);
    assert_eq!(state, "cancelled");
    assert_eq!(epoch, 2, "lease_epoch bumped once to fence the holder");
    assert!(node_id.is_none(), "node binding released");
    assert!(expires.is_none(), "lease expiry cleared");
    assert_eq!(reason.as_deref(), Some("task_terminal"));

    // The node's very next heartbeat still reports the old epoch; the ledger says not held.
    let hb = beat_once(
        &store,
        &node,
        &boot(1),
        2,
        &agent_beat("idle", 8, 1_000_000, &[(job_id.to_string(), 1)]),
    );
    let fenced = hb["fenced"].as_array().expect("fenced array");
    assert_eq!(fenced.len(), 1, "exactly one fence entry: {hb}");
    assert_eq!(fenced[0]["job_id"], job_id);
    assert_eq!(fenced[0]["reason"], "not_held");

    // The cancelled lease was not renewed by the heartbeat.
    let (_, _, _, expires_after, _) = job_cols(&mut client, job_id);
    assert!(expires_after.is_none(), "cancelled job must not be renewed");
}

#[test]
fn terminal_cancel_respects_remote_return_lock() {
    let (store, _schema, mut client) = rj_fixture("rj_cancel_lock");
    let mission = store
        .mission_add("cancel-lock", &json!([]), "human")
        .unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "agent-lock", "work", "default")
        .unwrap();
    store.task_delivered(task, 1).unwrap();
    let job_id = "cancel-lock-job";
    let mut job = agent_job(job_id, None);
    job.task_id = Some(task);
    job.mission_id = Some(mission);
    store.remote_job_enqueue(&job).unwrap();
    lease_job_on_node(&mut client, job_id, "n-lock", 1);

    // A completed remote return is publishing: cancellation is refused and the job survives.
    client
        .execute(
            "insert into spawn_remote_return_locks \
             (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id, fence_token, deadline_ms) \
             values ($1, $2, 1, 'head', spawn_now_ms(), 'writer', 'tok', spawn_now_ms() + 60000)",
            &[&task, &job_id],
        )
        .unwrap();
    assert!(
        store.task_cancel(task).is_err(),
        "cancel must wait for the return lock"
    );
    let (state, epoch, _, _, reason) = job_cols(&mut client, job_id);
    assert_eq!(state, "leased");
    assert_eq!(epoch, 1);
    assert!(reason.is_none());

    // The low-level live record hook also honours the lock (a terminal record written
    // directly must not fence the job while its return is publishing).
    client
        .query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "task.cancelled", "id": task, "by": "test"})],
        )
        .unwrap();
    let (state, epoch, _, _, _) = job_cols(&mut client, job_id);
    assert_eq!(state, "leased", "hook skips a locked task's job");
    assert_eq!(epoch, 1);
}

fn seed_terminal_sweep_jobs(
    store: &PostgresStore,
    client: &mut Client,
) -> (i64, String, String, String) {
    let node = "n-sweep-active";
    let mission = store
        .mission_add("sweep-active", &json!([]), "human")
        .unwrap();

    // Task terminal (state set directly to bypass the live hook so the sweep owns it).
    let t_task = store
        .task_assign(mission, "ephemeral", "a-task", "work", "default")
        .unwrap();
    store.task_delivered(t_task, 1).unwrap();
    let j_task = "sweep-task-terminal";
    let mut jt = agent_job(j_task, None);
    jt.task_id = Some(t_task);
    jt.mission_id = Some(mission);
    store.remote_job_enqueue(&jt).unwrap();
    lease_job_on_node(client, j_task, node, 1);
    client
        .execute(
            "update mission_tasks set state = 'cancelled' where id = $1",
            &[&t_task],
        )
        .unwrap();

    // Mission terminal while its task is still delivered.
    let t_mission = store
        .task_assign(mission, "ephemeral", "a-mission", "work", "default")
        .unwrap();
    store.task_delivered(t_mission, 1).unwrap();
    let j_mission = "sweep-mission-terminal";
    let mut jm = agent_job(j_mission, None);
    jm.task_id = Some(t_mission);
    jm.mission_id = Some(mission);
    store.remote_job_enqueue(&jm).unwrap();
    lease_job_on_node(client, j_mission, node, 1);

    // A locked job is never swept.
    let t_lock = store
        .task_assign(mission, "ephemeral", "a-lock", "work", "default")
        .unwrap();
    store.task_delivered(t_lock, 1).unwrap();
    let j_lock = "sweep-return-lock";
    let mut jl = agent_job(j_lock, None);
    jl.task_id = Some(t_lock);
    jl.mission_id = Some(mission);
    store.remote_job_enqueue(&jl).unwrap();
    lease_job_on_node(client, j_lock, node, 1);
    client
        .execute(
            "update mission_tasks set state = 'cancelled' where id = $1",
            &[&t_lock],
        )
        .unwrap();
    client
        .execute(
            "insert into spawn_remote_return_locks \
             (task_id, job_id, lease_epoch, head, reserved_at_ms, writer_id, fence_token, deadline_ms) \
             values ($1, $2, 1, 'h', spawn_now_ms(), 'w', 't', spawn_now_ms() + 60000)",
            &[&t_lock, &j_lock],
        )
        .unwrap();

    // Close the mission only after every task is assigned, so the mission-terminal job
    // is evaluated against a done mission while the locked job keeps its protection.
    client
        .execute(
            "update mission_missions set state = 'done' where id = $1",
            &[&mission],
        )
        .unwrap();
    (
        mission,
        j_task.to_string(),
        j_mission.to_string(),
        j_lock.to_string(),
    )
}

fn assert_lease_fenced_events_emitted(client: &mut Client) {
    let facts: i64 = client
        .query_one(
            "select count(*) from spawn_events \
             where event_name = 'node.recorded' \
               and kind #>> '{detail,record,type}' = 'remote_job.lease_fenced' \
               and kind #>> '{detail,record,next}' = 'cancelled'",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(facts >= 2, "lease_fenced facts emitted: {facts}");
    let reasons: Vec<String> = client
        .query(
            "select distinct kind #>> '{detail,record,reason}' from spawn_events \
             where event_name = 'node.recorded' \
               and kind #>> '{detail,record,type}' = 'remote_job.lease_fenced' \
               and kind #>> '{detail,record,next}' = 'cancelled'",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert!(reasons.contains(&"task_terminal".to_string()));
    assert!(reasons.contains(&"mission_terminal".to_string()));
}

#[test]
fn sweep_fences_active_agent_jobs_of_terminal_task_or_mission() {
    let (store, _schema, mut client) = rj_fixture("rj_sweep_active_terminal");
    let (_mission, j_task, j_mission, j_lock) = seed_terminal_sweep_jobs(&store, &mut client);

    let out = store.node_sweep().unwrap();
    assert!(
        out.cancelled >= 2,
        "two active terminal jobs cancelled: {out:?}"
    );

    let (s1, e1, n1, ex1, r1) = job_cols(&mut client, &j_task);
    assert_eq!(s1, "cancelled");
    assert_eq!(e1, 2);
    assert!(n1.is_none() && ex1.is_none());
    assert_eq!(r1.as_deref(), Some("task_terminal"));

    let (s2, e2, _, _, r2) = job_cols(&mut client, &j_mission);
    assert_eq!(s2, "cancelled");
    assert_eq!(e2, 2);
    assert_eq!(r2.as_deref(), Some("mission_terminal"));

    let (s3, e3, _, _, _) = job_cols(&mut client, &j_lock);
    assert_eq!(s3, "leased", "return-locked job survives the sweep");
    assert_eq!(e3, 1);

    assert_lease_fenced_events_emitted(&mut client);

    // Idempotent: a second sweep cancels none of these again.
    let again = store.node_sweep().unwrap();
    assert_eq!(again.cancelled, 0, "no double cancellation: {again:?}");
}

#[test]
fn control_refold_does_not_fence_active_remote_jobs() {
    let (store, _schema, mut client) = rj_fixture("rj_refold_safe");
    let mission = store.mission_add("refold", &json!([]), "human").unwrap();
    let task = store
        .task_assign(mission, "ephemeral", "agent-refold", "work", "default")
        .unwrap();
    store.task_delivered(task, 1).unwrap();
    let job_id = "refold-lease-job";
    let mut job = agent_job(job_id, None);
    job.task_id = Some(task);
    job.mission_id = Some(mission);
    store.remote_job_enqueue(&job).unwrap();
    lease_job_on_node(&mut client, job_id, "n-refold", 1);

    // Rebuild the control projection from the log. The runtime job table is not a control
    // projection and the live-record fence hook must not run during replay.
    client
        .batch_execute("select spawn_control_refold()")
        .unwrap();
    let (state, epoch, node_id, _, reason) = job_cols(&mut client, job_id);
    assert_eq!(state, "leased", "refold must not cancel runtime jobs");
    assert_eq!(epoch, 1);
    assert_eq!(node_id.as_deref(), Some("n-refold"));
    assert!(reason.is_none());
}

#[test]
fn gate_strikes_defer_to_healthier_peer_and_skip_unplaceable_peer() {
    let (store, _schema, mut client) = rj_fixture("rj_gate_health_defer");
    let big = enroll_with(&store, "big-faulty", 31, &agent_spec("big-faulty"));
    let mut small_spec = agent_spec("small-healthy");
    small_spec["capacities_total"]["gate_sandbox"] = json!(4);
    small_spec["tmpfs_budget_mb"] = json!(65_536);
    let small = enroll_with(&store, "small-healthy", 32, &small_spec);

    let b1 = boot(1);
    let big_body = beat(&[], &[], 12, 1_048_576);
    let small_body = beat(&[], &[], 4, 65_536);
    assert!(grants(&beat_once(&store, &big, &b1, 1, &big_body)).is_empty());
    assert!(grants(&beat_once(&store, &small, &b1, 1, &small_body)).is_empty());

    // Give big-faulty 1 gate strike (still not degraded) and close out the prior job.
    store
        .remote_job_enqueue(&gate_job("gate-strike-01"))
        .unwrap();
    mark_completed_on(&mut client, "gate-strike-01", &big);
    let _ = store
        .remote_job_fault(
            "gate-strike-01",
            1,
            "cannot_judge",
            true,
            FaultNext::FallbackLocal,
        )
        .unwrap();
    assert_eq!(node_counters(&mut client, "big-faulty"), (0, 1, false));

    // Fresh gate: big-faulty has 16x more tmpfs, yet defers because small-healthy has 0 strikes.
    let mut j1 = gate_job("gate-health-defer");
    j1.cost.insert("tmpfs_mb".into(), 8_192);
    store.remote_job_enqueue(&j1).unwrap();
    assert!(
        grants(&beat_once(&store, &big, &b1, 2, &big_body)).is_empty(),
        "1-strike node must defer fresh gate to 0-strike peer"
    );
    let g_small = grants(&beat_once(&store, &small, &b1, 2, &small_body));
    assert_eq!(g_small, vec![("gate-health-defer".to_string(), 1)]);

    // Edge case: when small-healthy cannot place the job (0 free slots -> o_rank IS NULL),
    // big-faulty must not defer to an unplaceable peer.
    let small_full = beat(&[("gate-health-defer".to_string(), 1)], &[], 0, 65_536);
    let _ = beat_once(&store, &small, &b1, 3, &small_full);
    let mut j2 = gate_job("gate-health-fallback");
    j2.cost.insert("tmpfs_mb".into(), 8_192);
    store.remote_job_enqueue(&j2).unwrap();
    let g_big = grants(&beat_once(&store, &big, &b1, 3, &big_body));
    assert_eq!(g_big, vec![("gate-health-fallback".to_string(), 1)]);
}

#[test]
fn recent_gate_tmpfs_samples_marks_l0_to_l1_spill_as_overflowed() {
    let (store, _schema, mut client) = rj_fixture("gate_tmpfs_spill_samples");
    let node = enroll_with(&store, "n-l0-l1", 41, &agent_spec("n-l0-l1"));

    let mk = |id: &str| {
        let mut j = gate_job(id);
        j.spec = json!({"timeout_s": 600, "inputs": {"repo": "oge"}});
        j.cost.insert("tmpfs_mb".into(), 8_192);
        j
    };

    // 1) Normal L0 run reporting tmpfs_peak_mb.
    store.remote_job_enqueue(&mk("gate-peak-01")).unwrap();
    mark_completed_on(&mut client, "gate-peak-01", &node);
    client
        .execute(
            "update spawn_remote_jobs set result = $1, finished_at_ms = spawn_now_ms() - 3_000 where job_id = 'gate-peak-01'",
            &[&json!({"tmpfs_peak_mb": 2_023})],
        )
        .unwrap();

    // 2) L0 tmpfs_budget_exceeded spill -> cost rewritten to scratch_mb & result cleared,
    //    then Attempt 2 succeeds cleanly on L1 with no wrapper_error and no tmpfs_peak_mb.
    store.remote_job_enqueue(&mk("gate-spill-02")).unwrap();
    mark_completed_on(&mut client, "gate-spill-02", &node);
    let _ = store
        .remote_job_fault(
            "gate-spill-02",
            1,
            "tmpfs_budget_exceeded",
            false,
            FaultNext::Queued,
        )
        .unwrap();
    mark_completed_on(&mut client, "gate-spill-02", &node);
    client
        .execute(
            "update spawn_remote_jobs set result = $1, finished_at_ms = spawn_now_ms() - 2_000 where job_id = 'gate-spill-02'",
            &[&json!({"exit_code": 0})],
        )
        .unwrap();

    // 3) Unspilled direct tmpfs_budget_exceeded (e.g. fallback_local).
    store.remote_job_enqueue(&mk("gate-direct-03")).unwrap();
    mark_completed_on(&mut client, "gate-direct-03", &node);
    let _ = store
        .remote_job_fault(
            "gate-direct-03",
            1,
            "tmpfs_budget_exceeded",
            false,
            FaultNext::FallbackLocal,
        )
        .unwrap();
    client
        .execute(
            "update spawn_remote_jobs set result = $1, finished_at_ms = spawn_now_ms() - 1_000 where job_id = 'gate-direct-03'",
            &[&json!({"wrapper_error": "tmpfs_budget_exceeded"})],
        )
        .unwrap();

    let samples = store.recent_gate_tmpfs_samples("oge", 10).unwrap();
    assert_eq!(samples.len(), 3);
    // Ordered newest first: direct overflow, spilled L1 completion, normal L0 peak.
    assert_eq!(
        (
            samples[0].peak_mb,
            samples[0].requested_mb,
            samples[0].overflowed
        ),
        (None, 8_192, true)
    );
    assert_eq!(
        (
            samples[1].peak_mb,
            samples[1].requested_mb,
            samples[1].overflowed
        ),
        (None, 8_192, true)
    );
    assert_eq!(
        (
            samples[2].peak_mb,
            samples[2].requested_mb,
            samples[2].overflowed
        ),
        (Some(2_023), 8_192, false)
    );
}

#[test]
fn gate_cap_mb_prevents_silent_l0_truncation_and_degradation_summary_counts() {
    let (store, _schema, mut client) = rj_fixture("gate_cap_and_degradation");
    let mut capped_spec = agent_spec("n-capped");
    capped_spec["tmpfs_budget_mb"] = json!(32_768);
    capped_spec["gate_cap_mb"] = json!(8_192);
    capped_spec["l0_headroom_mb"] = json!(4_096);
    let capped = enroll_with(&store, "n-capped", 51, &capped_spec);

    let mut roomy_spec = agent_spec("n-roomy");
    roomy_spec["tmpfs_budget_mb"] = json!(131_072);
    roomy_spec["gate_cap_mb"] = json!(126_976);
    roomy_spec["l0_headroom_mb"] = json!(6_144);
    let roomy = enroll_with(&store, "n-roomy", 52, &roomy_spec);

    let b1 = boot(1);
    let capped_beat = beat(&[], &[], 4, 32_768);
    let roomy_beat = beat(&[], &[], 4, 131_072);
    assert!(grants(&beat_once(&store, &capped, &b1, 1, &capped_beat)).is_empty());
    assert!(grants(&beat_once(&store, &roomy, &b1, 1, &roomy_beat)).is_empty());

    // Fleet headroom reads max advertised l0_headroom_mb across active gate nodes.
    assert_eq!(store.active_gate_l0_headroom_mb().unwrap(), 6_144);

    // Gate requesting tmpfs_mb=16384 -> usable=12288 > n-capped.gate_cap_mb (8192):
    // n-capped (no L1) must refuse placement instead of silently truncating to 8192.
    let mut big_gate = gate_job("gate-cap-check-01");
    big_gate.spec = json!({"timeout_s": 600, "inputs": {"repo": "oge"}});
    big_gate.cost.insert("tmpfs_mb".into(), 16_384);
    store.remote_job_enqueue(&big_gate).unwrap();
    assert!(
        grants(&beat_once(&store, &capped, &b1, 2, &capped_beat)).is_empty(),
        "node whose gate_cap_mb < usable tmpfs must not claim L0 gate"
    );
    let g_roomy = grants(&beat_once(&store, &roomy, &b1, 2, &roomy_beat));
    assert_eq!(g_roomy, vec![("gate-cap-check-01".to_string(), 1)]);

    // Degradation summary aggregates spilled (scratch_mb) and fallback_local per repo.
    for id in ["gate-sp-1", "gate-sp-2"] {
        let mut j = gate_job(id);
        j.spec = json!({"timeout_s": 600, "inputs": {"repo": "oge"}});
        j.cost.insert("tmpfs_mb".into(), 8_192);
        store.remote_job_enqueue(&j).unwrap();
        mark_completed_on(&mut client, id, &roomy);
        let _ = store
            .remote_job_fault(id, 1, "tmpfs_budget_exceeded", false, FaultNext::Queued)
            .unwrap();
        mark_completed_on(&mut client, id, &roomy);
        client
            .execute(
                "update spawn_remote_jobs set result = $1, finished_at_ms = spawn_now_ms() - 1_000 where job_id = $2",
                &[&json!({"exit_code": 0, "tmpfs_peak_mb": 10_500}), &id],
            )
            .unwrap();
    }
    let mut fb = gate_job("gate-fb-1");
    fb.spec = json!({"timeout_s": 600, "inputs": {"repo": "spawn"}});
    store.remote_job_enqueue(&fb).unwrap();
    mark_completed_on(&mut client, "gate-fb-1", &roomy);
    let _ = store
        .remote_job_fault(
            "gate-fb-1",
            1,
            "cannot_judge",
            false,
            FaultNext::FallbackLocal,
        )
        .unwrap();

    let rows = store.recent_gate_degradation(3_600_000).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (
            rows[0].repo.as_str(),
            rows[0].spilled,
            rows[0].fallback_local
        ),
        ("oge", 2, 0)
    );
    assert_eq!(
        (
            rows[1].repo.as_str(),
            rows[1].spilled,
            rows[1].fallback_local
        ),
        ("spawn", 0, 1)
    );
}

#[test]
fn beat_fences_held_lease_when_completed_or_past_grace_and_splits_grant_lost_vs_dropped() {
    let (store, _schema, mut client) = rj_fixture("rj_beat_fencing_edges");
    let node = enroll(&store, "n-edge", 81, &json!({}));
    let b1 = boot(1);
    let send = |s, h: &[(String, i64)], p: &[(String, i64)]| {
        beat_once(&store, &node, &b1, s, &beat(h, p, 4, 50_000))
    };

    // 1. Completed job in `leases` (v_held) must be fenced; in `pending` -> acked.
    store.remote_job_enqueue(&gate_job("job-done")).unwrap();
    let g_done = idle_grants(&store, &node, 1);
    complete(&store, &node, "job-done", 1);
    let h_done = send(2, &g_done, &[]);
    assert_eq!(h_done["renewed"], json!([]));
    assert_eq!(
        h_done["fenced"],
        json!([{"job_id": "job-done", "lease_epoch": 1, "reason": "not_held"}])
    );
    let p_done = send(3, &[], &g_done);
    assert_eq!(p_done["fenced"], json!([]));
    assert_eq!(
        p_done["acked_results"],
        json!([{"job_id": "job-done", "lease_epoch": 1}])
    );

    // 2. Reconciliation restores in-grace `result_pending -> leased`, fences past-grace leases.
    for id in ["job-live", "job-dead"] {
        store.remote_job_enqueue(&gate_job(id)).unwrap();
    }
    let g_grace = gate_grants(&store, &node, 4, &[], 4);
    for (id, d) in [("job-live", 30_000_i64), ("job-dead", -1_000_i64)] {
        client.execute("update spawn_remote_jobs set state='result_pending', grace_until_ms=spawn_now_ms()+$1 where job_id=$2", &[&d, &id]).unwrap();
    }
    let rec = send(5, &g_grace, &[]);
    assert_state(&store, "job-live", RemoteJobState::Leased);
    assert_state(&store, "job-dead", RemoteJobState::ResultPending);
    assert_eq!(
        rec["renewed"],
        json!([{"job_id": "job-live", "lease_epoch": 1}])
    );
    assert_eq!(
        rec["fenced"],
        json!([{"job_id": "job-dead", "lease_epoch": 1, "reason": "not_held"}])
    );
    complete(&store, &node, "job-live", 1);
    // Before the next sweep, a pending beat must not reopen the expired upload window.
    let late = send(6, &[], &[("job-dead".into(), 1)]);
    assert_eq!(late["fenced"], rec["fenced"]);
    assert_fenced_result(&store, &node, "job-dead");
    let cas = store
        .node_gw_cas_auth(&node, &b1, "job-dead", 1, true, |_| true)
        .unwrap();
    assert_eq!(cas.answer["error"], "lease_fenced");
    client.execute("update spawn_remote_jobs set state='cancelled', node_id=null, boot_id=null where job_id='job-dead'", &[]).unwrap();

    // 3. Unconfirmed grant omitted -> `grant_lost` (refunded); confirmed lease dropped -> `lease_dropped`.
    store.remote_job_enqueue(&gate_job("job-drop")).unwrap();
    assert_eq!(idle_grants(&store, &node, 7), [("job-drop".into(), 1)]);
    assert!(grants(&send(8, &[], &[])).is_empty());
    let fetch = |c: &mut Client| -> (String, i32, i32, String) {
        let r = c
            .query_one(
                "select j.state, j.attempts, coalesce((j.grant_lost_counts ->> $1)::int, 0), \
             (select e.kind #>> '{detail,record,reason}' from spawn_events e \
               where e.event_name = 'node.recorded' \
                 and e.kind #>> '{detail,record,type}'='remote_job.lease_fenced' \
                 and e.kind #>> '{detail,record,job_id}'='job-drop' order by e.id desc limit 1) \
             from spawn_remote_jobs j where j.job_id='job-drop'",
                &[&node],
            )
            .unwrap();
        (r.get(0), r.get(1), r.get(2), r.get(3))
    };
    assert_eq!(
        fetch(&mut client),
        ("queued".into(), 0, 1, "grant_lost".into())
    );
    let g_conf = idle_grants(&store, &node, 9);
    assert_eq!(
        send(10, &g_conf, &[])["renewed"],
        json!([{"job_id": "job-drop", "lease_epoch": 3}])
    );
    assert!(grants(&send(11, &[], &[])).is_empty());
    assert_eq!(
        fetch(&mut client),
        ("queued".into(), 1, 0, "lease_dropped".into())
    );
}
