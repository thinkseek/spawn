//! Shared fixed reads for Home's read-model tests (`tests.rs`): the agent
//! rows, boards, enrolled nodes and full `Inputs` the tests build answers
//! from. No database; every timestamp is relative to [`NOW`].

use serde_json::{Value, json};

use super::Inputs;
use super::fleet::SupervisorState;

pub(super) const NOW: i64 = 1_800_000_000_000;

pub(super) fn row(session: &str, agent: &str, role: &str, status: &Value) -> Value {
    json!({
        "session_id": session, "agent_id": agent, "role": role,
        "live": status["kind"] != "ended", "watched": status["kind"] != "unreachable",
        "execution_id": format!("exec_{session}"),
        "label": format!("{session} label"),
        "activity": {"last_event_at_ms": NOW - 1_000, "current_tool": null, "jobs": []},
        "status": status,
    })
}

pub(super) fn working() -> Value {
    json!({"kind": "working", "since_ms": NOW - 5_000})
}

pub(super) fn idle() -> Value {
    json!({"kind": "idle", "since_ms": NOW - 60_000})
}

pub(super) fn inputs(agents: Value) -> Inputs {
    Inputs {
        now_ms: NOW,
        supervised: true,
        agents,
        remote_agents: json!([]),
        active_gate_tasks: json!([]),
        follow_ups: Ok(Vec::new()),
        restarts_24h: 0,
        disk: json!([{"label": "workspace", "free_bytes": 100_000_000_000_u64,
                      "total_bytes": 200_000_000_000_u64, "warn_bytes": 10_000_000_000_u64,
                      "floor_bytes": 2_000_000_000_u64}]),
        memory: json!({"available_bytes": 8_000_000_000_u64, "total_bytes": 16_000_000_000_u64,
                       "warn_bytes": 1_000_000_000_u64}),
        nodes: Ok(json!([])),
        attention: Ok(json!({"pending": [], "told": [], "holds": [], "supervisor": null})),
        missions: Ok(json!({"missions": [], "residents": [], "holds": []})),
        alerts: Ok(json!([])),
        approvals: Ok(json!([])),
        home_facts: None,
        server_build_sha: None,
        upgrade_state: None,
        triage: Ok(spawn_postgres::TriageMarks::default()),
    }
}

pub(super) fn healthy_supervisor() -> Value {
    json!([row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &idle()
    )])
}

pub(super) fn v1_node(name: &str) -> spawn_postgres::NodeV1 {
    spawn_postgres::NodeV1 {
        name: name.to_string(),
        node_id: Some("a".repeat(64)),
        cell_id: "c0".to_string(),
        status: spawn_postgres::NodeStatus::Active,
        drained: false,
        degraded: false,
        lost_recorded: false,
        host_fault_strikes: 0,
        boot_id: Some("0".repeat(32)),
        beat_seq: 1,
        last_beat_ms: Some(1_000_000),
        spec_sha256: Some("b".repeat(64)),
        spec: None,
        warm_bases: Vec::new(),
        power: None,
        build_sha: None,
        node_version: None,
        load1_milli: None,
        mem_available_mb: None,
        mem_total_bytes: None,
        mem_avail_bytes: None,
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        capacities: None,
        spec_matched: true,
        beat_state: Some("idle".to_string()),
        unready_reasons: Vec::new(),
        root_disk_misuse: false,
        scratch_free_mb: None,
        scratch_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        disks: Vec::new(),
        upgrade: None,
    }
}

pub(super) fn supervisor_with(
    status: Option<&Value>,
    attention: Option<&Value>,
    supervised: bool,
) -> SupervisorState {
    let rows: Vec<Value> = status
        .iter()
        .map(|status| {
            row(
                "session_supervisor",
                "agent_supervisor",
                "supervisor",
                status,
            )
        })
        .collect();
    super::fleet::supervisor(&rows, attention, supervised, NOW, &[]).state
}

pub(super) fn board() -> Value {
    json!({
        "missions": [{
            "id": 4, "mission_name": "Spawn RSI", "state": "active", "gate": "rsi",
            "accept": "gate", "halted": null, "halt": null, "paused": null,
            "updated_at_ms": NOW - 50_000,
            "tasks": [
                {"id": 21, "state": "delivered", "session_id": "session_w1", "agent_id": "agent_w1",
                 "task_title": "Fix the gate", "created_at_ms": NOW - 40_000, "stages": []},
                {"id": 22, "state": "reported", "session_id": "session_w2", "agent_id": "agent_w2",
                 "task_title": "Add a test", "created_at_ms": NOW - 30_000, "stages": []},
            ],
        }],
        "residents": [
            {"name": "Supply PA", "agent_id": "agent_res_pa", "session_id": "session_res_pa", "state": "approved"},
            {"name": "Docs", "agent_id": "agent_res_docs", "session_id": "session_res_docs", "state": "approved"},
            {"name": "Old", "agent_id": "agent_res_old", "session_id": "session_res_old", "state": "retired"},
            {"name": "Ghost", "agent_id": "agent_res_ghost", "session_id": null, "state": "approved"},
        ],
        "holds": [],
    })
}

pub(super) fn fleet_rows() -> Vec<Value> {
    vec![
        row(
            "session_supervisor",
            "agent_supervisor",
            "supervisor",
            &working(),
        ),
        row("session_res_pa", "agent_res_pa", "worker", &idle()),
        row(
            "session_res_docs",
            "agent_res_docs",
            "worker",
            &json!({"kind": "unreachable", "since_ms": NOW - 400_000}),
        ),
        row("session_w1", "agent_w1", "worker", &working()),
        row("session_w2", "agent_w2", "worker", &idle()),
        row(
            "session_w3",
            "agent_w3",
            "worker",
            &json!({"kind": "needs_owner", "since_ms": NOW, "ask": {"what": "permission"}}),
        ),
        row(
            "session_w4",
            "agent_w4",
            "worker",
            &json!({"kind": "unreachable", "since_ms": NOW - 500_000}),
        ),
        row(
            "session_done",
            "agent_done",
            "worker",
            &json!({"kind": "ended", "at_ms": NOW - 900_000, "end": {"how": "exited", "code": 0}}),
        ),
        json!({"session_id": "session_nostatus", "agent_id": "agent_x", "role": "worker", "status": null}),
    ]
}

/// A rich answer: a cluster with a lost worker, an active supervisor with
/// notes, a missing resident, every bucket, a halted mission, and an action
/// queue of every capability.
pub(super) fn rich_inputs() -> Inputs {
    let mut rows = fleet_rows();
    rows[0]["activity"]["current_tool"] = json!("Bash");
    rows[0]["activity"]["current_tool_summary"] = json!("cargo test -p spawn-cli");
    let mut input = inputs(Value::Array(rows));
    let mut lost = v1_node("n199");
    lost.last_beat_ms = Some(1_000_000 - 200_000);
    input.nodes = Ok(super::super::merge_nodes_with_v1(
        json!([{"name": "n252", "state": "live", "heartbeat": {"at_ms": NOW - 4_000}}]),
        &[lost],
        1_000_000,
        0,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    ));
    let mut board = board();
    board["missions"].as_array_mut().unwrap().push(
        json!({"id": 6, "mission_name": "Supply PA", "state": "active",
                     "halted": "validator failed on main", "updated_at_ms": NOW - 9_000,
                     "halt": {"event": 91, "at_ms": NOW - 8_000, "gone": ["003.sh"]}, "tasks": []}),
    );
    input.missions = Ok(board);
    input.attention = Ok(json!({
        "pending": [{"session_id": "session_w4", "agent_id": "agent_w4", "why": "stalled",
                     "line": "task #22 (mission #4) has not moved from step judgement for 1h31m (bound 1h00m): next",
                     "tag": "stall-22", "since_ms": NOW - 600_000}],
        "told": [{"session_id": "host", "agent_id": null, "why": "attention", "line": "disk is low",
                  "tag": "disk", "since_ms": NOW - 900_000, "told_at_ms": NOW - 800_000}],
        "holds": [],
        "supervisor": {"session_id": "session_supervisor", "agent_id": "agent_supervisor",
                       "execution_id": "exec_session_supervisor", "question": null,
                       "for_owner": [{"text": "deploy ffc9fe7", "at_ms": NOW - 60_000, "current": true,
                                      "settled": false, "tasks": [{"id": 198, "state": "accepted"}]}]},
    }));
    input.alerts = Ok(
        json!([{"key": "deploy_failed:7", "kind": "deploy_failed", "subject": "deploy",
        "state": "open", "text": "the deploy of 3b407dff failed", "fired_at_ms": NOW - 300_000,
        "evidence": {"command": "spawn deploy --retry"}}]),
    );
    input.approvals = Ok(
        json!([{"id": "session_w3:perm", "kind": "permission", "session_id": "session_w3",
        "agent_id": "agent_w3", "label": "Bash", "summary": "rm -rf target", "excerpt": "Do you want to proceed?",
        "detected_at_ms": NOW - 20_000,
        "options": [{"id": "1", "label": "Yes", "keys": ["1"], "danger": false, "action": "allow"},
                    {"id": "3", "label": "No", "keys": ["3"], "danger": false, "action": "deny"}]}]),
    );
    input.server_build_sha = Some("0123456789ab".to_string());
    input.upgrade_state = Some(json!({
        "schema_version": 1, "update_id": "upd-20270115T090000Z-1a2b3c4d", "status": "rolled_back",
        "role": "control-plane", "current_version": "v41", "previous_version": "v41",
        "rolled_back_from": "v42", "updated_at_epoch": NOW / 1000,
        "reason": "health probe failed: spawn-serve answered 503", "units": [],
    }));
    input
}

pub(super) fn queue_with_alerts(alerts: &Value) -> super::actions::ActionRequiredSummary {
    super::actions::action_required(&super::actions::Sources {
        rows: &[],
        attention: None,
        board: None,
        alerts: Some(alerts),
        approvals: None,
        now: NOW,
        active_gate_tasks: &json!([]),
    })
}

/// A board with one open objective mission per placement: `acme_core` runs
/// remotely and holds task 31; `acme_web` runs remotely and waits on task
/// 32, which an ephemeral worker holds; `acme_docs` runs remotely with no
/// work at all; `acme_local` is placed here and has no terminal.
pub(super) fn remote_board() -> Value {
    json!({
        "missions": [
            {"id": 7, "mission_name": "acme core", "state": "active", "gate": "/g",
             "accept": "gate", "halted": null, "halt": null, "paused": null,
             "objectives": {"backlog": "rsi/backlog/core", "resident": "acme_core",
                            "placement": "remote"},
             "updated_at_ms": NOW - 5_000,
             "tasks": [
                {"id": 31, "state": "delivered", "session_id": "session_resident_acme_core",
                 "agent_id": "agent_resident_acme_core", "created_at_ms": NOW - 4_000,
                 "stages": []},
             ]},
            {"id": 8, "mission_name": "acme web", "state": "active", "gate": "/g",
             "accept": "gate", "halted": null, "halt": null, "paused": null,
             "objectives": {"backlog": "rsi/backlog/web", "resident": "acme_web",
                            "placement": "remote"},
             "updated_at_ms": NOW - 5_000,
             "tasks": [
                {"id": 32, "state": "delivered", "session_id": "session_worker_32",
                 "agent_id": "agent_worker_objective_32", "created_at_ms": NOW - 4_000,
                 "stages": []},
                {"id": 33, "state": "landed", "session_id": "session_worker_33",
                 "agent_id": "agent_worker_objective_33", "created_at_ms": NOW - 9_000,
                 "stages": []},
             ]},
            {"id": 9, "mission_name": "acme docs", "state": "open", "gate": "/g",
             "accept": "gate", "halted": null, "halt": null, "paused": null,
             "objectives": {"backlog": "rsi/backlog/docs", "resident": "acme_docs",
                            "placement": "remote"},
             "updated_at_ms": NOW - 5_000, "tasks": []},
            {"id": 10, "mission_name": "acme local", "state": "open", "gate": "/g",
             "accept": "gate", "halted": null, "halt": null, "paused": null,
             "objectives": {"backlog": "rsi/backlog/local", "resident": "acme_local"},
             "updated_at_ms": NOW - 5_000, "tasks": []},
        ],
        "residents": [
            {"name": "acme_core", "agent_id": "agent_resident_acme_core",
             "session_id": "session_resident_acme_core", "state": "approved"},
            {"name": "acme_docs", "agent_id": "agent_resident_acme_docs",
             "session_id": "session_resident_acme_docs", "state": "approved"},
            {"name": "acme_local", "agent_id": "agent_resident_acme_local",
             "session_id": "session_resident_acme_local", "state": "approved"},
            {"name": "acme_web", "agent_id": "agent_resident_acme_web",
             "session_id": "session_resident_acme_web", "state": "approved"},
        ],
        "holds": [],
    })
}
