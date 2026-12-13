//! The two reads a delivery makes before an unattended resident's job may
//! carry a `native_resume`: the nodes that could take it with the
//! `native-resume-claude` capability each advertises, and the resident's
//! previous completed job (its candidate session among its result).
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`).

use std::collections::BTreeMap;

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::{RemoteJobKind, RemoteJobSpec};

mod common;
use common::{admin, store};

const AGENT: &str = "agent_resident_langlogic";
const SCOPE: &str = "mission:5/res:agent_resident_langlogic";

/// A claude agent node of `c0` in the ledger, advertising `native-resume-claude`
/// at `1` exactly when `capable`.
fn node(sql: &mut Client, name: &str, node_id: &str, labels: &[&str], capable: bool) {
    let mut versions = json!({"spawn-hc": "0.4.1", "agent-runtime": "2",
                              "agent-jail": "bwrap 0.9.0"});
    if capable {
        versions["native-resume-claude"] = json!("1");
    }
    let spec = json!({
        "v": 1, "name": name, "cell_id": "c0", "labels": labels,
        "resources_total": {"cores": 8, "mem_mb": 32_000, "disk_mb": 100_000},
        "capacities_total": {"agent_claude": 4},
        "tmpfs_budget_mb": 4096, "holds": {}, "versions": versions,
    });
    sql.execute(
        "insert into spawn_node_state (name, node_id, pubkey, cell_id, status, spec)
         values ($1, $2, decode(repeat('aa', 32), 'hex'), 'c0', 'active', $3)",
        &[&name, &node_id, &spec],
    )
    .expect("a node");
}

/// An agent job of `task`, unattended (oneshot, L0) unless `attended_on`
/// names a node, carrying `native` when given.
fn agent_job(
    id: &str,
    task: i64,
    attended_on: Option<&str>,
    native: Option<Value>,
) -> RemoteJobSpec {
    let mut cost = BTreeMap::from([("agent_claude".to_string(), 1)]);
    let mode = if attended_on.is_none() {
        cost.insert("tmpfs_mb".to_string(), 32_768);
        "oneshot"
    } else {
        "interactive"
    };
    let mut inputs = json!({"engine": "claude", "terminal": id,
                            "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                            "prompt_mode": mode});
    if let Some(native) = native {
        inputs["native_resume"] = native;
    }
    RemoteJobSpec {
        job_id: id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(5),
        task_id: Some(task),
        spec: json!({"timeout_s": 14_400, "inputs": inputs}),
        requires: BTreeMap::new(),
        cost,
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: attended_on.map(str::to_string),
        required_labels: Vec::new(),
    }
}

#[test]
fn native_resume_nodes_reports_each_possible_nodes_capability() {
    let (store, schema) = store("pg_resume_nodes");
    let mut sql = admin(&schema);
    let (first, second) = ("a".repeat(64), "b".repeat(64));
    node(&mut sql, "n252", &first, &["sandbox:namespace"], true);
    node(&mut sql, "n253", &second, &["sandbox:namespace"], false);
    let read = |labels: &[String], pool: &str| {
        store
            .native_resume_nodes("c0", pool, labels, "native-resume-claude", "1")
            .expect("read")
    };
    assert_eq!(
        read(&[], "agent_claude"),
        json!([{"node_id": first, "capable": true},
               {"node_id": second, "capable": false}])
    );
    // A label neither node holds names no possible node at all.
    assert_eq!(
        read(&["data:langlogic".to_string()], "agent_claude"),
        json!([])
    );
    // Another engine's pool is never one of them.
    assert_eq!(read(&[], "agent_codex"), json!([]));
}

#[test]
fn resident_native_job_reads_the_previous_job_of_the_resident() {
    let (store, schema) = store("pg_resident_native_job");
    let mut sql = admin(&schema);
    sql.batch_execute(
        "insert into mission_missions (id, text, origin, sources, state,
                                       created_at_ms, updated_at_ms)
         values (5, 'Langlogic', 'test', '[\"spawn\"]'::jsonb, 'active', 1, 2);
         insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief,
                                    state, created_by, created_at_ms, updated_at_ms)
         values (1, 5, 'resident', 'agent_resident_langlogic', 'agent-1', 'prior',
                 'accepted', 'h', 1, 2),
                (2, 5, 'resident', 'agent_resident_langlogic', 'agent-2', 'next',
                 'assigned', 'h', 1, 2);",
    )
    .expect("a mission and its tasks");
    let previous = "agent-111111111111-aaaaaaaa";
    let current = "agent-111111111111-bbbbbbbb";
    store
        .remote_job_enqueue(&agent_job(previous, 1, None, Some(json!({"scope": SCOPE}))))
        .expect("a native_resume job the ledger takes");
    store
        .remote_job_enqueue(&agent_job(current, 2, None, None))
        .expect("the current delivery's job");
    let result = json!({
        "exit_code": 0, "timed_out": false, "signal": null,
        "native_session": {
            "session_id": "s-1",
            "content_sha256": format!("sha256:{}", "a".repeat(64)),
            "bytes": 4096, "engine": "claude", "scope": SCOPE,
            "job_id": previous, "lease_epoch": 1,
        },
    });
    let node_id = "d".repeat(64);
    sql.execute(
        "update spawn_remote_jobs set state = 'completed', node_id = $1,
                finished_at_ms = 10, result = $2 where job_id = $3",
        &[&node_id, &result, &previous],
    )
    .expect("the node returned it");
    let read = store
        .resident_native_job(2, AGENT)
        .expect("read")
        .expect("the resident's previous job");
    assert_eq!(read["node_id"], json!(node_id));
    assert_eq!(read["inputs"]["workspace"]["repo"], "spawn");
    assert_eq!(read["result"]["native_session"], result["native_session"]);
    // The current task's job is not an earlier task's, and no other agent
    // reads the resident's one.
    assert!(store.resident_native_job(1, AGENT).expect("read").is_none());
    assert!(
        store
            .resident_native_job(2, "agent_resident_other")
            .expect("read")
            .is_none()
    );
}

#[test]
fn a_session_without_its_digest_is_no_job_the_ledger_queues() {
    let (store, _schema) = store("pg_native_resume_bad");
    let error = store
        .remote_job_enqueue(&agent_job(
            "agent-111111111111-cccccccc",
            1,
            None,
            Some(json!({"scope": SCOPE, "session_id": "s-1"})),
        ))
        .expect_err("a session is paired with its digest");
    assert!(format!("{error}").contains("native_resume"), "{error}");
}

#[test]
fn a_native_session_job_goes_only_to_a_node_that_advertises_it() {
    let (store, schema) = store("pg_native_resume_admits");
    let mut sql = admin(&schema);
    node(
        &mut sql,
        "n252",
        &"a".repeat(64),
        &["sandbox:namespace"],
        true,
    );
    node(
        &mut sql,
        "n253",
        &"b".repeat(64),
        &["sandbox:namespace"],
        false,
    );
    let job = "agent-111111111111-dddddddd";
    store
        .remote_job_enqueue(&agent_job(job, 1, None, Some(json!({"scope": SCOPE}))))
        .expect("a native_resume job");
    let admits = |sql: &mut Client, name: &str| -> bool {
        sql.query_one(
            "select spawn_node_admits(n.name, n.spec,
                     (select j from spawn_remote_jobs j where j.job_id = $2))
               from spawn_node_state n where n.name = $1",
            &[&name, &job],
        )
        .expect("admission")
        .get(0)
    };
    assert!(admits(&mut sql, "n252"), "the capable node takes it");
    assert!(
        !admits(&mut sql, "n253"),
        "a node without the capability refuses the input it does not know"
    );
}
