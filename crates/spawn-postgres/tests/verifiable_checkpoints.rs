//! End-to-end PostgreSQL acceptance tests for Issue #736:
//! 1. Pre-confirmation disconnect + overnight recovery reports honest
//!    `BaseCommitOnly` scope (`unsynced_risk = Unrecoverable`) and never pretends
//!    full recovery.
//! 2. Post-confirmation disconnect + overnight recovery + `spawn_gc_sweep`
//!    protects active task checkpoints from GC, supports cross-model authorized
//!    handoff preserving task + cost attribution across models, and strictly
//!    fences late old-lease checkpoint & result writes.
//! 3. Targeted checkpoint rollback (`checkpoint_turn_seq`), idempotent
//!    `spawn_human_task_checkpoint_action` (`fork` / `rollback`) via `spawn_human`
//!    + readback via `spawn_reader` never overwrite existing branches or commits.
//! 4. Settled terminal tasks have expired jobs and orphaned `remote-ckpt/<job>`
//!    wip refs cleaned up by `spawn_gc_sweep`.

mod common;

use std::collections::BTreeMap;

use common::store;
use serde_json::{Value, json};
use spawn_core::node_proto::handoff::{RecoverableScope, UnsyncedRisk};
use spawn_postgres::{
    ConnectOptions, GcPolicy, NodeEnroll, PostgresStore, RemoteJobKind, RemoteJobSpec,
    role_url_with_passfile,
};

const SPEC_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn boot(counter: u64) -> String {
    format!("{counter:016x}8796a5b4c3d2e1f0")
}

fn agent_node_spec(name: &str, labels: &[&str], engines: &[(&str, i64, &[&str])]) -> Value {
    let mut caps = serde_json::Map::new();
    caps.insert("gate_sandbox".to_string(), json!(0));
    let mut engine_models = serde_json::Map::new();
    for (eng, slots, models) in engines {
        caps.insert(format!("agent_{eng}"), json!(slots));
        engine_models.insert((*eng).to_string(), json!(models));
    }
    json!({
        "v": 1,
        "name": name,
        "cell_id": "c0",
        "labels": labels,
        "resources_total": {"cores": 16, "mem_mb": 65_536, "disk_mb": 500_000},
        "capacities_total": caps,
        "engine_models": engine_models,
        "tmpfs_budget_mb": 65_536,
        "scratch_budget_mb": 200_000,
        "holds": {},
        "versions": {
            "spawn-hc": "0.5.0",
            "agent-runtime": "2",
            "context-pack": "1",
            "agent-jail": "1"
        }
    })
}

fn enroll_agent_node(owner: &PostgresStore, name: &str, seed: u8, spec: &Value) -> String {
    let token = [seed; 32];
    let pubkey = [seed.wrapping_add(77); 32];
    owner
        .node_enroll_token(name, None, &token, 600_000)
        .expect("enroll token");
    let res = owner
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot(1),
                spec_sha256: SPEC_SHA,
                spec,
            },
            |v| v["ok"] == true,
        )
        .expect("enroll node");
    assert!(res.committed, "enroll failed: {}", res.answer);
    res.answer["node_id"].as_str().expect("node_id").to_string()
}

fn beat_agent(
    owner: &PostgresStore,
    node_id: &str,
    seq: i64,
    engine: &str,
    leases: &[(String, i64)],
) -> Value {
    let lease_arr: Vec<Value> = leases
        .iter()
        .map(|(j, e)| json!({"job_id": j, "lease_epoch": e}))
        .collect();
    let mut caps = serde_json::Map::new();
    caps.insert(format!("agent_{engine}"), json!({"free": 2, "total": 2}));
    let body = json!({
        "v": 1,
        "cell_id": "c0",
        "state": "idle",
        "spec_sha256": SPEC_SHA,
        "capacities": caps,
        "tmpfs_budget_mb": {"free": 65_536, "total": 65_536},
        "scratch_budget_mb": {"free": 200_000, "total": 200_000},
        "leases": lease_arr,
        "lease_results_pending": [],
        "warm_bases": [],
        "edge": "timer"
    });
    owner
        .node_gw_beat(node_id, &boot(1), seq, &body, |_| true)
        .expect("beat")
        .answer
}

fn seed_mission_and_task(owner: &PostgresStore, schema: &str, state: &str) -> (i64, i64) {
    let now = owner.now_ms().expect("now");
    let mut admin = common::admin(schema);
    let mission_id: i64 = admin
        .query_one(
            "insert into mission_missions (text, origin, created_at_ms, updated_at_ms) \
             values ('verifiable checkpoints #736', 'test', $1, $1) returning id",
            &[&now],
        )
        .expect("insert mission")
        .get(0);
    let task_id: i64 = admin
        .query_one(
            "insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, state, \
             created_by, created_at_ms, updated_at_ms, base) \
             values ($1, 'resident', 'agent_1', 'session_1', 'implement 736', $2, 'test', $3, $3, $4) \
             returning id",
            &[&mission_id, &state, &now, &"c".repeat(40)],
        )
        .expect("insert task")
        .get(0);
    (mission_id, task_id)
}

fn make_agent_job(
    job_id: &str,
    mission_id: i64,
    task_id: i64,
    engine: &str,
    model: &str,
) -> RemoteJobSpec {
    RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: Some("c0".to_string()),
        priority: None,
        judging_id: None,
        mission_id: Some(mission_id),
        task_id: Some(task_id),
        spec: json!({
            "timeout_s": 14_400,
            "inputs": {
                "engine": engine,
                "model": model,
                "terminal": job_id,
                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                "prompt_mode": "oneshot"
            }
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            (format!("agent_{engine}"), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some("c".repeat(40)),
        max_attempts: Some(2),
        queue_wait_ms: Some(60_000),
        attended_on: None,
        required_labels: vec!["sandbox:namespace".to_string()],
    }
}

fn verify_pre_confirm_disconnect(
    owner: &PostgresStore,
    reader: &PostgresStore,
    schema: &str,
    origin_node: &str,
    backup_node: &str,
) -> (i64, i64) {
    let (mission_id, task_id) = seed_mission_and_task(owner, schema, "delivered");
    let job_id = "agent-unconf-001";
    owner
        .remote_job_enqueue(&make_agent_job(
            job_id,
            mission_id,
            task_id,
            "claude",
            "claude-sonnet-4-6",
        ))
        .expect("enqueue unconfirmed");
    let granted = beat_agent(owner, origin_node, 1, "claude", &[]);
    assert_eq!(granted["grants"][0]["job_id"], job_id);

    common::admin(schema)
        .batch_execute(&format!(
            "update spawn_node_state set lost_recorded = true where node_id = '{origin_node}'; \
             update spawn_remote_jobs set state = 'dead_letter', finished_at_ms = enqueued_at_ms + 1000 \
              where job_id = '{job_id}';"
        ))
        .expect("simulate pre-confirm outage");

    let overnight_ms = owner.now_ms().expect("now") + 12 * 3_600_000;
    let view = reader
        .task_checkpoint_view(task_id, overnight_ms)
        .expect("reader view")
        .expect("task exists");
    assert_eq!(view.sync.last_sync_at_ms, None);
    assert_eq!(view.sync.unsynced_risk, UnsyncedRisk::Unrecoverable {});
    assert!(matches!(
        view.sync.recoverable_scope,
        RecoverableScope::BaseCommitOnly {
            unconfirmed_edits_lost: true,
            ..
        }
    ));
    let rec_fail = owner
        .remote_job_recover(job_id, "agent-unconf-rec", Some(backup_node), &json!({}))
        .expect("recover call");
    assert_eq!(rec_fail["ok"], false);
    assert_eq!(rec_fail["error"], "no_checkpoint");
    (task_id, overnight_ms)
}

fn confirm_two_checkpoints(
    owner: &PostgresStore,
    origin_node: &str,
    job_id: &str,
    epoch: i64,
) -> (String, String) {
    let snap1 = format!("sha256:{}", "1a".repeat(32));
    let tree1 = format!("sha256:{}", "2b".repeat(32));
    let ctx1 = format!("sha256:{}", "3c".repeat(32));
    let c1 = owner
        .node_gw_checkpoint(
            origin_node,
            &boot(1),
            job_id,
            epoch,
            &json!({
                "turn_seq": 1,
                "snapshot_digest": snap1,
                "tree_digest": tree1,
                "context_bundle_digest": ctx1,
                "git_oid": "1111111111111111111111111111111111111111",
                "source_event_id": "evt-t1",
                "idempotency_key": "idem-t1",
                "reason": "turn_end",
                "summary": "turn 1 verified",
                "delta_bytes": 1024
            }),
            |v| v["ok"] == true,
        )
        .expect("ckpt 1");
    assert!(c1.committed);

    let snap2 = format!("sha256:{}", "4d".repeat(32));
    let tree2 = format!("sha256:{}", "5e".repeat(32));
    let c2 = owner
        .node_gw_checkpoint(
            origin_node,
            &boot(1),
            job_id,
            epoch,
            &json!({
                "turn_seq": 2,
                "snapshot_digest": snap2,
                "tree_digest": tree2,
                "parent_snapshot_digest": snap1,
                "git_oid": "2222222222222222222222222222222222222222",
                "source_event_id": "evt-t2",
                "idempotency_key": "idem-t2",
                "reason": "turn_end",
                "summary": "turn 2 verified",
                "delta_bytes": 2048
            }),
            |v| v["ok"] == true,
        )
        .expect("ckpt 2");
    assert!(c2.committed);
    (snap1, tree1)
}

struct CrossModelCtx<'a> {
    owner: &'a PostgresStore,
    schema: &'a str,
    mission_id: i64,
    task_id: i64,
    origin_node: &'a str,
    backup_node: &'a str,
    old_job: &'a str,
    new_job: &'a str,
    old_epoch: i64,
}

fn verify_cross_model_cost_and_fencing(ctx: &CrossModelCtx<'_>) {
    let CrossModelCtx {
        owner,
        schema,
        mission_id,
        task_id,
        origin_node,
        backup_node,
        old_job,
        new_job,
        old_epoch,
    } = *ctx;
    let late_ckpt = owner
        .node_gw_checkpoint(
            origin_node,
            &boot(1),
            old_job,
            old_epoch,
            &json!({
                "turn_seq": 3,
                "snapshot_digest": format!("sha256:{}", "9f".repeat(32)),
                "tree_digest": format!("sha256:{}", "8e".repeat(32)),
                "git_oid": "3333333333333333333333333333333333333333",
                "source_event_id": "evt-late",
                "idempotency_key": "idem-late",
                "reason": "periodic"
            }),
            |v| v["ok"] == true,
        )
        .expect("late ckpt");
    assert!(!late_ckpt.committed);
    assert_eq!(late_ckpt.answer["error"], "lease_fenced");

    let late_result = owner
        .node_gw_result(
            origin_node,
            old_job,
            old_epoch,
            &json!({"exit_code": 0, "summary": "stale overwrite attempt"}),
            |&ok| ok,
        )
        .expect("late result");
    assert!(!late_result.committed);
    assert!(!late_result.answer);

    let backup_grant = beat_agent(owner, backup_node, 1, "codex", &[]);
    assert_eq!(backup_grant["grants"][0]["job_id"], new_job);

    for (node, job, model, msg_id) in [
        (origin_node, old_job, "claude-sonnet-4-6", "msg-pre-1"),
        (backup_node, new_job, "gpt-5.4", "msg-post-1"),
    ] {
        let ev = owner
            .node_gw_agent_events(
                node,
                &boot(1),
                job,
                &json!({
                    "events": [],
                    "usage": [{
                        "source_event_id": msg_id,
                        "kind": {
                            "name": "model.usage",
                            "detail": {
                                "message_id": msg_id,
                                "model": model,
                                "at_ms": 1_764_400_000_000_u64,
                                "input_tokens": 1000,
                                "output_tokens": 500,
                                "cache_write_tokens": 0,
                                "cache_read_tokens": 0
                            }
                        }
                    }]
                }),
                |v| v["ok"] == true,
            )
            .expect("ingest usage");
        assert!(ev.committed, "usage ingest failed: {}", ev.answer);
    }

    let mut admin = common::admin(schema);
    let folded: i32 = admin
        .query_one("select spawn_cost_record('{}'::jsonb)", &[])
        .expect("fold cost")
        .get(0);
    assert!(folded >= 2);
    let rows = admin
        .query(
            "select model, task_id, mission_id from spawn_cost_messages \
              where task_id = $1 order by model",
            &[&task_id],
        )
        .expect("query cost attribution");
    assert_eq!(rows.len(), 2);
    let models: Vec<String> = rows.iter().map(|r| r.get::<_, String>(0)).collect();
    assert_eq!(models, vec!["claude-sonnet-4-6", "gpt-5.4"]);
    for row in &rows {
        assert_eq!(row.get::<_, Option<i64>>(1), Some(task_id));
        assert_eq!(row.get::<_, Option<i64>>(2), Some(mission_id));
    }
}

fn verify_human_actions_and_terminal_gc(
    owner: &PostgresStore,
    human: &PostgresStore,
    schema: &str,
    task_id: i64,
    old_job: &str,
    new_job: &str,
    snap1: &str,
) {
    let fork1 = human
        .human_task_checkpoint_action(
            task_id,
            &json!({
                "action": "fork",
                "job_id": old_job,
                "turn_seq": 1,
                "idempotency_key": "idem-fork-1"
            }),
        )
        .expect("human fork");
    assert_eq!(fork1["ok"], true, "fork failed: {fork1}");
    assert_eq!(fork1["dedup"], false);
    assert_eq!(fork1["snapshot_digest"], snap1);

    let fork1_replay = human
        .human_task_checkpoint_action(
            task_id,
            &json!({
                "action": "fork",
                "job_id": old_job,
                "turn_seq": 1,
                "idempotency_key": "idem-fork-1"
            }),
        )
        .expect("human fork replay");
    assert_eq!(fork1_replay["dedup"], true);
    assert_eq!(fork1_replay["branch"], fork1["branch"]);

    let rb = human
        .human_task_checkpoint_action(
            task_id,
            &json!({
                "action": "rollback",
                "job_id": old_job,
                "turn_seq": 1,
                "idempotency_key": "idem-rb-1"
            }),
        )
        .expect("human rollback");
    assert_eq!(rb["ok"], true, "rollback failed: {rb}");
    assert_eq!(rb["preserved_existing_commits"], true);
    assert_ne!(rb["branch"], fork1["branch"]);

    // Simulate turn-2 snapshot damage/non-live state; rollback without explicit
    // turn_seq must safely fall back to the previous live checkpoint (turn 1).
    common::admin(schema)
        .batch_execute(&format!(
            "update spawn_snapshots set state = 'collected' \
              where id = (select snapshot_digest from spawn_remote_checkpoints \
                           where job_id = '{old_job}' and turn_seq = 2 limit 1);"
        ))
        .expect("mark turn 2 non-live");
    let rb_fallback = human
        .human_task_checkpoint_action(
            task_id,
            &json!({
                "action": "rollback",
                "job_id": old_job,
                "idempotency_key": "idem-rb-fallback"
            }),
        )
        .expect("human rollback fallback");
    assert_eq!(
        rb_fallback["ok"], true,
        "rollback fallback failed: {rb_fallback}"
    );
    assert_eq!(rb_fallback["turn_seq"], 1);
    assert_eq!(rb_fallback["snapshot_digest"], snap1);
    assert_eq!(rb_fallback["fallback_used"], true);
    assert_eq!(rb_fallback["skipped_damaged_count"], 1);

    let ho_human = human
        .human_task_checkpoint_action(
            task_id,
            &json!({
                "action": "handoff",
                "job_id": old_job,
                "turn_seq": 1,
                "target_engine": "codex",
                "target_model": "gpt-5.4",
                "idempotency_key": "idem-ho-human"
            }),
        )
        .expect("human handoff");
    assert_eq!(ho_human["ok"], true, "human handoff failed: {ho_human}");
    assert_eq!(ho_human["target_engine"], "codex");
    assert_eq!(ho_human["target_model"], "gpt-5.4");
    verify_terminal_gc_cleanup(owner, schema, task_id, old_job, new_job);
}

fn verify_terminal_gc_cleanup(
    owner: &PostgresStore,
    schema: &str,
    task_id: i64,
    old_job: &str,
    new_job: &str,
) {
    common::admin(schema)
        .batch_execute(&format!(
            "update mission_tasks set state = 'landed' where id = {task_id}; \
             update spawn_remote_jobs set state = 'cancelled', finished_at_ms = 1000 \
              where job_id in ('{old_job}', '{new_job}');"
        ))
        .expect("settle task");

    let gc_after = owner
        .gc_sweep(&GcPolicy {
            apply: true,
            queue_retention_ms: 3_600_000,
            jobs_retention_ms: 3_600_000,
            max_row_deletes: 100,
        })
        .expect("gc sweep settled");
    assert!(gc_after.deleted_remote_jobs >= 1);

    let orphan_refs: i64 = common::admin(schema)
        .query_one(
            "select count(*)::bigint from spawn_refs where kind = 'wip' and name = $1",
            &[&format!("remote-ckpt/{old_job}")],
        )
        .expect("check orphan wip ref")
        .get(0);
    assert_eq!(orphan_refs, 0);
}

fn build_codex_handoff_rec_spec(new_job: &str, old_epoch: i64, snap1: &str, tree1: &str) -> Value {
    json!({
        "checkpoint_turn_seq": 1,
        "checkpoint_lease_epoch": old_epoch,
        "inputs": {
            "engine": "codex",
            "model": "gpt-5.4",
            "terminal": new_job,
            "workspace": {"repo": "spawn", "base": "c".repeat(40)},
            "prompt_mode": "oneshot"
        },
        "handoff": {
            "version": 1,
            "goal": "Continue issue #736 after overnight failover",
            "constraints": ["sandbox:namespace"],
            "progress": {"checkpoint_turn_seq": 1, "snapshot_digest": snap1, "tree_digest": tree1},
            "evidence": [{"kind": "check", "name": "turn1", "passed": true, "summary": "verified"}]
        }
    })
}

fn assert_handoff_auth_facts(
    reader: &PostgresStore,
    task_id: i64,
    job_id: &str,
    backup_node: &str,
) {
    let auth_facts = reader
        .handoff_auth_facts(task_id, job_id, Some(backup_node), "codex")
        .expect("handoff auth facts")
        .expect("job belongs to task");
    assert_eq!(auth_facts.job_cell_id, "c0");
    assert_eq!(auth_facts.job_project, "spawn");
    assert_eq!(auth_facts.required_labels, vec!["sandbox:namespace"]);
    let target_facts = auth_facts.target_node.expect("target node facts");
    assert!(target_facts.eligible);
    assert_eq!(target_facts.authorized_models, vec!["gpt-5.4"]);
    assert!(target_facts.labels.iter().any(|l| l == "sandbox:namespace"));
}

#[test]
fn disconnect_before_vs_after_confirm_overnight_gc_cross_model_cost_and_old_lease_fencing() {
    let (owner, schema) = store("verifiable_ckpt_e2e");
    let s_url = common::schema_url(&schema);
    let reader_url = role_url_with_passfile(&s_url, "spawn_reader", None).expect("reader url");
    let human_url = role_url_with_passfile(&s_url, "spawn_human", None).expect("human url");
    let reader = PostgresStore::connect_with_options(&reader_url, &ConnectOptions::default())
        .expect("reader conn");
    let human = PostgresStore::connect_with_options(&human_url, &ConnectOptions::default())
        .expect("human conn");

    let primary_spec = agent_node_spec(
        "n736-a",
        &["sandbox:namespace", "os:linux"],
        &[("claude", 2, &["claude-sonnet-4-6"])],
    );
    let standby_spec = agent_node_spec(
        "n736-b",
        &["sandbox:namespace", "os:linux"],
        &[
            ("claude", 2, &["claude-sonnet-4-6"]),
            ("codex", 2, &["gpt-5.4"]),
        ],
    );
    let origin_node = enroll_agent_node(&owner, "n736-a", 41, &primary_spec);
    let backup_node = enroll_agent_node(&owner, "n736-b", 42, &standby_spec);

    let (task_unconf, overnight_ms) =
        verify_pre_confirm_disconnect(&owner, &reader, &schema, &origin_node, &backup_node);

    common::admin(&schema)
        .batch_execute(&format!(
            "update spawn_node_state set lost_recorded = false where node_id = '{origin_node}';"
        ))
        .expect("restore origin node");

    let (mission_id, task_conf) = seed_mission_and_task(&owner, &schema, "delivered");
    let old_job = "agent-conf-0001";
    owner
        .remote_job_enqueue(&make_agent_job(
            old_job,
            mission_id,
            task_conf,
            "claude",
            "claude-sonnet-4-6",
        ))
        .expect("enqueue confirmed");
    let grant = beat_agent(&owner, &origin_node, 2, "claude", &[]);
    let old_epoch = grant["grants"][0]["lease_epoch"].as_i64().expect("epoch");
    let (snap1, tree1) = confirm_two_checkpoints(&owner, &origin_node, old_job, old_epoch);

    let history = owner.remote_job_checkpoints(old_job).expect("checkpoints");
    assert_eq!(history.len(), 2);
    assert_eq!((history[0].turn_seq, history[1].turn_seq), (2, 1));

    let board_sync = reader
        .task_sync_board(&[task_unconf, task_conf], overnight_ms)
        .expect("sync board");
    assert_eq!(board_sync[&task_conf].checkpoint_count, 2);
    assert!(board_sync[&task_conf].last_sync_at_ms.is_some());
    assert_handoff_auth_facts(&reader, task_conf, old_job, &backup_node);

    common::admin(&schema)
        .batch_execute(&format!(
            "update spawn_node_state set lost_recorded = true where node_id = '{origin_node}'; \
             update spawn_remote_jobs set state = 'dead_letter', finished_at_ms = 1000 \
              where job_id = '{old_job}';"
        ))
        .expect("age dead job");
    let _ = owner
        .gc_sweep(&GcPolicy {
            apply: true,
            queue_retention_ms: 3_600_000,
            jobs_retention_ms: 3_600_000,
            max_row_deletes: 100,
        })
        .expect("gc sweep");
    assert_eq!(
        owner.remote_job_checkpoints(old_job).expect("intact").len(),
        2
    );

    let new_job = "agent-conf-rec1";
    let rec_spec = build_codex_handoff_rec_spec(new_job, old_epoch, &snap1, &tree1);
    let rec_ok = owner
        .remote_job_recover(old_job, new_job, Some(&backup_node), &rec_spec)
        .expect("recover");
    assert_eq!(rec_ok["ok"], true, "recover failed: {rec_ok}");
    assert_eq!(rec_ok["checkpoint"]["turn_seq"], 1);
    assert_eq!(rec_ok["checkpoint"]["snapshot_digest"], snap1);

    verify_cross_model_cost_and_fencing(&CrossModelCtx {
        owner: &owner,
        schema: &schema,
        mission_id,
        task_id: task_conf,
        origin_node: &origin_node,
        backup_node: &backup_node,
        old_job,
        new_job,
        old_epoch,
    });
    verify_human_actions_and_terminal_gc(
        &owner, &human, &schema, task_conf, old_job, new_job, &snap1,
    );
}
