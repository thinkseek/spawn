//! Home's read model from fixed reads (no database): each part's closed
//! states and the invariants the module docs name. The database-backed
//! route test is serve.rs's `the_fleet_and_home_carry_the_enrolled_nodes`.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::actions::{ActionCapability, ActionSubject, ActionTone};
use super::fleet::{
    AgentLiveBucket, AgentRole, AlwaysOnRole, AskCode, ClusterTopology, Context, MissingReason,
    NodeKind, NodeState, NotStartedReason, NoteStanding, SupervisorState,
};
use super::missions::MissionStatus;
use super::{
    HealthReason, HomeSource, Inputs, SupervisorDownCause, SystemHealthTone, TtlCache, build,
};

const NOW: i64 = 1_800_000_000_000;

fn row(session: &str, agent: &str, role: &str, status: &Value) -> Value {
    json!({
        "session_id": session, "agent_id": agent, "role": role,
        "live": status["kind"] != "ended", "watched": status["kind"] != "unreachable",
        "execution_id": format!("exec_{session}"),
        "label": format!("{session} label"),
        "activity": {"last_event_at_ms": NOW - 1_000, "current_tool": null, "jobs": []},
        "status": status,
    })
}

fn working() -> Value {
    json!({"kind": "working", "since_ms": NOW - 5_000})
}

fn idle() -> Value {
    json!({"kind": "idle", "since_ms": NOW - 60_000})
}

fn inputs(agents: Value) -> Inputs {
    Inputs {
        now_ms: NOW,
        supervised: true,
        agents,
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
    }
}

fn healthy_supervisor() -> Value {
    json!([row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &idle()
    )])
}

// ---------------------------------------------------------------------------
// Cluster

fn v1_node(name: &str) -> spawn_postgres::NodeV1 {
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

/// `single_host` only when neither the P1 joins nor the v1 enrolments name
/// a node; the merged list `/api/nodes` answers is what the cluster counts.
#[test]
fn the_topology_is_single_host_only_with_no_enrolled_worker() {
    let none = super::super::merge_nodes_with_v1(json!([]), &[], 1_000_000, 0, 30_000, None);
    let cluster = super::fleet::cluster(Some(&none), NOW);
    assert_eq!(cluster.topology, ClusterTopology::SingleHost);
    assert_eq!(cluster.nodes.len(), 1);
    assert_eq!(cluster.nodes[0].kind, NodeKind::ControlPlane);
    assert_eq!(cluster.nodes[0].name, super::CONTROL_PLANE);

    let p1 = json!([
        {"name": "legacy-live", "state": "live", "heartbeat": {"at_ms": 999_000}},
        {"name": "legacy-lost", "state": "lost", "heartbeat": null},
        {"name": "legacy-drained", "state": "drained", "heartbeat": null},
    ]);
    let mut lost = v1_node("v1-lost");
    lost.last_beat_ms = Some(1_000_000 - 200_000);
    let mut drained = v1_node("v1-drained");
    drained.drained = true;
    let mut revoked = v1_node("v1-revoked");
    revoked.status = spawn_postgres::NodeStatus::Revoked;
    let mut pending = v1_node("v1-pending");
    pending.status = spawn_postgres::NodeStatus::Pending;
    let merged = super::super::merge_nodes_with_v1(
        p1,
        &[v1_node("v1-live"), lost, drained, revoked, pending],
        1_000_000,
        0,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    let cluster = super::fleet::cluster(Some(&merged), NOW);
    assert_eq!(
        cluster.topology,
        ClusterTopology::Cluster {
            control_plane_online: true,
            workers_online: 2,
            workers_degraded: 3,
            workers_offline: 2,
            total_nodes: 8,
        },
        "{:#?}",
        cluster.nodes
    );
    let state = |name: &str| {
        cluster
            .nodes
            .iter()
            .find(|node| node.name == name)
            .map(|node| (node.kind, node.state, node.last_seen_ms))
    };
    assert_eq!(
        state("v1-live"),
        Some((NodeKind::Worker, NodeState::Live, Some(1_000_000)))
    );
    assert_eq!(
        state("legacy-live"),
        Some((NodeKind::Worker, NodeState::Live, Some(999_000)))
    );
    assert_eq!(state("v1-lost").map(|s| s.1), Some(NodeState::Lost));
    assert_eq!(state("legacy-lost").map(|s| s.1), Some(NodeState::Lost));
    assert_eq!(
        state("v1-revoked"),
        None,
        "a revoked node is enrolled no more"
    );
    assert_eq!(state("v1-pending").map(|s| s.1), Some(NodeState::Degraded));

    let unknown = super::fleet::cluster(None, NOW);
    assert_eq!(unknown.topology, ClusterTopology::Unknown);

    let reasons = super::fleet::node_reasons(&cluster);
    assert_eq!(
        reasons[0],
        HealthReason::NodeOffline {
            nodes: vec!["legacy-lost".to_string(), "v1-lost".to_string()]
        }
    );
    assert!(matches!(reasons[1], HealthReason::NodeDegraded { .. }));
}

// ---------------------------------------------------------------------------
// Supervisor

fn supervisor_with(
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
    super::fleet::supervisor(&rows, attention, supervised, NOW).state
}

#[test]
fn the_supervisor_is_always_in_one_of_five_states() {
    let mut active_row = row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &working(),
    );
    active_row["activity"]["current_tool"] = json!("Bash");
    active_row["activity"]["current_tool_summary"] = json!("cargo test");
    let active = super::fleet::supervisor(&[active_row], None, true, NOW).state;
    assert_eq!(
        active,
        SupervisorState::Active {
            session_id: "session_supervisor".to_string(),
            agent_id: "agent_supervisor".to_string(),
            host: super::CONTROL_PLANE.to_string(),
            last_seen_ms: Some(NOW - 1_000),
            since_ms: Some(NOW - 5_000),
            task_label: Some("session_supervisor label".to_string()),
            summary: Some("Bash · cargo test".to_string()),
        }
    );

    assert!(matches!(
        supervisor_with(Some(&idle()), None, true),
        SupervisorState::Idle {
            since_ms: Some(_),
            ..
        }
    ));

    let asked = json!({"kind": "needs_owner", "since_ms": NOW - 9_000,
                       "ask": {"what": "question", "text": null}});
    let attention = json!({"supervisor": {"question": {
        "text": "I did X.\n\nShould I deploy ffc9fe7?", "human": null}}});
    match supervisor_with(Some(&asked), Some(&attention), true) {
        SupervisorState::NeedsHuman {
            reason_code,
            question,
            ..
        } => {
            assert_eq!(reason_code, AskCode::Question);
            assert_eq!(question.as_deref(), Some("Should I deploy ffc9fe7?"));
        }
        other => panic!("needs_human, not {other:?}"),
    }
    let permission =
        json!({"kind": "needs_owner", "since_ms": null, "ask": {"what": "permission"}});
    assert!(matches!(
        supervisor_with(Some(&permission), None, true),
        SupervisorState::NeedsHuman {
            reason_code: AskCode::Permission,
            ..
        }
    ));

    let unreachable = json!({"kind": "unreachable", "since_ms": NOW - 300_000});
    let state = supervisor_with(Some(&unreachable), None, true);
    assert!(
        matches!(state, SupervisorState::Unreachable { .. }),
        "{state:?}"
    );
    assert_eq!(
        super::fleet::supervisor_reason(&state, true),
        Some(HealthReason::SupervisorDown {
            cause: SupervisorDownCause::Unreachable
        })
    );

    let ended = json!({"kind": "ended", "at_ms": NOW - 3_600_000,
                       "end": {"how": "exited", "code": 0}});
    let state = supervisor_with(Some(&ended), None, true);
    assert_eq!(
        state,
        SupervisorState::NotStarted {
            reason: NotStartedReason::Ended {
                how: "exited".to_string(),
                at_ms: Some(NOW - 3_600_000)
            }
        }
    );
    assert_eq!(
        super::fleet::supervisor_reason(&state, true),
        Some(HealthReason::SupervisorDown {
            cause: SupervisorDownCause::Ended
        })
    );

    let none = supervisor_with(None, None, true);
    assert_eq!(
        none,
        SupervisorState::NotStarted {
            reason: NotStartedReason::NoSession
        }
    );
    let unconfigured = supervisor_with(None, None, false);
    assert_eq!(
        unconfigured,
        SupervisorState::NotStarted {
            reason: NotStartedReason::NotConfigured
        }
    );
    assert_eq!(super::fleet::supervisor_reason(&unconfigured, false), None);
}

#[test]
fn the_supervisor_summary_keeps_its_fresh_current_notes_and_all_of_them() {
    let attention = json!({"supervisor": {"question": null, "for_owner": [
        {"text": "old current", "at_ms": NOW - 7 * 3_600_000, "current": true, "settled": false, "tasks": []},
        {"text": "deploy ffc9fe7", "at_ms": NOW - 60_000, "current": true, "settled": false,
         "tasks": [{"id": 198, "state": "accepted"}]},
        {"text": "review 12", "at_ms": NOW - 30_000, "current": true, "settled": true, "tasks": []},
        {"text": "said before", "at_ms": NOW - 10_000, "current": false, "settled": false, "tasks": []},
    ]}});
    let summary = super::fleet::supervisor(&[], Some(&attention), true, NOW);
    assert_eq!(summary.all_notes_count, 4);
    assert_eq!(summary.all_notes[0].text, "said before", "newest first");
    assert_eq!(summary.all_notes[0].standing, NoteStanding::Earlier);
    assert_eq!(summary.all_notes[1].standing, NoteStanding::Settled);
    let latest: Vec<&str> = summary
        .latest_notes
        .iter()
        .map(|note| note.text.as_str())
        .collect();
    assert_eq!(latest, ["deploy ffc9fe7"], "current, unsettled, fresh");
    assert_eq!(summary.latest_notes[0].tasks[0].id, 198);
}

// ---------------------------------------------------------------------------
// Agents and always-on

fn board() -> Value {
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

fn fleet_rows() -> Vec<Value> {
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

#[test]
fn every_agent_that_has_not_ended_is_in_exactly_one_bucket() {
    let board = board();
    let context = Context::new(Some(&board));
    let rows = fleet_rows();
    let agents = super::fleet::agents(&rows, &context);
    assert_eq!(
        agents.running + agents.idle + agents.waiting_human + agents.unreachable,
        agents.total
    );
    assert_eq!(
        (
            agents.running,
            agents.idle,
            agents.waiting_human,
            agents.unreachable,
            agents.total
        ),
        (2, 2, 1, 2, 7)
    );
    let order: Vec<(&str, AgentLiveBucket)> = agents
        .items
        .iter()
        .map(|agent| (agent.session_id.as_str(), agent.bucket))
        .collect();
    assert_eq!(
        order,
        [
            ("session_supervisor", AgentLiveBucket::Running),
            ("session_w1", AgentLiveBucket::Running),
            ("session_w3", AgentLiveBucket::WaitingHuman),
            ("session_res_pa", AgentLiveBucket::Idle),
            ("session_w2", AgentLiveBucket::Idle),
            ("session_res_docs", AgentLiveBucket::Unreachable),
            ("session_w4", AgentLiveBucket::Unreachable),
        ]
    );
    let w1 = &agents.items[1];
    assert_eq!(w1.role, AgentRole::Worker);
    let task = w1.task.as_ref().expect("its open task");
    assert_eq!(
        (task.task_id, task.state_label.as_str()),
        (Some(21), "in work")
    );
    let w2 = agents
        .items
        .iter()
        .find(|agent| agent.session_id == "session_w2")
        .unwrap();
    assert_eq!(
        serde_json::to_value(&w2.doing).unwrap(),
        json!({"kind": "task_step", "state_label": "gating"}),
        "an idle worker whose task waits for the gate"
    );
    let pa = agents
        .items
        .iter()
        .find(|agent| agent.session_id == "session_res_pa")
        .unwrap();
    assert_eq!(
        pa.role,
        AgentRole::Resident {
            name: "Supply PA".to_string()
        }
    );
    assert_eq!(
        agents.unreachable_reason(),
        Some(HealthReason::AgentsUnreachable { count: 1 }),
        "the unreachable resident is the always-on count's"
    );
}

#[test]
fn always_on_counts_the_supervisor_and_the_approved_residents() {
    let board = board();
    let context = Context::new(Some(&board));
    let rows = fleet_rows();
    let summary = super::fleet::always_on(&rows, &context, true, 3);
    assert_eq!(
        summary.expected, 4,
        "supervisor, Supply PA, Docs, Ghost (Old is retired)"
    );
    assert_eq!(summary.running, 2);
    assert_eq!(summary.running + summary.missing.len(), summary.expected);
    assert_eq!(summary.restarts_24h, 3);
    let missing: Vec<(&str, AlwaysOnRole, MissingReason)> = summary
        .missing
        .iter()
        .map(|missing| (missing.name.as_str(), missing.role, missing.reason))
        .collect();
    assert_eq!(
        missing,
        [
            ("Docs", AlwaysOnRole::Resident, MissingReason::Unreachable),
            ("Ghost", AlwaysOnRole::Resident, MissingReason::NoSession),
        ]
    );
    assert_eq!(
        summary.resident_reason(),
        Some(HealthReason::ResidentMissing {
            residents: vec!["Docs".to_string(), "Ghost".to_string()]
        })
    );

    let no_supervisor = super::fleet::always_on(&rows[1..], &context, true, 0);
    assert_eq!(no_supervisor.expected, 4);
    assert_eq!(no_supervisor.missing[0].role, AlwaysOnRole::Supervisor);
    assert_eq!(no_supervisor.missing[0].reason, MissingReason::NoSession);
    let unsupervised = super::fleet::always_on(&rows[1..], &context, false, 0);
    assert_eq!(unsupervised.expected, 3, "no supervisor is expected");
}

// ---------------------------------------------------------------------------
// Missions

#[test]
fn mission_progress_counts_open_missions_by_status() {
    let board = json!({"missions": [
        {"id": 1, "mission_name": "Halted", "state": "active", "gate": null, "halted": "validator failed",
         "halt": {"event": 77, "at_ms": NOW - 1_000, "gone": ["s1"]}, "paused": null,
         "updated_at_ms": NOW - 10, "tasks": [
            {"id": 10, "state": "landed", "created_at_ms": NOW - 9_000,
             "stages": [{"stage": "landed", "at_ms": NOW - 8_000}]},
            {"id": 11, "state": "revise", "created_at_ms": NOW - 7_000, "objective": 5,
             "stages": [{"stage": "gated", "verdict": "conflict", "at_ms": NOW - 6_000}],
             "last_gate": {"verdict": "conflict", "reason": "main moved"}},
            {"id": 12, "state": "delivered", "created_at_ms": NOW - 5_000, "objective": 5,
             "stages": [{"stage": "gated", "verdict": "conflict", "at_ms": NOW - 4_000}]},
            {"id": 13, "state": "cancelled", "created_at_ms": NOW - 3_000, "stages": []},
         ]},
        {"id": 2, "mission_name": "Paused", "state": "active", "halted": null,
         "paused": {"event_id": 9, "reason": "owner"}, "tasks": []},
        {"id": 3, "mission_name": "Quiet", "state": "open", "halted": null, "paused": null, "tasks": []},
        {"id": 4, "mission_name": "Done", "state": "done", "halted": null, "tasks": []},
    ]});
    let summary = super::missions::missions(Some(&board), NOW);
    assert_eq!(
        (
            summary.active,
            summary.halted,
            summary.paused,
            summary.idle,
            summary.completed,
            summary.total
        ),
        (0, 1, 1, 1, 1, 4)
    );
    let halted = &summary.items[0];
    assert!(matches!(
        &halted.status,
        MissionStatus::Halted { halt_event: Some(77), gone, .. } if gone == &["s1".to_string()]
    ));
    assert_eq!(
        (
            halted.total_tasks,
            halted.completed_tasks,
            halted.in_flight_tasks,
            halted.blocked_tasks
        ),
        (3, 1, 2, 1)
    );
    assert_eq!(halted.completion_pct, Some(33));
    assert_eq!(halted.landed_today, 1);
    let t12 = &halted.in_flight[1];
    assert_eq!(
        (t12.task_id, t12.conflicts, t12.earlier_conflicts),
        (Some(12), 1, 1)
    );
    let rejection = halted.last_rejection.as_ref().expect("today's send-back");
    assert_eq!(rejection.task_id, Some(12), "the latest send-back");
    assert_eq!(rejection.reason, None, "the last gate is another task's");
    assert_eq!(summary.tasks.completion_pct, Some(33));
    assert!(matches!(
        summary.items[1].status,
        MissionStatus::Paused { .. }
    ));
    assert!(matches!(summary.items[2].status, MissionStatus::Idle));
}

// ---------------------------------------------------------------------------
// Action required

#[test]
#[allow(clippy::too_many_lines)] // one queue, its sources and every fold, read together
fn the_action_queue_says_each_thing_once_and_counts_the_acts() {
    let rows = vec![
        row(
            "session_supervisor",
            "agent_supervisor",
            "supervisor",
            &json!({"kind": "needs_owner", "since_ms": NOW, "ask": {"what": "question"}}),
        ),
        row("session_w1", "agent_w1", "worker", &working()),
        row("session_w2", "agent_w2", "worker", &idle()),
        row(
            "session_gone",
            "agent_gone",
            "worker",
            &json!({"kind": "ended", "at_ms": NOW, "end": {"how": "exited"}}),
        ),
    ];
    let attention = json!({
        "supervisor": {"session_id": "session_supervisor", "agent_id": "agent_supervisor",
                       "execution_id": "exec_session_supervisor",
                       "question": {"text": "long\n\nDeploy?", "human": null, "asked_at_ms": NOW - 100}},
        "pending": [{"session_id": "session_w1", "agent_id": "agent_w1", "why": "stalled",
                     "line": "task #21 has not moved", "tag": "t1", "since_ms": NOW - 500}],
        "told": [{"session_id": "host", "agent_id": null, "why": "attention",
                  "line": "disk", "tag": "t2", "since_ms": NOW - 900, "told_at_ms": NOW - 800}],
        "holds": [],
    });
    let board = json!({
        "missions": [{"id": 4, "mission_name": "RSI", "state": "active", "halted": "gone scenario",
                      "halt": {"event": 91, "at_ms": NOW - 2_000, "gone": []}, "tasks": []}],
        "residents": [],
        "holds": [{"source": "spawn", "hold": 5, "reason": "deploy", "held_at_ms": NOW - 3_000,
                   "expires_ms": NOW + 3_600_000, "waiting": [21]},
                  {"source": "quiet", "hold": 6, "held_at_ms": NOW - 3_000,
                   "expires_ms": NOW + 3_600_000, "waiting": []}],
    });
    let alerts = json!([
        {"key": "a1", "kind": "mission_halted", "subject": "mission #4", "state": "open",
         "text": "halted", "fired_at_ms": NOW - 1_900, "evidence": {}},
        {"key": "a2", "kind": "agent_stuck", "subject": "session_gone", "state": "open",
         "text": "stuck", "fired_at_ms": NOW - 1_800, "evidence": {}},
        {"key": "a3", "kind": "backup_stale", "subject": "backup", "state": "open",
         "text": "late", "fired_at_ms": NOW - 1_700, "evidence": {"command": "spawn backup"}},
        {"key": "a4", "kind": "deploy_failed", "subject": "deploy", "state": "open",
         "text": "deploy failed", "fired_at_ms": NOW - 1_600, "evidence": {"command": "spawn deploy"}},
        {"key": "a5", "kind": "deploy_failed", "subject": "old", "state": "cleared",
         "text": "x", "fired_at_ms": NOW - 1_500, "evidence": {}},
    ]);
    let approvals = json!([
        {"id": "p1", "kind": "permission", "session_id": "session_w1", "agent_id": "agent_w1",
         "label": "Bash", "summary": "rm -rf target", "excerpt": "...", "detected_at_ms": NOW - 50,
         "options": [{"id": "1", "label": "Yes", "keys": ["1"], "danger": false, "action": "allow"},
                     {"id": "3", "label": "No", "keys": ["3"], "danger": false, "action": "deny"}]},
        {"id": "w1", "kind": "attention", "session_id": "session_supervisor",
         "agent_id": "agent_supervisor", "label": "it asked a question", "options": [],
         "ask": {"what": "question"}, "detected_at_ms": NOW - 40},
        {"id": "w2", "kind": "attention", "session_id": "session_w2", "agent_id": "agent_w2",
         "label": "a permission dialog is open", "options": [], "ask": {"what": "permission"},
         "detected_at_ms": NOW - 30},
        {"id": "mission:4:91", "kind": "mission_halted", "session_id": null,
         "label": "mission 4 is halted", "options": [],
         "resume": {"endpoint": "/api/missions/4/resume", "halt": 91}, "detected_at_ms": NOW - 2_000},
    ]);
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &rows,
        attention: Some(&attention),
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: Some(&approvals),
        now: NOW,
    });
    let keys: Vec<&str> = summary.items.iter().map(|item| item.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "hold:5",
            "halted:4",
            "alert:a4",
            "question",
            "approval:p1",
            "approval:w2",
            "attention:t2:host",
        ],
        "acts oldest first, then knows; the escalation about w1 goes to its prompt, the \
         supervisor's waiting approval to its question, the halted mission's approval and alert \
         to its row, the ended session's stuck alert and the noisy and cleared alerts go"
    );
    assert_eq!((summary.act_count, summary.know_count), (6, 1));
    let item = |key: &str| summary.items.iter().find(|item| item.key == key).unwrap();
    assert_eq!(
        item("halted:4").capability,
        ActionCapability::ResumeMission {
            mission: 4,
            halt: 91
        }
    );
    assert!(matches!(
        &item("approval:p1").capability,
        ActionCapability::Choices { options, session_id, .. }
            if options.len() == 2 && session_id == "session_w1"
    ));
    assert_eq!(
        item("question").subject,
        ActionSubject::SupervisorQuestion {
            text: Some("Deploy?".to_string())
        }
    );
    assert!(matches!(
        item("question").capability,
        ActionCapability::InlineText { .. }
    ));
    assert_eq!(
        item("alert:a4").capability,
        ActionCapability::ReadOnly {
            command: "spawn deploy".to_string()
        }
    );
    assert_eq!(
        item("hold:5").capability,
        ActionCapability::ReadOnly {
            command: "spawn mission release --source spawn".to_string()
        }
    );
    assert_eq!(item("attention:t2:host").tone, ActionTone::Know);
    assert_eq!(
        item("attention:t2:host").capability,
        ActionCapability::InfoOnly
    );
}

#[test]
fn a_question_from_an_unwatched_supervisor_is_not_asked() {
    let mut supervisor = row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &json!({"kind": "unreachable", "since_ms": NOW}),
    );
    supervisor["watched"] = json!(false);
    let attention = json!({"supervisor": {"session_id": "session_supervisor",
        "execution_id": "exec_session_supervisor", "question": {"text": "Deploy?"}},
        "pending": [], "told": []});
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &[supervisor],
        attention: Some(&attention),
        board: None,
        alerts: None,
        approvals: None,
        now: NOW,
    });
    assert!(summary.items.is_empty(), "{:?}", summary.items);
}

// ---------------------------------------------------------------------------
// The whole answer

#[test]
fn a_quiet_fleet_is_healthy_with_no_reason() {
    let home = build(&inputs(healthy_supervisor()));
    assert_eq!(home.system_status.tone, SystemHealthTone::Healthy);
    assert!(home.system_status.reasons.is_empty());
    assert_eq!(home.cluster.topology, ClusterTopology::SingleHost);
    let memory = home
        .system_status
        .host_resources
        .memory
        .as_ref()
        .expect("memory");
    assert!(!memory.low);
    let disk = home
        .system_status
        .host_resources
        .disk
        .as_ref()
        .expect("disk");
    assert_eq!(disk.label, "workspace");
    let answer = serde_json::to_value(&home).expect("serializes");
    assert_eq!(answer["supervisor"]["state"]["kind"], "idle");
    assert_eq!(
        answer["cluster"]["topology"],
        json!({"kind": "single_host"})
    );
    assert_eq!(answer["freshness"]["incomplete"], json!([]));
    assert_eq!(answer["freshness"]["stale_after_ms"], super::STALE_AFTER_MS);
}

#[test]
fn every_tone_but_healthy_says_why_worst_first() {
    let mut input = inputs(json!([]));
    input.memory = json!({"available_bytes": 100, "total_bytes": 1_000, "warn_bytes": 500});
    input.disk = json!([{"label": "tmpdir", "free_bytes": 10, "total_bytes": 1_000,
                         "warn_bytes": 500, "floor_bytes": 50}]);
    input.approvals = Err("terminal host: no herdr".to_string());
    input.alerts = Ok(
        json!([{"key": "j", "kind": "judge_down", "subject": "judge",
                              "state": "open", "text": "down", "fired_at_ms": NOW}]),
    );
    let home = build(&input);
    assert_eq!(home.system_status.tone, SystemHealthTone::Degraded);
    let kinds: Vec<String> = home
        .system_status
        .reasons
        .iter()
        .map(|reason| {
            serde_json::to_value(reason).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "outage_alert",
            "supervisor_down",
            "disk_full",
            "human_action_needed",
            "low_memory",
            "freshness_stale",
        ]
    );
    assert!(
        home.system_status
            .reasons
            .windows(2)
            .all(|pair| pair[0].tone() >= pair[1].tone())
    );
    assert_eq!(home.freshness.incomplete[0].source, HomeSource::Approvals);
    assert!(
        home.system_status
            .host_resources
            .memory
            .as_ref()
            .unwrap()
            .low
    );

    let mut attention_only = inputs(healthy_supervisor());
    attention_only.nodes = Err("nodes".to_string());
    let home = build(&attention_only);
    assert_eq!(home.system_status.tone, SystemHealthTone::Attention);
    assert_eq!(
        home.system_status.reasons,
        [HealthReason::FreshnessStale {
            sources: vec![HomeSource::Nodes]
        }]
    );
    assert_eq!(home.cluster.topology, ClusterTopology::Unknown);
}

#[test]
fn the_cache_serves_one_answer_until_its_ttl() {
    let mut cache = TtlCache::new(Duration::from_secs(2));
    let start = Instant::now();
    assert_eq!(cache.get(start), None);
    cache.put(start, json!({"n": 1}));
    assert_eq!(
        cache.get(start + Duration::from_millis(1_999)),
        Some(json!({"n": 1}))
    );
    assert_eq!(cache.get(start + Duration::from_secs(2)), None);
}

// ---------------------------------------------------------------------------
// The page's contract

/// A rich answer: a cluster with a lost worker, an active supervisor with
/// notes, a missing resident, every bucket, a halted mission, and an action
/// queue of every capability.
fn rich_inputs() -> Inputs {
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
    input
}

/// The answer the page's own tests read (web/test/fixtures/home-answer.json,
/// web/test/homeModel.test.ts): what this module serializes and what the
/// page's strict reader takes are one contract, checked from both sides.
#[test]
fn the_answer_is_the_pages_fixture() {
    let answer = serde_json::to_value(build(&rich_inputs())).expect("serializes");
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../web/test/fixtures/home-answer.json"
    ))
    .expect("the fixture is JSON");
    assert_eq!(
        answer,
        fixture,
        "web/test/fixtures/home-answer.json is not this answer; it is:\n{}",
        serde_json::to_string_pretty(&answer).unwrap()
    );
}

fn queue_with_alerts(alerts: &Value) -> super::actions::ActionRequiredSummary {
    super::actions::action_required(&super::actions::Sources {
        rows: &[],
        attention: None,
        board: None,
        alerts: Some(alerts),
        approvals: None,
        now: NOW,
    })
}

/// A command-less `drill_failed` alert (alerts/operations.rs
/// `verified_record`: a failed restore drill carries no command) reaches
/// the Home action queue as an Act item with InfoOnly capability: the
/// owner has to read the drill reason.
#[test]
fn a_command_less_drill_failed_alert_reaches_home_as_an_action() {
    let alerts = json!([
        {"key": "drill_failed:4242", "kind": "drill_failed", "subject": "drill",
         "state": "open", "text": "the restore drill failed: pg_restore exited 1",
         "fired_at_ms": NOW - 60_000,
         "evidence": {"key": "missions/2026-11-30.dump", "reason": "pg_restore exited 1",
                      "events": 0, "max_event_id": null, "expected": 4100, "event_id": 4242}}
    ]);
    let summary = queue_with_alerts(&alerts);
    assert_eq!((summary.act_count, summary.know_count), (1, 0));
    let item = &summary.items[0];
    assert_eq!(item.key, "alert:drill_failed:4242");
    assert_eq!(item.tone, ActionTone::Act);
    assert!(matches!(
        &item.subject,
        ActionSubject::Alert {
            alert_kind,
            subject,
            text,
            ..
        } if alert_kind == "drill_failed"
            && subject == "drill"
            && text.contains("pg_restore exited 1")
    ));
    assert_eq!(item.capability, ActionCapability::InfoOnly);
}

/// A kind the Home placement universe does not list (one a newer server
/// raises) is shown fail-open even with no command: no alert is hidden
/// before Home is taught its placement.
#[test]
fn an_unknown_alert_kind_without_a_command_is_shown_fail_open() {
    let alerts = json!([
        {"key": "future:1", "kind": "some_future_kind", "subject": "host",
         "state": "open", "text": "a kind this Home does not know",
         "fired_at_ms": NOW - 1_000, "evidence": {}}
    ]);
    let summary = queue_with_alerts(&alerts);
    assert_eq!(summary.items.len(), 1);
    let item = &summary.items[0];
    assert_eq!(item.key, "alert:future:1");
    assert_eq!(item.tone, ActionTone::Act);
    assert_eq!(item.capability, ActionCapability::InfoOnly);
}

/// R2 P1-5: an alert the owner already judged carries the verdict through
/// the Home answer so the web triage layer can render it evidence-only and
/// refuse a duplicate judgment.
#[test]
fn a_judged_alert_carries_its_verdict_in_the_home_subject() {
    let alerts = json!([
        {"key": "drill_failed:4243", "kind": "drill_failed", "subject": "drill",
         "state": "open", "text": "the restore drill failed: pg_restore exited 1",
         "fired_at_ms": NOW - 60_000,
         "verdict": "right",
         "evidence": {"key": "missions/2026-11-30.dump", "reason": "pg_restore exited 1",
                      "events": 0, "max_event_id": null, "expected": 4100, "event_id": 4243}}
    ]);
    let summary = queue_with_alerts(&alerts);
    assert_eq!(summary.act_count, 1);
    let item = &summary.items[0];
    assert!(matches!(
        &item.subject,
        ActionSubject::Alert { verdict, .. } if verdict.as_deref() == Some("right")
    ));
    let value = serde_json::to_value(item).expect("serializes");
    assert_eq!(value["subject"]["verdict"], json!("right"));
}

/// R2 P1-5: null, empty and whitespace-only verdicts normalize to `None`
/// and the field is omitted from the serialized subject (the parity
/// fixture has no verdict key).
#[test]
fn a_blank_alert_verdict_is_none_and_omitted_from_json() {
    for verdict in [Value::Null, json!(""), json!("   ")] {
        let alerts = json!([
            {"key": "drill_failed:4244", "kind": "drill_failed", "subject": "drill",
             "state": "open", "text": "the restore drill failed",
             "fired_at_ms": NOW - 60_000,
             "verdict": verdict,
             "evidence": {"reason": "pg_restore exited 1"}
            }
        ]);
        let summary = queue_with_alerts(&alerts);
        assert_eq!(summary.items.len(), 1, "one item for verdict {verdict:?}");
        let item = &summary.items[0];
        assert!(
            matches!(&item.subject, ActionSubject::Alert { verdict: None, .. }),
            "blank verdict {verdict:?} must normalize to None"
        );
        let value = serde_json::to_value(item).expect("serializes");
        assert!(
            value["subject"].get("verdict").is_none(),
            "None verdict must be skipped in JSON for {verdict:?}: {}",
            value["subject"]
        );
    }

    // An alert with no verdict key at all is the same unjudged shape.
    let absent = json!([
        {"key": "drill_failed:4245", "kind": "drill_failed", "subject": "drill",
         "state": "open", "text": "the restore drill failed",
         "fired_at_ms": NOW - 60_000,
         "evidence": {"reason": "pg_restore exited 1"}}
    ]);
    let summary = queue_with_alerts(&absent);
    let item = &summary.items[0];
    assert!(matches!(
        &item.subject,
        ActionSubject::Alert { verdict: None, .. }
    ));
    let value = serde_json::to_value(item).expect("serializes");
    assert!(value["subject"].get("verdict").is_none());
}

/// A known command-gated kind without its command stays off Home (the
/// `with_command` placement); the same kind naming `evidence.command` is
/// an Act ReadOnly item.
#[test]
fn a_known_command_gated_kind_needs_its_command_to_reach_home() {
    let without_command = json!([
        {"key": "postgres_crash:1", "kind": "postgres_crash", "subject": "live",
         "state": "open", "text": "the server crashed", "fired_at_ms": NOW - 1_000,
         "evidence": {}}
    ]);
    assert!(
        queue_with_alerts(&without_command).items.is_empty(),
        "a command-less postgres_crash is not actionable on Home"
    );

    let with_command = json!([
        {"key": "postgres_crash:2", "kind": "postgres_crash", "subject": "live",
         "state": "open", "text": "the server crashed", "fired_at_ms": NOW - 900,
         "evidence": {"command": "spawn postgres doctor"}}
    ]);
    let summary = queue_with_alerts(&with_command);
    assert_eq!(summary.items.len(), 1);
    assert_eq!(summary.items[0].key, "alert:postgres_crash:2");
    assert_eq!(
        summary.items[0].capability,
        ActionCapability::ReadOnly {
            command: "spawn postgres doctor".to_string()
        }
    );
}

/// The placement lists stay a consistent partition of the known
/// universe: every always-action and noisy kind is in
/// `ALL_ALERT_KINDS`, and the two lists are disjoint. The web contract
/// test parses the same const and the title maps.
#[test]
fn the_alert_placement_lists_are_consistent() {
    for kind in &super::actions::CRITICAL_ALERT_KINDS {
        assert!(
            super::actions::ALL_ALERT_KINDS.contains(kind),
            "critical kind {kind} must be in ALL_ALERT_KINDS"
        );
    }
    for kind in &super::actions::NOISY_ALERT_KINDS {
        assert!(
            super::actions::ALL_ALERT_KINDS.contains(kind),
            "noisy kind {kind} must be in ALL_ALERT_KINDS"
        );
    }
    for critical in &super::actions::CRITICAL_ALERT_KINDS {
        assert!(
            !super::actions::NOISY_ALERT_KINDS.contains(critical),
            "{critical} cannot be both always-action and noisy"
        );
    }
    assert_eq!(super::actions::ALL_ALERT_KINDS.len(), 36);
    assert_eq!(super::actions::CRITICAL_ALERT_KINDS.len(), 13);
    assert_eq!(super::actions::NOISY_ALERT_KINDS.len(), 7);
}
