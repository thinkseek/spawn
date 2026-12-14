//! Home's read model from fixed reads (no database): each part's closed
//! states and the invariants the module docs name. The database-backed
//! route test is serve.rs's `the_fleet_and_home_carry_the_enrolled_nodes`.

use serde_json::{Value, json};

use super::actions::{ActionCapability, ActionSubject, ActionTone};
use super::fleet::{
    AgentLiveBucket, AgentRole, AlwaysOnRole, AskCode, ClusterTopology, Context, MissingReason,
    NodeKind, NodeState, NotStartedReason, NoteStanding, SupervisorState,
};
use super::missions::MissionStatus;
use super::test_fixtures::{
    NOW, board, fleet_rows, healthy_supervisor, idle, inputs, queue_with_alerts, remote_board,
    rich_inputs, row, supervisor_with, v1_node, working,
};
use super::{HealthReason, HomeSource, SupervisorDownCause, SystemHealthTone, build};

// ---------------------------------------------------------------------------
// Cluster

/// `single_host` only when neither the P1 joins nor the v1 enrolments name
/// a node; the merged list `/api/nodes` answers is what the cluster counts.
#[test]
fn the_topology_is_single_host_only_with_no_enrolled_worker() {
    let none = super::super::merge_nodes_with_v1(json!([]), &[], 1_000_000, 0, 30_000, None);
    let cluster = super::fleet::cluster(Some(&none), NOW);
    assert_eq!(cluster.topology, ClusterTopology::SingleHost {});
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
    assert_eq!(unknown.topology, ClusterTopology::Unknown {});

    let reasons = super::fleet::node_reasons(&cluster, false);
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
    let active = super::fleet::supervisor(&[active_row], None, true, NOW, &[]).state;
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
            reason: NotStartedReason::NoSession {}
        }
    );
    let unconfigured = supervisor_with(None, None, false);
    assert_eq!(
        unconfigured,
        SupervisorState::NotStarted {
            reason: NotStartedReason::NotConfigured {}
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
    let summary = super::fleet::supervisor(&[], Some(&attention), true, NOW, &[]);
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
    assert_eq!(w1.role, AgentRole::Worker {});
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
    assert!(matches!(summary.items[2].status, MissionStatus::Idle {}));
}

/// #729: a task that only reported is in flight, never counted delivered or
/// completed; its words say it waits for its gate.
#[test]
fn a_reported_task_is_not_delivered() {
    let board = json!({"missions": [{
        "id": 1, "mission_name": "Gate", "state": "active", "gate": "/g", "accept": "gate",
        "halted": null, "tasks": [
            {"id": 20, "state": "reported", "created_at_ms": NOW - 2_000, "stages": []},
            {"id": 21, "state": "landed", "created_at_ms": NOW - 1_000, "stages": []},
        ],
    }]});
    let summary = super::missions::missions(Some(&board), NOW);
    let mission = &summary.items[0];
    assert_eq!(mission.total_tasks, 2);
    assert_eq!(mission.completed_tasks, 1, "only the landed task is done");
    assert_eq!(mission.in_flight_tasks, 1);
    assert_eq!(mission.in_flight[0].task_id, Some(20));
    assert_eq!(mission.in_flight[0].state_label, "gating");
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
        ActionCapability::InfoOnly {}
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
    assert_eq!(home.cluster.topology, ClusterTopology::SingleHost {});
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
    assert_eq!(home.cluster.topology, ClusterTopology::Unknown {});
}

// ---------------------------------------------------------------------------
// The page's contract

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
    assert_eq!(item.capability, ActionCapability::InfoOnly {});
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
    assert_eq!(item.capability, ActionCapability::InfoOnly {});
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
    assert_eq!(super::actions::ALL_ALERT_KINDS.len(), 47);
    assert_eq!(super::actions::CRITICAL_ALERT_KINDS.len(), 18);
    assert_eq!(super::actions::NOISY_ALERT_KINDS.len(), 7);
    for kind in [
        "remote_agent_dead_letter",
        "remote_agent_unreported",
        "remote_queue_admission_blocked",
        "rewrite_refused",
    ] {
        assert!(super::actions::ALL_ALERT_KINDS.contains(&kind), "{kind}");
        assert!(
            !super::actions::CRITICAL_ALERT_KINDS.contains(&kind),
            "{kind}"
        );
        assert!(!super::actions::NOISY_ALERT_KINDS.contains(&kind), "{kind}");
    }
    // The red-main blind-spot closure (2026-12-04) places both new kinds
    // always-on Home: a red source main and its host-fault streak are
    // owner-actionable factory stalls, not log-only noise.
    assert!(super::actions::CRITICAL_ALERT_KINDS.contains(&"source_main_red"));
    assert!(super::actions::CRITICAL_ALERT_KINDS.contains(&"host_fault_streak"));
}

// ---------------------------------------------------------------------------
// Phase 3: remote residents and healthy idle

/// Phase 3: an approved resident placed remotely has no terminal here and
/// is never `resident_missing`; its state is read from its missions' tasks
/// (working on the task it holds, waiting on the ones other workers hold,
/// idle with none). A resident placed here without a terminal still is.
#[test]
fn a_remote_resident_is_never_missing_for_want_of_a_terminal() {
    use super::fleet::ResidentState;
    let board = remote_board();
    let context = Context::new(Some(&board));
    let supervisor = healthy_supervisor();
    let rows = supervisor.as_array().expect("the supervisor's row");
    let summary = super::fleet::always_on(rows, &context, true, 0);
    assert_eq!(summary.expected, 5, "the supervisor and four residents");
    assert_eq!(summary.running + summary.missing.len(), summary.expected);
    let missing: Vec<(&str, MissingReason)> = summary
        .missing
        .iter()
        .map(|missing| (missing.name.as_str(), missing.reason))
        .collect();
    assert_eq!(missing, [("acme_local", MissingReason::NoSession)]);
    assert_eq!(
        summary.resident_reason(),
        Some(HealthReason::ResidentMissing {
            residents: vec!["acme_local".to_string()]
        })
    );
    let states: Vec<(&str, bool, ResidentState)> = summary
        .residents
        .iter()
        .map(|resident| {
            (
                resident.name.as_str(),
                resident.remote,
                resident.state.clone(),
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("acme_core", true, ResidentState::Working { task: 31 }),
            ("acme_docs", true, ResidentState::Idle {}),
            (
                "acme_local",
                false,
                ResidentState::Down {
                    reason: MissingReason::NoSession
                }
            ),
            (
                "acme_web",
                true,
                ResidentState::Waiting { children: vec![32] }
            ),
        ]
    );
    // Only remote residents: Home's status stays healthy.
    let mut only_remote = remote_board();
    only_remote["residents"]
        .as_array_mut()
        .expect("residents")
        .retain(|resident| resident["name"] != "acme_local");
    let mut quiet = inputs(healthy_supervisor());
    quiet.missions = Ok(only_remote);
    let home = build(&quiet);
    assert!(
        !home
            .system_status
            .reasons
            .iter()
            .any(|reason| matches!(reason, HealthReason::ResidentMissing { .. })),
        "{:?}",
        home.system_status.reasons
    );
    assert_eq!(home.always_on.missing, Vec::new());
}

/// The board read answers its newest missions only, so the store's facts
/// of the whole board outrank it: a task open on a mission off the page
/// keeps the fleet off idle (a lost worker is an outage again), a resident
/// an open mission off the page runs remotely is still remote (no terminal
/// here is expected of it), and facts that could not be read leave the
/// fleet never idle.
#[test]
fn the_whole_boards_facts_outrank_the_page_the_board_read_answers() {
    use super::fleet::{Facts, ResidentState};
    // A page that holds the residents but none of their open tasks: by
    // itself it reads as an idle fleet of local residents.
    let mut page = remote_board();
    page["missions"] = json!([]);
    let page_only = Context::new_with_facts(Some(&page), Facts::Unread);
    assert!(page_only.idle(), "the page holds no open task");
    let facts = json!({"open_tasks": 2, "remote_residents": ["acme_core", "acme_web"]});
    let known = Context::new_with_facts(Some(&page), Facts::Known(&facts));
    assert!(!known.idle(), "two tasks are open off the page");
    let supervisor = healthy_supervisor();
    let rows = supervisor.as_array().expect("the supervisor's row");
    let summary = super::fleet::always_on(rows, &known, true, 0);
    let states: Vec<(&str, bool, ResidentState)> = summary
        .residents
        .iter()
        .map(|resident| {
            (
                resident.name.as_str(),
                resident.remote,
                resident.state.clone(),
            )
        })
        .collect();
    assert_eq!(
        states,
        [
            ("acme_core", true, ResidentState::Idle {}),
            (
                "acme_docs",
                false,
                ResidentState::Down {
                    reason: MissingReason::NoSession
                }
            ),
            (
                "acme_local",
                false,
                ResidentState::Down {
                    reason: MissingReason::NoSession
                }
            ),
            ("acme_web", true, ResidentState::Idle {}),
        ],
        "only the residents the facts name are remote"
    );
    // A lost worker is an outage while those tasks are open.
    let nodes = json!([
        {"name": "n-live", "state": "live", "heartbeat": {"at_ms": NOW - 1_000}},
        {"name": "n-old", "state": "lost", "heartbeat": null},
    ]);
    let cluster = super::fleet::cluster(Some(&nodes), NOW);
    assert!(!super::fleet::node_reasons(&cluster, known.idle()).is_empty());
    // Facts that could not be read: the fleet is never taken for idle.
    let failed = Context::new_with_facts(Some(&page), Facts::Failed);
    assert!(!failed.idle(), "the whole board is unknown");
    let mut unread = inputs(healthy_supervisor());
    unread.nodes = Ok(nodes);
    unread.home_facts = Some(Err("the facts did not answer".to_string()));
    let home = build(&unread);
    assert!(
        home.freshness
            .incomplete
            .iter()
            .any(|failed| failed.source == HomeSource::Missions),
        "{:?}",
        home.freshness.incomplete
    );
    assert_eq!(
        home.freshness
            .incomplete
            .iter()
            .filter(|failed| failed.source == HomeSource::Missions)
            .count(),
        1,
        "the board is one source, named once"
    );
    assert!(
        home.system_status
            .reasons
            .iter()
            .any(|reason| matches!(reason, HealthReason::NodeOffline { .. })),
        "{:?}",
        home.system_status.reasons
    );
}

/// A v1 worker that beats but takes no grant (its own beat draining, an
/// unready reason, or a spec it owes) is degraded, never live: Home's live
/// count is the capacity the supervisor grants on, so a degraded worker
/// suppresses no lost one and nothing is scheduled on it.
#[test]
fn a_v1_worker_that_takes_no_grant_is_degraded() {
    let lost = json!([{"name": "n-old", "state": "lost", "heartbeat": null}]);
    for (what, change) in [
        (
            "draining",
            Box::new(|node: &mut spawn_postgres::NodeV1| {
                node.beat_state = Some("draining".to_string());
            }) as Box<dyn Fn(&mut spawn_postgres::NodeV1)>,
        ),
        (
            "unready",
            Box::new(|node: &mut spawn_postgres::NodeV1| {
                node.unready_reasons = vec!["disk_low_root".to_string()];
            }),
        ),
        (
            "owing a spec",
            Box::new(|node: &mut spawn_postgres::NodeV1| node.spec_matched = false),
        ),
        (
            "not beating at all",
            Box::new(|node: &mut spawn_postgres::NodeV1| node.beat_state = None),
        ),
    ] {
        let mut node = v1_node("n252");
        change(&mut node);
        let merged = super::super::merge_nodes_with_v1(
            lost.clone(),
            std::slice::from_ref(&node),
            1_000_000,
            0,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            None,
        );
        let worker = merged
            .as_array()
            .and_then(|nodes| nodes.iter().find(|entry| entry["name"] == "n252"))
            .expect("the v1 worker");
        assert_eq!(worker["schedulable"], false, "{what}: {worker:#}");
        let cluster = super::fleet::cluster(Some(&merged), NOW);
        let state = |name: &str| {
            cluster
                .nodes
                .iter()
                .find(|node| node.name == name)
                .map(|node| node.state)
        };
        assert_eq!(state("n252"), Some(NodeState::Degraded), "{what}");
        // No live worker: an idle fleet's lost worker is still an outage.
        assert_eq!(
            super::fleet::node_reasons(&cluster, true),
            [
                HealthReason::NodeOffline {
                    nodes: vec!["n-old".to_string()]
                },
                HealthReason::NodeDegraded {
                    nodes: vec!["n252".to_string()]
                },
            ],
            "{what}"
        );
    }
    // Ready, and it is the cluster's live capacity again.
    let merged = super::super::merge_nodes_with_v1(
        lost,
        &[v1_node("n252")],
        1_000_000,
        0,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    let cluster = super::fleet::cluster(Some(&merged), NOW);
    assert!(super::fleet::node_reasons(&cluster, true).is_empty());
}

/// Healthy idle (owner acceptance standard #1): a lost worker leaves an
/// idle fleet with a live worker healthy; it is still an outage while work
/// is open, or when no worker is live.
#[test]
fn a_lost_node_pins_no_degraded_on_an_idle_fleet_with_capacity() {
    let nodes = json!([
        {"name": "n-live", "state": "live", "heartbeat": {"at_ms": NOW - 1_000}},
        {"name": "n-old", "state": "lost", "heartbeat": null},
    ]);
    let cluster = super::fleet::cluster(Some(&nodes), NOW);
    let offline = HealthReason::NodeOffline {
        nodes: vec!["n-old".to_string()],
    };
    assert!(super::fleet::node_reasons(&cluster, true).is_empty());
    assert_eq!(
        super::fleet::node_reasons(&cluster, false),
        std::slice::from_ref(&offline)
    );
    let all_lost = json!([
        {"name": "n-old", "state": "lost", "heartbeat": null},
    ]);
    let no_capacity = super::fleet::cluster(Some(&all_lost), NOW);
    assert_eq!(super::fleet::node_reasons(&no_capacity, true), [offline]);

    // The whole answer: idle board, a live and a lost worker: healthy.
    let mut idle = inputs(healthy_supervisor());
    idle.nodes = Ok(nodes.clone());
    let home = build(&idle);
    assert_eq!(
        home.system_status.tone,
        SystemHealthTone::Healthy,
        "{:?}",
        home.system_status.reasons
    );
    // Open work on the board: the lost worker is an outage again.
    let mut busy = inputs(healthy_supervisor());
    busy.nodes = Ok(nodes);
    busy.missions = Ok(board());
    let home = build(&busy);
    assert!(
        home.system_status
            .reasons
            .iter()
            .any(|reason| matches!(reason, HealthReason::NodeOffline { .. })),
        "{:?}",
        home.system_status.reasons
    );
    // A board that could not be read is never taken for idle.
    let mut unread = inputs(healthy_supervisor());
    unread.nodes = Ok(json!([
        {"name": "n-live", "state": "live", "heartbeat": {"at_ms": NOW - 1_000}},
        {"name": "n-old", "state": "lost", "heartbeat": null},
    ]));
    unread.missions = Err("the board did not answer".to_string());
    let home = build(&unread);
    assert!(
        home.system_status
            .reasons
            .iter()
            .any(|reason| matches!(reason, HealthReason::NodeOffline { .. })),
        "{:?}",
        home.system_status.reasons
    );
}

/// Issue #622: a lost intermittent node (a laptop asleep) leaves Home
/// healthy while an always-on worker is live, work open or not, and its own
/// card still says it is lost; with every always-on worker lost the cluster
/// is degraded as before.
#[test]
fn a_sleeping_intermittent_node_leaves_home_healthy_while_an_always_on_node_is_live() {
    let mut laptop = v1_node("mac24");
    laptop.spec =
        Some(json!({"v": 1, "labels": ["darwin", "aarch64", "availability:intermittent"]}));
    laptop.last_beat_ms = Some(1_000_000 - 200_000);
    let merged = super::super::merge_nodes_with_v1(
        json!([]),
        &[v1_node("n252"), laptop],
        1_000_000,
        0,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    assert_eq!(merged[0]["always_on"], true, "{merged:#}");
    assert_eq!(merged[1]["always_on"], false, "{merged:#}");
    // Open work on the board: no "healthy idle" history rule to lean on.
    let mut busy = inputs(healthy_supervisor());
    busy.nodes = Ok(merged);
    busy.missions = Ok(board());
    let home = build(&busy);
    assert!(
        !home
            .system_status
            .reasons
            .iter()
            .any(|reason| matches!(reason, HealthReason::NodeOffline { .. })),
        "{:?}",
        home.system_status.reasons
    );
    let card = serde_json::to_value(&home.cluster).expect("cluster json");
    let mac = card["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["name"] == "mac24"))
        .expect("the laptop keeps its card");
    assert_eq!(mac["state"], "lost");
    assert_eq!(mac["always_on"], false);
    assert_eq!(card["nodes"][0]["always_on"], true, "the control plane");

    // Only the laptop's loss: with nothing else unhealthy, the tone is healthy.
    let nodes = json!([
        {"name": "n252", "state": "live", "heartbeat": {"at_ms": NOW - 1_000}},
        {"name": "mac24", "state": "lost", "heartbeat": null, "always_on": false},
    ]);
    let mut quiet = inputs(healthy_supervisor());
    quiet.nodes = Ok(nodes);
    quiet.missions = Ok(board());
    let cluster = super::fleet::cluster(quiet.nodes.as_ref().ok(), NOW);
    assert!(super::fleet::node_reasons(&cluster, false).is_empty());

    // Every always-on worker lost: degraded, the laptop named with them.
    let all_down = json!([
        {"name": "n252", "state": "lost", "heartbeat": null},
        {"name": "mac24", "state": "lost", "heartbeat": null, "always_on": false},
    ]);
    let mut down = inputs(healthy_supervisor());
    down.nodes = Ok(all_down);
    let home = build(&down);
    assert_eq!(home.system_status.tone, SystemHealthTone::Degraded);
    assert!(
        home.system_status
            .reasons
            .contains(&HealthReason::NodeOffline {
                nodes: vec!["mac24".to_string(), "n252".to_string()]
            }),
        "{:?}",
        home.system_status.reasons
    );
    // Only an intermittent worker live does not excuse a lost one.
    let laptop_only = json!([
        {"name": "n252", "state": "lost", "heartbeat": null},
        {"name": "mac24", "state": "live", "heartbeat": {"at_ms": NOW - 1_000}, "always_on": false},
    ]);
    let cluster = super::fleet::cluster(Some(&laptop_only), NOW);
    assert_eq!(
        super::fleet::node_reasons(&cluster, false),
        [HealthReason::NodeOffline {
            nodes: vec!["n252".to_string()]
        }]
    );
}

/// The healthy case of issue #622 end to end: work is open (so the
/// "healthy idle" rule does not apply) and the only node down is an
/// intermittent one asleep: `/api/home` answers `healthy`. Before the
/// class, the same reads were `degraded` (`node_offline`).
#[test]
fn home_is_healthy_when_only_an_intermittent_node_sleeps_with_work_open() {
    let mut busy = inputs(healthy_supervisor());
    busy.nodes = Ok(json!([
        {"name": "orb", "state": "live", "heartbeat": {"at_ms": NOW - 1_000}},
        {"name": "desktop", "state": "lost", "heartbeat": null, "always_on": false},
    ]));
    busy.home_facts = Some(Ok(json!({"open_tasks": 1, "remote_residents": []})));
    let home = build(&busy);
    assert_eq!(
        home.system_status.tone,
        SystemHealthTone::Healthy,
        "{:?}",
        home.system_status.reasons
    );
    // The same reads with the desktop always on: an outage.
    busy.nodes = Ok(json!([
        {"name": "orb", "state": "live", "heartbeat": {"at_ms": NOW - 1_000}},
        {"name": "desktop", "state": "lost", "heartbeat": null},
    ]));
    assert_eq!(build(&busy).system_status.tone, SystemHealthTone::Degraded);
}

// ---------------------------------------------------------------------------
// Stale duplicate escalation folding and task-scoped alert navigation
// (2026-12-06 fleet cleanliness pass)
// ---------------------------------------------------------------------------

#[test]
fn mission_stall_escalation_for_an_existing_halted_row_is_folded_out() {
    let board = json!({
        "missions": [{
            "id": 4, "mission_name": "RSI", "state": "active",
            "halted": "gone scenario", "halt": {"event": 91, "at_ms": NOW - 2_000, "gone": []},
            "tasks": []
        }],
        "residents": [],
        "holds": [],
    });
    let attention = json!({
        // Production wire tag is `"{session_id} {escalation id}"`; the
        // mission stall id is `stall-mission-<mission>-halted-<record>`.
        "pending": [
            {"session_id": "missions", "agent_id": null, "why": "stalled",
             "line": "mission #4 has been halted for 2h; resume it",
             "tag": "missions stall-mission-4-halted-91", "since_ms": NOW - 600_000},
            // A bare id form for a mission with no halted act row stays.
            {"session_id": "missions", "agent_id": null, "why": "stalled",
             "line": "mission #9 has been halted for 3h",
             "tag": "stall-mission-9-halted-7", "since_ms": NOW - 500_000},
        ],
        "told": [],
        "holds": [],
        "supervisor": null,
    });
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &[],
        attention: Some(&attention),
        board: Some(&board),
        alerts: None,
        approvals: None,
        now: NOW,
    });
    let keys: Vec<&str> = summary.items.iter().map(|item| item.key.as_str()).collect();
    assert!(
        keys.contains(&"halted:4"),
        "the halted mission's own row stays: {keys:?}"
    );
    assert!(
        !keys.iter().any(|key| key.contains("stall-mission-4")),
        "the duplicate mission-stall escalation for halted #4 goes: {keys:?}"
    );
    assert!(
        keys.iter().any(|key| key.contains("stall-mission-9")),
        "the mission stall without a halted row stays: {keys:?}"
    );
}

#[test]
fn task_stall_escalation_for_terminal_task_with_gone_worker_is_folded_out() {
    let board = json!({
        "missions": [{
            "id": 4, "mission_name": "RSI", "state": "active", "halted": null, "halt": null,
            "tasks": [
                {"id": 22, "state": "landed", "session_id": "session_w2", "agent_id": "agent_w2"},
                {"id": 23, "state": "reported", "session_id": "session_w3", "agent_id": "agent_w3"},
                {"id": 24, "state": "accepted", "session_id": "session_w4", "agent_id": "agent_w4"},
                {"id": 25, "state": "cancelled", "session_id": "session_w5", "agent_id": "agent_w5"},
            ],
        }],
        "residents": [],
        "holds": [],
    });
    let rows = vec![
        // w4's task is accepted but its worker row ended and is unwatched.
        json!({"session_id": "session_w4", "agent_id": "agent_w4", "live": false, "watched": false,
               "status": {"kind": "ended", "at_ms": NOW, "end": {"how": "exited", "code": 0}}}),
        // w3's task is still reported and its worker is live and watched.
        json!({"session_id": "session_w3", "agent_id": "agent_w3", "live": true, "watched": true,
               "status": {"kind": "working", "since_ms": NOW - 1_000}}),
        // w5's task was cancelled but the worker session is still live and
        // Bridge-watched: the escalation is kept (the conjunction matters).
        json!({"session_id": "session_w5", "agent_id": "agent_w5", "live": true, "watched": true,
               "status": {"kind": "idle", "since_ms": NOW - 2_000}}),
    ];
    let attention = json!({
        "pending": [
            {"session_id": "session_w2", "agent_id": "agent_w2", "why": "stalled",
             "line": "task #22 has not moved", "tag": "session_w2 stall-22-judgement-3",
             "since_ms": NOW - 600_000},
            {"session_id": "session_w4", "agent_id": "agent_w4", "why": "stalled",
             "line": "task #24 has not moved", "tag": "stall-24-activity-2",
             "since_ms": NOW - 500_000},
            {"session_id": "session_w3", "agent_id": "agent_w3", "why": "stalled",
             "line": "task #23 has not moved", "tag": "stall-23-judgement-1",
             "since_ms": NOW - 400_000},
            {"session_id": "session_w5", "agent_id": "agent_w5", "why": "stalled",
             "line": "task #25 has not moved", "tag": "stall-25-activity-1",
             "since_ms": NOW - 300_000},
        ],
        "told": [],
        "holds": [],
        "supervisor": null,
    });
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &rows,
        attention: Some(&attention),
        board: Some(&board),
        alerts: None,
        approvals: None,
        now: NOW,
    });
    let keys: Vec<&str> = summary.items.iter().map(|item| item.key.as_str()).collect();
    assert!(
        !keys.iter().any(|key| key.contains("stall-22")),
        "landed task whose worker has no board row is stale: {keys:?}"
    );
    assert!(
        !keys.iter().any(|key| key.contains("stall-24")),
        "accepted task with an ended unwatched worker is stale: {keys:?}"
    );
    assert!(
        keys.iter().any(|key| key.contains("stall-23")),
        "reported task with a live watched worker stays: {keys:?}"
    );
    assert!(
        keys.iter().any(|key| key.contains("stall-25")),
        "cancelled task but a live watched worker still has a stall to explain: {keys:?}"
    );
}

#[test]
fn task_scoped_alert_resolves_worker_from_board_but_keeps_its_command_capability() {
    let rows = vec![row("session_w2", "agent_w2", "worker", &working())];
    let board = json!({
        "missions": [{
            "id": 4, "mission_name": "RSI", "state": "active", "halted": null,
            "tasks": [
                {"id": 22, "state": "reported", "session_id": "session_w2", "agent_id": "agent_w2"},
            ],
        }],
        "residents": [],
        "holds": [],
    });
    let alerts = json!([
        {"key": "task_gate_wait_stalled:22:1799000000000", "kind": "task_gate_wait_stalled",
         "subject": "task #22", "state": "open",
         "text": "task #22 has been in reported for 130m; `spawn task restart --id 22` gives it a fresh execution",
         "fired_at_ms": NOW - 60_000,
         "evidence": {"task": 22, "mission": 4, "agent_id": "agent_w2",
                      "command": "spawn task restart --id 22"}},
    ]);
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &rows,
        attention: None,
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: None,
        now: NOW,
    });
    assert_eq!(summary.items.len(), 1, "{:?}", summary.items);
    let item = &summary.items[0];
    assert_eq!(item.session_id.as_deref(), Some("session_w2"));
    assert_eq!(item.agent_id.as_deref(), Some("agent_w2"));
    // The CLI command capability is preserved: board resolution only fills
    // navigation ids, it must not turn the ReadOnly command into InlineText.
    assert_eq!(
        item.capability,
        ActionCapability::ReadOnly {
            command: "spawn task restart --id 22".to_string()
        }
    );
}

#[test]
fn task_scoped_alert_without_evidence_task_parses_the_subject() {
    let rows = vec![row(
        "session_resident_acme_core",
        "agent_resident_acme_core",
        "resident",
        &working(),
    )];
    let board = json!({
        "missions": [{
            "id": 7, "mission_name": "Supply", "state": "active", "halted": null,
            "tasks": [
                {"id": 31, "state": "revise", "session_id": "session_resident_acme_core",
                 "agent_id": "agent_resident_acme_core"},
            ],
        }],
        "residents": [],
        "holds": [],
    });
    let alerts = json!([
        {"key": "task_revise_stalled:31:1799000000000", "kind": "task_revise_stalled",
         "subject": "task #31", "state": "open", "text": "stalled", "fired_at_ms": NOW - 60_000,
         "evidence": {"command": "spawn task restart --id 31"}},
    ]);
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &rows,
        attention: None,
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: None,
        now: NOW,
    });
    assert_eq!(summary.items.len(), 1);
    assert_eq!(
        summary.items[0].session_id.as_deref(),
        Some("session_resident_acme_core")
    );
    assert_eq!(
        summary.items[0].agent_id.as_deref(),
        Some("agent_resident_acme_core")
    );
}

#[test]
fn task_scoped_alert_omits_ghost_agent_links_when_session_is_absent_or_ended() {
    let ended = json!({"kind": "ended", "at_ms": NOW, "end": {"how": "exited"}});
    let rows = vec![row("session_ended", "agent_ended", "worker", &ended)];
    let board = json!({
        "missions": [{
            "id": 7, "mission_name": "Supply", "state": "active", "halted": null,
            "tasks": [
                {"id": 41, "state": "delivered", "session_id": "session_remote_only", "agent_id": "agent_remote"},
                {"id": 42, "state": "delivered", "session_id": "session_ended", "agent_id": "agent_ended"},
            ],
        }],
        "residents": [], "holds": [],
    });
    let alerts = json!([
        {"key": "remote_agent_dead:j1", "kind": "remote_agent_dead_letter",
         "subject": "task #41", "state": "open", "text": "dead", "fired_at_ms": NOW - 60_000,
         "evidence": {"task": 41, "command": "spawn task restart --id 41"}},
        {"key": "remote_agent_unreported:j2", "kind": "remote_agent_unreported",
         "subject": "task #42", "state": "open", "text": "refused", "fired_at_ms": NOW - 50_000,
         "evidence": {"task": 42, "command": "spawn task restart --id 42"}},
    ]);
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &rows,
        attention: None,
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: None,
        now: NOW,
    });
    assert_eq!(summary.items.len(), 2);
    for item in &summary.items {
        assert_eq!(item.session_id, None, "no ghost agent link: {item:?}");
        assert_eq!(item.agent_id, None, "no ghost agent id: {item:?}");
        assert!(matches!(item.capability, ActionCapability::ReadOnly { .. }));
    }
}

#[test]
fn remote_and_terminal_task_alerts_filter_moot_and_commandless_items() {
    let board = json!({
        "missions": [{
            "id": 9, "mission_name": "Remote", "state": "active", "halted": null,
            "tasks": [
                {"id": 51, "state": "cancelled"},
                {"id": 52, "state": "accepted"},
                {"id": 53, "state": "landed"},
                {"id": 54, "state": "revise"},
                {"id": 55, "state": "reported"},
                {"id": 56, "state": "delivered"},
            ],
        }],
        "residents": [], "holds": [],
    });
    let alerts = json!([
        {"key": "task_stalled:51", "kind": "task_stalled", "subject": "task #51", "state": "open",
         "text": "cancelled", "fired_at_ms": NOW - 10_000, "evidence": {"task": 51}},
        {"key": "task_stalled:52", "kind": "task_stalled", "subject": "task #52", "state": "open",
         "text": "accepted", "fired_at_ms": NOW - 9_000, "evidence": {"task": 52}},
        {"key": "task_stalled:53", "kind": "task_stalled", "subject": "task #53", "state": "open",
         "text": "landed", "fired_at_ms": NOW - 8_000, "evidence": {"task": 53}},
        {"key": "remote_agent_unreported:j54", "kind": "remote_agent_unreported", "subject": "task #54",
         "state": "open", "text": "bounced", "fired_at_ms": NOW - 7_000,
         "evidence": {"task": 54, "command": "spawn task restart --id 54"}},
        {"key": "remote_agent_dead:j55", "kind": "remote_agent_dead_letter", "subject": "task #55",
         "state": "open", "text": "reported", "fired_at_ms": NOW - 6_000,
         "evidence": {"task": 55, "command": "spawn task restart --id 55"}},
        {"key": "remote_agent_dead:j56_nocmd", "kind": "remote_agent_dead_letter", "subject": "task #56",
         "state": "open", "text": "legacy", "fired_at_ms": NOW - 5_000, "evidence": {"task": 56}},
        {"key": "remote_agent_unreported:j56_nocmd", "kind": "remote_agent_unreported", "subject": "task #56",
         "state": "open", "text": "legacy", "fired_at_ms": NOW - 4_000, "evidence": {"task": 56}},
        {"key": "remote_queue_blocked:j56:x", "kind": "remote_queue_admission_blocked", "subject": "task #56",
         "state": "open", "text": "legacy", "fired_at_ms": NOW - 3_000, "evidence": {"task": 56}},
        {"key": "rewrite_refused:w:56:c", "kind": "rewrite_refused", "subject": "task #56",
         "state": "open", "text": "legacy", "fired_at_ms": NOW - 2_000, "evidence": {"task": 56}},
        {"key": "remote_agent_unreported:j56", "kind": "remote_agent_unreported", "subject": "task #56",
         "state": "open", "text": "live", "fired_at_ms": NOW - 1_000,
         "evidence": {"task": 56, "command": "spawn task restart --id 56 --reason 'remote report refused'"}},
    ]);
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &[],
        attention: None,
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: None,
        now: NOW,
    });
    let keys: Vec<&str> = summary.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(keys, ["alert:remote_agent_unreported:j56"]);
}

/// A board task with the `remote` ledger facts `/api/missions` annotates.
fn remote_task(id: i64, state: &str, agent: &Value, gate: &Value) -> Value {
    json!({
        "id": id,
        "mission_id": 7,
        "state": state,
        "agent_id": format!("agent_worker_{id}"),
        "session_id": format!("session_worker_{id}"),
        "remote": {"agent": agent, "gate": gate},
    })
}

fn board_with(tasks: &Value) -> Value {
    json!({
        "missions": [{
            "id": 7, "mission_name": "Remote", "state": "active", "halted": null,
            "tasks": tasks,
        }],
        "residents": [], "holds": [],
    })
}

fn ledger_job(job: &str, state: &str, node: Option<&str>) -> Value {
    json!({
        "job": job, "state": state, "attempts": 1, "max_attempts": 2,
        "node": node, "enqueued_at_ms": NOW - 3_600_000,
        "leased_at_ms": NOW - 600_000, "lease_expires_ms": NOW + 120_000,
        "grace_until_ms": null, "queue_deadline_ms": null,
        "finished_at_ms": null, "timeout_ms": 7_200_000,
    })
}

fn queue_with_board(
    board: &Value,
    alerts: &Value,
    now: i64,
) -> super::actions::ActionRequiredSummary {
    super::actions::action_required(&super::actions::Sources {
        rows: &[],
        attention: None,
        board: Some(board),
        alerts: Some(alerts),
        approvals: None,
        now,
    })
}

/// #729 case 1: a rework task whose last job dead-lettered with no successor
/// plan shows a stall with the command that gives it a fresh execution —
/// from the ledger, even with no alert (or with its alert routed elsewhere).
#[test]
fn a_rework_dead_letter_without_a_successor_shows_a_recoverable_stall() {
    let mut job = ledger_job("job_r61", "dead_letter", Some("node-a"));
    job["finished_at_ms"] = json!(NOW - 900_000);
    let board = board_with(&json!([remote_task(61, "revise", &job, &Value::Null)]));
    let summary = queue_with_board(&board, &json!([]), NOW);
    assert_eq!(summary.act_count, 1, "{:?}", summary.items);
    let item = &summary.items[0];
    assert_eq!(item.key, "task_stall:61");
    let super::actions::ActionSubject::TaskStall {
        task,
        task_state,
        job,
        job_state,
        reason,
        node,
    } = &item.subject
    else {
        panic!("not a task stall: {:?}", item.subject);
    };
    assert_eq!(*task, 61);
    assert_eq!(task_state, "revise");
    assert_eq!(job, "job_r61");
    assert_eq!(job_state, "dead_letter");
    assert_eq!(node.as_deref(), Some("node-a"));
    assert_eq!(
        reason,
        "its remote job is dead-lettered and no successor job is planned"
    );
    assert_eq!(item.since_ms, Some(NOW - 900_000));
    assert_eq!(
        item.capability,
        super::actions::ActionCapability::ReadOnly {
            command: "spawn task restart --id 61".to_string()
        }
    );
}

/// #729: the `/api/missions` annotation and Home's stall reading agree on
/// the same ledger rows — the same snapshot gives a dead-lettered rework
/// task an action and a beating gate no action.
#[test]
fn the_board_annotation_and_the_home_stalls_read_the_same_ledger_rows() {
    let mut board = json!({"missions": [{
        "id": 7, "mission_name": "Remote", "state": "active", "halted": null,
        "tasks": [
            {"id": 61, "state": "revise", "agent_id": "agent_worker_61"},
            {"id": 62, "state": "reported", "agent_id": "agent_worker_62"},
        ],
    }], "residents": [], "holds": []});
    crate::serve::with_task_jobs(
        &mut board,
        &json!([
            {"task": 61, "kind": "agent",
             "job": "job_61", "state": "dead_letter", "attempts": 1, "max_attempts": 2,
             "node": "node-a", "enqueued_at_ms": NOW - 7_200_000, "leased_at_ms": NOW - 7_000_000,
             "lease_expires_ms": null, "grace_until_ms": null, "queue_deadline_ms": null,
             "finished_at_ms": NOW - 900_000, "timeout_ms": 14_400_000},
            {"task": 62, "kind": "gate",
             "job": "job_62", "state": "leased", "attempts": 1, "max_attempts": 1,
             "node": "node-b", "enqueued_at_ms": NOW - 600_000, "leased_at_ms": NOW - 300_000,
             "lease_expires_ms": NOW + 120_000, "grace_until_ms": null,
             "queue_deadline_ms": null, "finished_at_ms": null, "timeout_ms": 7_200_000},
        ]),
    );
    let summary = queue_with_board(&board, &json!([]), NOW);
    assert_eq!(summary.act_count, 1, "{:?}", summary.items);
    assert_eq!(summary.items[0].key, "task_stall:61");
    assert!(matches!(
        &summary.items[0].subject,
        super::actions::ActionSubject::TaskStall {
            task: 61, job_state, job, ..
        } if job_state == "dead_letter" && job == "job_61"
    ));
}

/// #729 case 2: a gate job whose lease still beats is work in progress, not
/// a stall; the same job with an expired lease shows again.
#[test]
fn a_live_gate_lease_is_processing_and_an_expired_one_is_a_stall() {
    let alert = json!([{
        "key": "task_gate_wait_stalled:62:1799", "kind": "task_gate_wait_stalled",
        "subject": "task #62", "state": "open", "text": "gate waited too long",
        "fired_at_ms": NOW - 60_000,
        "evidence": {"task": 62, "command": "spawn task restart --id 62"},
    }]);
    let gate = ledger_job("job_g62", "leased", Some("node-b"));
    let board = board_with(&json!([remote_task(62, "reported", &Value::Null, &gate)]));
    assert!(
        queue_with_board(&board, &alert, NOW).items.is_empty(),
        "a beating gate lease is processing, not a stall"
    );

    // Its lease stopped beating: the alert applies and the task shows once.
    let mut expired = gate;
    expired["lease_expires_ms"] = json!(NOW - 1_000);
    let board = board_with(&json!([remote_task(
        62,
        "reported",
        &Value::Null,
        &expired
    )]));
    let summary = queue_with_board(&board, &alert, NOW);
    assert_eq!(summary.act_count, 1);
    assert_eq!(summary.items[0].key, "alert:task_gate_wait_stalled:62:1799");
    assert_eq!(
        summary.items[0].subject,
        super::actions::ActionSubject::Alert {
            alert_key: "task_gate_wait_stalled:62:1799".to_string(),
            alert_kind: "task_gate_wait_stalled".to_string(),
            subject: "task #62".to_string(),
            text: "gate waited too long".to_string(),
            verdict: None,
        }
    );

    // With no alert left, the ledger still says the lease expired.
    let summary = queue_with_board(&board, &json!([]), NOW);
    assert_eq!(summary.act_count, 1);
    assert!(matches!(
        summary.items[0].subject,
        super::actions::ActionSubject::TaskStall { task: 62, .. }
    ));
}

/// #729: a new attempt that took the task over makes the old dead letter
/// history; when the new attempt misses its queue deadline, the stall shows
/// again — one item for the one task.
#[test]
fn a_new_attempt_supersedes_the_old_dead_letter_and_its_missed_deadline_shows_again() {
    let old = json!([{
        "key": "remote_agent_dead:job_old", "kind": "remote_agent_dead_letter",
        "subject": "task #63", "state": "open", "text": "old attempt died",
        "fired_at_ms": NOW - 3_600_000,
        "evidence": {"task": 63, "job_id": "job_old", "command": "spawn task restart --id 63"},
    }]);
    let mut retry = ledger_job("job_new", "queued", None);
    retry["leased_at_ms"] = Value::Null;
    retry["lease_expires_ms"] = Value::Null;
    retry["queue_deadline_ms"] = json!(NOW + 300_000);
    let board = board_with(&json!([remote_task(63, "delivered", &retry, &Value::Null)]));
    assert!(
        queue_with_board(&board, &old, NOW).items.is_empty(),
        "the old dead letter is superseded and the retry is not due yet"
    );

    retry["queue_deadline_ms"] = json!(NOW - 1_000);
    let board = board_with(&json!([remote_task(63, "delivered", &retry, &Value::Null)]));
    let summary = queue_with_board(&board, &old, NOW);
    assert_eq!(
        summary.act_count, 1,
        "one task, one action: {:?}",
        summary.items
    );
    assert_eq!(summary.items[0].key, "task_stall:63");
}

/// #729 counterexamples: a paused or halted mission's task, a cancelled or
/// landed task, and a dead letter beaten by a fresh running attempt are not
/// stalls.
#[test]
fn paused_halted_terminal_and_running_tasks_are_not_stalls() {
    let mut dead = ledger_job("job_64", "dead_letter", Some("node-c"));
    dead["finished_at_ms"] = json!(NOW - 10_000);
    let board = json!({
        "missions": [
            {"id": 7, "state": "active", "halted": null,
             "paused": {"event_id": 5, "at_ms": NOW - 1_000},
             "tasks": [remote_task(64, "delivered", &dead, &Value::Null)]},
            {"id": 8, "state": "done", "halted": null,
             "tasks": [remote_task(66, "cancelled", &dead, &Value::Null)]},
            {"id": 9, "state": "active", "halted": "floor",
             "tasks": [remote_task(65, "delivered", &dead, &Value::Null)]},
            {"id": 10, "state": "active", "halted": null,
             "tasks": [remote_task(67, "landed", &dead, &Value::Null)]},
            {"id": 11, "state": "active", "halted": null,
             "tasks": [remote_task(68, "delivered",
                                   &ledger_job("job_68", "leased", Some("node-d")), &Value::Null)]},
        ],
        "residents": [], "holds": [],
    });
    let summary = queue_with_board(&board, &json!([]), NOW);
    // The halted mission's own resume row is its one item; none of the tasks
    // is a stall.
    let stalls: Vec<_> = summary
        .items
        .iter()
        .filter(|item| {
            matches!(
                item.subject,
                super::actions::ActionSubject::TaskStall { .. }
            )
        })
        .collect();
    assert!(
        stalls.is_empty(),
        "no stall for paused, halted, terminal or running work: {:?}",
        summary.items
    );
}

/// #729: two stall alerts about one task count as one owner action, and the
/// supervisor being online does not hide either.
#[test]
fn task_stall_actions_are_deduplicated_per_task_even_with_a_live_supervisor() {
    let alerts = json!([
        {"key": "remote_agent_dead:job_70", "kind": "remote_agent_dead_letter",
         "subject": "task #70", "state": "open", "text": "dead",
         "fired_at_ms": NOW - 60_000,
         "evidence": {"task": 70, "job_id": "job_70", "command": "spawn task restart --id 70"}},
        {"key": "task_revise_stalled:70:1799", "kind": "task_revise_stalled",
         "subject": "task #70", "state": "open", "text": "stalled",
         "fired_at_ms": NOW - 30_000,
         "evidence": {"task": 70, "command": "spawn task restart --id 70"}},
    ]);
    let board = board_with(&json!([remote_task(
        70,
        "delivered",
        &ledger_job("job_70", "dead_letter", Some("node-e")),
        &Value::Null
    )]));
    let mut sup = row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &working(),
    );
    sup["judgement"] = json!({"stuck": 0.05, "state": "WORKING"});
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &[sup],
        attention: None,
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: None,
        now: NOW,
    });
    assert_eq!(summary.act_count, 1, "{:?}", summary.items);
    assert_eq!(summary.items[0].key, "alert:remote_agent_dead:job_70");
}

/// #620: the bucket is the server's: unmarked or woken by a newer event or
/// a passed snooze is active; else settled or snoozed as the owner marked.
#[test]
fn attention_bucket_wakes_on_a_newer_event_and_a_passed_snooze() {
    use super::actions::{AttentionBucket, bucket};
    use spawn_postgres::TriageMark;
    let settled = TriageMark::Settled { at_ms: NOW };
    let snoozed = TriageMark::Snoozed {
        at_ms: NOW,
        until_ms: NOW + 60_000,
    };
    assert_eq!(bucket(Some(NOW), None, NOW), AttentionBucket::Active {});
    assert_eq!(
        bucket(Some(NOW - 1), Some(&settled), NOW + 1),
        AttentionBucket::Settled { settled_at_ms: NOW }
    );
    // An item of unknown age stays as the owner marked it.
    assert_eq!(
        bucket(None, Some(&settled), NOW + 1),
        AttentionBucket::Settled { settled_at_ms: NOW }
    );
    // A newer approval, failure or message wakes a settled or snoozed item.
    assert_eq!(
        bucket(Some(NOW + 1), Some(&settled), NOW + 2),
        AttentionBucket::Active {}
    );
    assert_eq!(
        bucket(Some(NOW + 1), Some(&snoozed), NOW + 2),
        AttentionBucket::Active {}
    );
    assert_eq!(
        bucket(Some(NOW - 1), Some(&snoozed), NOW + 59_999),
        AttentionBucket::Snoozed {
            wake_at_ms: NOW + 60_000
        }
    );
    // The database's clock passes the snooze: active again.
    assert_eq!(
        bucket(Some(NOW - 1), Some(&snoozed), NOW + 60_000),
        AttentionBucket::Active {}
    );
    assert_eq!(
        serde_json::to_value([
            AttentionBucket::Active {},
            AttentionBucket::Snoozed { wake_at_ms: 7 },
            AttentionBucket::Settled { settled_at_ms: 3 },
        ])
        .expect("json"),
        json!([{"kind": "active"}, {"kind": "snoozed", "wake_at_ms": 7},
               {"kind": "settled", "settled_at_ms": 3}])
    );
}

/// #620: Home buckets each item by the stored triage, and counts (and
/// asks the owner for) the active ones only; an unread triage fails open.
#[test]
fn home_buckets_items_by_the_triage_and_counts_only_active_ones() {
    use spawn_postgres::{TriageMark, TriageMarks};
    let mut input = inputs(json!([]));
    input.attention = Ok(json!({
        "pending": [
            {"session_id": "session_w1", "agent_id": "agent_w1", "why": "stalled",
             "line": "task #21 has not moved", "tag": "t1", "since_ms": NOW - 500},
            {"session_id": "session_w2", "agent_id": "agent_w2", "why": "stalled",
             "line": "task #22 has not moved", "tag": "t2", "since_ms": NOW - 400},
        ],
        "told": [], "holds": [], "supervisor": null,
    }));
    let before = build(&input);
    let keys: Vec<String> = before
        .action_required
        .items
        .iter()
        .map(|item| item.key.clone())
        .collect();
    assert_eq!(keys.len(), 2);
    assert_eq!(before.action_required.act_count, 2);
    let mut marks = TriageMarks {
        now_ms: NOW,
        ..TriageMarks::default()
    };
    marks
        .marks
        .insert(keys[0].clone(), TriageMark::Settled { at_ms: NOW - 100 });
    // Snoozed before its event: the event is newer, so it wakes.
    marks.marks.insert(
        keys[1].clone(),
        TriageMark::Snoozed {
            at_ms: NOW - 450,
            until_ms: NOW + 1,
        },
    );
    input.triage = Ok(marks);
    let home = build(&input);
    let json = serde_json::to_value(&home.action_required).expect("json");
    assert_eq!(
        json["items"][0]["attention"],
        json!({"kind": "settled", "settled_at_ms": NOW - 100})
    );
    assert_eq!(json["items"][1]["attention"], json!({"kind": "active"}));
    assert_eq!(home.action_required.act_count, 1);
    assert!(
        home.system_status.reasons.iter().any(
            |reason| matches!(reason, HealthReason::HumanActionNeeded { count } if *count == 1)
        )
    );
    input.triage = Err("no triage".to_string());
    let open = build(&input);
    assert_eq!(open.action_required.act_count, 2);
    assert!(
        open.freshness
            .incomplete
            .iter()
            .any(|failed| failed.source == HomeSource::Attention)
    );
}

// ---------------------------------------------------------------------------
// Stale mission/source moot filters & supervisor-first alert routing backstop

#[test]
fn stale_mission_halted_and_source_main_red_alerts_are_moot_on_home() {
    let old_main = "1111111111111111111111111111111111111111";
    let new_main = "2222222222222222222222222222222222222222";
    let matching_main = "3333333333333333333333333333333333333333";
    let board = json!({
        "missions": [
            {"id": 10, "state": "active", "halted": null, "sources": ["/srv/a"], "baseline": new_main, "tasks": []},
            {"id": 11, "state": "done", "halted": null, "sources": ["/srv/b"], "baseline": null, "tasks": []},
            {"id": 12, "state": "active", "halted": "three rejections", "sources": ["/srv/c"], "baseline": matching_main, "tasks": []},
            {"id": 13, "state": "active", "halted": null, "sources": ["/srv/d"], "baseline": null, "tasks": []},
        ],
        "residents": [],
        "holds": [],
    });
    let alerts = json!([
        // Un-halted active mission 10 -> moot.
        {"key": "mission_halted:10:1", "kind": "mission_halted", "subject": "mission #10",
         "state": "open", "text": "stale halt", "fired_at_ms": NOW - 5_000, "evidence": {"mission": 10}},
        // Closed mission 11 -> moot.
        {"key": "mission_halted:11:2", "kind": "mission_halted", "subject": "mission #11",
         "state": "open", "text": "closed halt", "fired_at_ms": NOW - 5_000, "evidence": {}},
        // Genuinely halted mission 12 -> handled by halted:12 row, not moot.
        {"key": "mission_halted:12:3", "kind": "mission_halted", "subject": "mission #12",
         "state": "open", "text": "active halt", "fired_at_ms": NOW - 5_000, "evidence": {"mission": 12}},
        // Mission 99 absent from board -> conservatively shown.
        {"key": "mission_halted:99:4", "kind": "mission_halted", "subject": "mission #99",
         "state": "open", "text": "off-page halt", "fired_at_ms": NOW - 5_000, "evidence": {}},
        // /srv/a moved to new_main -> old_main source_main_red is moot.
        {"key": "source_main_red:/srv/a:check:1", "kind": "source_main_red", "subject": "/srv/a",
         "state": "open", "text": "old red", "fired_at_ms": NOW - 5_000,
         "evidence": {"source": "/srv/a", "main": old_main}},
        // /srv/c still has baseline == matching_main (8-char prefix match) -> kept!
        {"key": "source_main_red:/srv/c:check:2", "kind": "source_main_red", "subject": "/srv/c",
         "state": "open", "text": "still red", "fired_at_ms": NOW - 4_000,
         "evidence": {"source": "/srv/c", "main": "33333333"}},
        // /srv/d has baseline null -> conservatively kept!
        {"key": "source_main_red:/srv/d:check:3", "kind": "source_main_red", "subject": "/srv/d",
         "state": "open", "text": "unanchored red", "fired_at_ms": NOW - 3_000,
         "evidence": {"source": "/srv/d", "main": old_main}},
    ]);

    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &[],
        attention: None,
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: None,
        now: NOW,
    });
    let keys: Vec<&str> = summary.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "alert:mission_halted:99:4",
            "alert:source_main_red:/srv/c:check:2",
            "alert:source_main_red:/srv/d:check:3",
            "halted:12",
        ]
    );
    // Conservative when board is None: neither mission_halted nor source_main_red is suppressed.
    let no_board = queue_with_alerts(&alerts);
    assert_eq!(no_board.items.len(), 7);
}

fn op_alert_fixture(
    key: &str,
    kind: &str,
    subject: &str,
    fired_at_ms: i64,
    evidence: &Value,
) -> Value {
    json!({
        "key": key,
        "kind": kind,
        "subject": subject,
        "state": "open",
        "text": format!("{kind} on {subject}"),
        "fired_at_ms": fired_at_ms,
        "evidence": evidence,
    })
}

fn operational_and_kept_alerts_fixture() -> Value {
    json!([
        op_alert_fixture(
            "k1",
            "source_main_red",
            "/srv/s",
            NOW - 60_000,
            &json!({"source": "/srv/s"})
        ),
        op_alert_fixture(
            "k2",
            "host_fault_streak",
            "mission #1",
            NOW - 60_000,
            &json!({"count": 9})
        ),
        op_alert_fixture(
            "k3",
            "task_stalled",
            "task #1",
            NOW - 60_000,
            &json!({"command": "spawn task restart --id 1"})
        ),
        op_alert_fixture(
            "k4",
            "task_revise_stalled",
            "task #2",
            NOW - 60_000,
            &json!({"command": "spawn task restart --id 2"})
        ),
        op_alert_fixture(
            "k5",
            "task_gate_wait_stalled",
            "task #3",
            NOW - 60_000,
            &json!({"command": "spawn task restart --id 3"})
        ),
        op_alert_fixture(
            "k6",
            "task_undelivered",
            "task #4",
            NOW - 60_000,
            &json!({})
        ),
        op_alert_fixture(
            "k7",
            "task_parked",
            "task #5",
            NOW - 60_000,
            &json!({"command": "spawn task release --id 5"})
        ),
        op_alert_fixture(
            "k8",
            "controller_behind",
            "mission #2",
            NOW - 60_000,
            &json!({})
        ),
        op_alert_fixture(
            "k9",
            "remote_agent_dead_letter",
            "task #6",
            NOW - 60_000,
            &json!({"command": "spawn task restart --id 6"})
        ),
        op_alert_fixture(
            "k10",
            "remote_agent_unreported",
            "task #7",
            NOW - 60_000,
            &json!({"command": "spawn task restart --id 7"})
        ),
        op_alert_fixture(
            "k11",
            "remote_queue_admission_blocked",
            "task #8",
            NOW - 60_000,
            &json!({"command": "spawn node list"})
        ),
        op_alert_fixture("keep1", "drill_failed", "drill", NOW - 60_000, &json!({})),
        op_alert_fixture(
            "keep2",
            "backup_budget",
            "r2",
            NOW - 60_000,
            &json!({"command": "spawn backup prune"})
        ),
        op_alert_fixture(
            "keep3",
            "mission_halted",
            "mission #9",
            NOW - 60_000,
            &json!({})
        ),
        op_alert_fixture("keep4", "server_error", "serve", NOW - 60_000, &json!({})),
    ])
}

fn action_keys(rows: &[Value], alerts: &Value, attention: Option<&Value>) -> Vec<String> {
    super::actions::action_required(&super::actions::Sources {
        rows,
        attention,
        board: None,
        alerts: Some(alerts),
        approvals: None,
        now: NOW,
    })
    .items
    .into_iter()
    .map(|i| i.key)
    .collect()
}

#[test]
fn supervisor_first_routing_hides_operational_alerts_when_healthy_and_escalates_on_faults() {
    use super::actions::{ALL_ALERT_KINDS, SUPERVISOR_FIRST_ALERT_KINDS};

    for kind in SUPERVISOR_FIRST_ALERT_KINDS {
        assert!(ALL_ALERT_KINDS.contains(&kind), "{kind} in ALL_ALERT_KINDS");
    }
    assert_eq!(
        SUPERVISOR_FIRST_ALERT_KINDS,
        crate::dispatch::digest::SUPERVISOR_FIRST_ALERT_KINDS
    );

    let op_alerts = operational_and_kept_alerts_fixture();
    let mut healthy_sup = row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &working(),
    );
    healthy_sup["judgement"] = json!({"stuck": 0.05, "state": "WORKING"});
    let attention = json!({
        "supervisor": {
            "session_id": "session_supervisor",
            "agent_id": "agent_supervisor",
            "execution_id": "exec_session_supervisor",
            "question": {"text": "Deploy?", "human": {"text": "Deploy now?"}, "asked_at_ms": NOW - 5_000},
        },
        "pending": [
            {"session_id": "host", "agent_id": null, "why": "operational alert",
             "line": "[controller_behind] mission #2", "tag": "host op-alert-1-deadbeef", "since_ms": NOW - 10_000},
        ],
        "told": [],
        "holds": [],
    });
    // #729: a live supervisor does not hide a task stall. Its presence may
    // be working a red main, a host-fault streak or a landing behind a
    // deploy, but a dead-lettered, stalled, undelivered or gate-waiting task
    // still needs the owner's decision visible.
    assert_eq!(
        action_keys(&[healthy_sup.clone()], &op_alerts, Some(&attention)),
        [
            "alert:k3",
            "alert:k4",
            "alert:k5",
            "alert:k6",
            "alert:k9",
            "alert:k10",
            "alert:keep1",
            "alert:keep2",
            "alert:keep3",
            "alert:keep4",
            "question"
        ]
    );

    // Supervisor missing / ended / unreachable / JEV stuck -> escalates all 11 operational alerts.
    assert_eq!(action_keys(&[], &op_alerts, None).len(), 15);
    let ended_sup = row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &json!({"kind": "ended", "at_ms": NOW, "end": {"how": "exited"}}),
    );
    assert_eq!(action_keys(&[ended_sup], &op_alerts, None).len(), 15);
    let mut unreachable_sup = healthy_sup.clone();
    unreachable_sup["status"] = json!({"kind": "unreachable", "since_ms": NOW - 1_000});
    assert_eq!(action_keys(&[unreachable_sup], &op_alerts, None).len(), 15);

    let mut jev_stuck_sup = healthy_sup;
    jev_stuck_sup["judgement"] = json!({"stuck": 0.5});
    assert_eq!(action_keys(&[jev_stuck_sup], &op_alerts, None).len(), 15);
}

#[test]
fn supervisor_first_routing_escalates_on_supervisor_stuck_alert_judge_down_and_caps() {
    use super::actions::{SUPERVISOR_ESCALATION_WINDOW_MS, SUPERVISOR_HOST_FAULT_STREAK_CAP};

    let op_alerts = operational_and_kept_alerts_fixture();
    let mut healthy_sup = row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &working(),
    );
    healthy_sup["judgement"] = json!({"stuck": 0.05, "state": "WORKING"});

    // Open non-stale agent_stuck for session_supervisor escalates; stale agent_stuck does not.
    let mut with_sup_stuck = op_alerts.as_array().unwrap().clone();
    with_sup_stuck.push(op_alert_fixture(
        "sup_stuck",
        "agent_stuck",
        "session_supervisor",
        NOW - 30_000,
        &json!({}),
    ));
    assert_eq!(
        action_keys(
            &[healthy_sup.clone()],
            &Value::Array(with_sup_stuck.clone()),
            None
        )
        .len(),
        16
    );
    let mut rejudged_sup = healthy_sup.clone();
    rejudged_sup["judged_at_ms"] = json!(NOW - 10_000);
    rejudged_sup["judgement"] = json!({"stuck": Value::Null, "state": "WORKING"});
    assert_eq!(
        action_keys(&[rejudged_sup], &Value::Array(with_sup_stuck), None),
        [
            "alert:k3",
            "alert:k4",
            "alert:k5",
            "alert:k6",
            "alert:k9",
            "alert:k10",
            "alert:keep1",
            "alert:keep2",
            "alert:keep3",
            "alert:keep4"
        ]
    );

    // Open judge_down escalates operational alerts to Home.
    let mut with_judge_down = op_alerts.as_array().unwrap().clone();
    with_judge_down.push(op_alert_fixture(
        "jdown",
        "judge_down",
        "jev",
        NOW - 30_000,
        &json!({}),
    ));
    assert_eq!(
        action_keys(&[healthy_sup.clone()], &Value::Array(with_judge_down), None).len(),
        16
    );

    // 4h window backstop, host_fault_streak 10-cycle cap, and missing fired_at_ms fail-open.
    let backstop_alerts = json!([
        op_alert_fixture(
            "age_under",
            "controller_behind",
            "mission #1",
            NOW - SUPERVISOR_ESCALATION_WINDOW_MS + 1,
            &json!({})
        ),
        op_alert_fixture(
            "age_exact",
            "controller_behind",
            "mission #2",
            NOW - SUPERVISOR_ESCALATION_WINDOW_MS,
            &json!({})
        ),
        op_alert_fixture(
            "streak_under",
            "host_fault_streak",
            "mission #3",
            NOW - 1_000,
            &json!({"count": SUPERVISOR_HOST_FAULT_STREAK_CAP - 1})
        ),
        op_alert_fixture(
            "streak_cap",
            "host_fault_streak",
            "mission #4",
            NOW - 1_000,
            &json!({"count": SUPERVISOR_HOST_FAULT_STREAK_CAP})
        ),
        op_alert_fixture(
            "streak_absent",
            "host_fault_streak",
            "mission #5",
            NOW - 1_000,
            &json!({})
        ),
        json!({"key": "no_fired_at", "kind": "controller_behind", "subject": "mission #6", "state": "open", "text": "missing ts", "evidence": {}}),
    ]);
    assert_eq!(
        action_keys(&[healthy_sup], &backstop_alerts, None),
        ["alert:age_exact", "alert:streak_cap", "alert:no_fired_at"]
    );
}

// ---------------------------------------------------------------------------
// Remote agents and the supervisor's own reminders

/// A worker leased on a node has no local fleet row: the answer counts it
/// as a running worker (with its node and engine/model in its label, its
/// lease as its `since_ms`, and the task it serves), keeps it once when a
/// local row already names its session, and never as a resident.
#[test]
fn a_leased_remote_agent_is_a_running_worker() {
    let mut input = inputs(json!(
        [row("session_w1", "agent_w1", "worker", &working()),]
    ));
    input.missions = Ok(board());
    input.remote_agents = json!([
        {"job_id": "job_remote_1", "session_id": "session_remote_1", "agent_id": "agent_remote_1",
         "node": "n252", "engine": "claude", "model": "opus-4.5",
         "leased_at_ms": NOW - 60_000, "mission_id": 4, "task_id": 22},
        // The same session a local row names: that agent already, not two.
        {"job_id": "job_remote_2", "session_id": "session_w1", "agent_id": "agent_w1",
         "node": "n199", "engine": "codex", "model": null,
         "leased_at_ms": NOW - 30_000, "mission_id": null, "task_id": null},
    ]);
    let answer = serde_json::to_value(build(&input)).expect("the answer");
    assert_eq!(
        answer["agents"]["running"],
        json!(2),
        "{}",
        answer["agents"]
    );
    assert_eq!(answer["agents"]["total"], json!(2));
    let items = answer["agents"]["items"].as_array().expect("items");
    assert_eq!(
        items
            .iter()
            .filter(|item| item["session_id"] == json!("session_w1"))
            .count(),
        1,
        "a local row and a job of its session are one agent"
    );
    let remote = items
        .iter()
        .find(|item| item["session_id"] == json!("session_remote_1"))
        .expect("the remote worker");
    assert_eq!(remote["role"], json!({"kind": "worker"}));
    assert_eq!(remote["bucket"], json!("running"));
    assert_eq!(remote["since_ms"], json!(NOW - 60_000));
    assert_eq!(remote["label"], json!("n252 · claude/opus-4.5"));
    assert_eq!(remote["task"]["task_id"], json!(22));
    assert_eq!(remote["task"]["mission_name"], json!("Mission 4"));
}

/// #748: a resident whose LOCAL row is ended/never-started while its task
/// runs on a node is overlaid with the remote reality. The real agent id
/// comes from the mission task (the job spec does not carry it), the role is
/// `resident` with the registered name, the mission/task names are real and
/// the deep-link session stays the fleet row's canonical id.
#[test]
fn a_remote_job_overlays_the_ended_local_resident() {
    let mut ended = row(
        "session_resident_langlogic",
        "agent_resident_langlogic",
        "worker",
        &json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}}),
    );
    ended["live"] = json!(false);
    let mut input = inputs(json!([ended]));
    input.missions = Ok(json!({"missions": [], "residents": [], "holds": []}));
    input.remote_agents = json!([{
        "job_id": "agent-2f6164753acc-4b00wgps",
        "state": "leased",
        "session_id": "agent-2f6164753acc-4b00wgps",
        "agent_id": "agent_resident_langlogic",
        "node": "n252", "engine": "claude", "model": "claude-opus-5-5",
        "leased_at_ms": NOW - 120_000, "enqueued_at_ms": NOW - 180_000,
        "mission_id": 5, "task_id": 97,
        "task_kind": "resident", "task_state": "delivered",
        "task_brief": "Objective 3: Ship live agent visibility\nMerge remote jobs into Fleet.",
        "task_objective": 3,
        "mission_text": "Langlogic: live remote agent attribution",
        "mission_sources": ["spawn"],
        "resident_name": "langlogic",
    }]);
    let answer = serde_json::to_value(build(&input)).expect("the answer");
    let agents = &answer["agents"];
    assert_eq!(agents["total"], json!(1), "{agents}");
    assert_eq!(agents["running"], json!(1));
    assert_eq!(agents["queued"], json!(0));
    let item = &agents["items"][0];
    assert_eq!(
        item["session_id"],
        json!("session_resident_langlogic"),
        "the click target must stay the fleet row's session"
    );
    assert_eq!(item["agent_id"], json!("agent_resident_langlogic"));
    assert_eq!(
        item["role"],
        json!({"kind": "resident", "name": "langlogic"})
    );
    assert_eq!(item["bucket"], json!("running"));
    assert_eq!(item["since_ms"], json!(NOW - 120_000));
    assert_eq!(item["task"]["task_id"], json!(97));
    assert_eq!(item["task"]["mission_name"], json!("Spawn Langlogic"));
    assert_eq!(item["task"]["title"], json!("Ship live agent visibility"));
    assert_eq!(item["task"]["state_label"], json!("running on a node"));
    assert_eq!(item["remote"]["state"], json!("leased"));
    assert_eq!(item["remote"]["node"], json!("n252"));
    assert_eq!(item["remote"]["engine"], json!("claude"));
    assert_eq!(item["remote"]["model"], json!("claude-opus-5-5"));
    assert_eq!(
        item["remote"]["job_id"],
        json!("agent-2f6164753acc-4b00wgps")
    );
}

/// #748: a `queued` remote job with no local row is its own active work
/// thread in the `queued` bucket, with the real temp-worker agent id and
/// task title; it is not counted running.
#[test]
fn a_queued_remote_worker_is_a_queued_thread_with_real_identity() {
    let mut input = inputs(json!([]));
    input.missions = Ok(json!({"missions": [], "residents": [], "holds": []}));
    input.remote_agents = json!([{
        "job_id": "agent-worker-green-95",
        "state": "queued",
        "session_id": "agent_worker_main_green_reflink_95",
        "agent_id": "agent_worker_main_green_reflink_95",
        "node": null, "engine": "claude", "model": "claude-opus-5-5",
        "leased_at_ms": null, "enqueued_at_ms": NOW - 30_000,
        "mission_id": 1, "task_id": 95,
        "task_kind": "ephemeral", "task_state": "assigned",
        "task_brief": "Goal: green reflink worker\nRun the reflink batch.",
        "task_objective": null,
        "mission_text": "Mission one",
        "mission_sources": [],
        "resident_name": null,
    }]);
    let answer = serde_json::to_value(build(&input)).expect("the answer");
    let agents = &answer["agents"];
    assert_eq!(agents["total"], json!(1));
    assert_eq!(agents["queued"], json!(1));
    assert_eq!(agents["running"], json!(0));
    let item = &agents["items"][0];
    assert_eq!(
        item["agent_id"],
        json!("agent_worker_main_green_reflink_95")
    );
    assert_eq!(
        item["session_id"],
        json!("agent_worker_main_green_reflink_95")
    );
    assert_eq!(item["role"], json!({"kind": "worker"}));
    assert_eq!(item["bucket"], json!("queued"));
    assert_eq!(item["task"]["title"], json!("Green reflink worker"));
    assert_eq!(item["task"]["state_label"], json!("queued for a node"));
    assert_eq!(item["remote"]["state"], json!("queued"));
    assert!(item["remote"]["node"].is_null());
}

/// #748: a live local row matching a remote job stays the local truth and is
/// not overlaid or duplicated; a stale row the job names is overlaid in
/// place rather than appended beside the agent.
#[test]
fn remote_merge_keeps_live_rows_and_overlays_only_stale_ones() {
    let mut live = row("session_live", "agent_live", "worker", &working());
    live["live"] = json!(true);
    let mut stale = row(
        "session_stale",
        "agent_stale",
        "worker",
        &json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}}),
    );
    stale["live"] = json!(false);
    let mut rows = vec![live, stale];
    let jobs = json!([
        {"job_id": "j-live", "state": "leased", "agent_id": "agent_live",
         "session_id": "session_live", "node": "n252", "engine": "claude", "model": null,
         "leased_at_ms": NOW - 10_000},
        {"job_id": "j-stale", "state": "leased", "agent_id": "agent_stale",
         "session_id": "session_stale", "node": "n252", "engine": "claude", "model": null,
         "leased_at_ms": NOW - 20_000},
    ]);
    super::fleet::merge_remote_agents(&mut rows, &jobs);
    assert_eq!(rows.len(), 2, "no duplicate appended for matched agents");
    let stale_row = rows
        .iter()
        .find(|r| r["session_id"] == json!("session_stale"))
        .expect("stale row kept");
    assert_eq!(stale_row["status"]["kind"], json!("working"));
    assert_eq!(stale_row["live"], json!(true));
    assert_eq!(stale_row["remote"]["job_id"], json!("j-stale"));
    let live_row = rows
        .iter()
        .find(|r| r["session_id"] == json!("session_live"))
        .expect("live row kept");
    assert!(
        live_row.get("remote").is_none(),
        "a live local row is not overlaid"
    );
}

/// The supervisor's own open reminder (`spawn_follow_ups` for
/// `session_supervisor`) is one of its notes, current and at its due
/// instant; the words its `For the owner:` notes already say are not said
/// twice, and another session's reminder is not the supervisor's.
#[test]
fn a_supervisors_open_reminder_is_one_of_its_notes() {
    use spawn_core::follow_up::{FollowUpId, FollowUpNote, OpenFollowUp};
    use spawn_core::id::SessionId;
    use spawn_core::time::Timestamp;
    let reminder = |id: i64, session: &str, note: &str, due: i64| {
        OpenFollowUp::new(
            FollowUpId::new(id).expect("id"),
            SessionId::new(session).expect("session"),
            format!("key-{id}"),
            Timestamp(due),
            FollowUpNote::new(note).expect("note"),
        )
    };
    let attention = json!({"supervisor": {"question": null, "for_owner": [
        {"text": "deploy ffc9fe7", "at_ms": NOW - 60_000, "current": true, "settled": false,
         "tasks": []},
    ]}});
    let follow_ups = vec![
        reminder(
            1,
            "session_supervisor",
            "watch task 42's gate",
            NOW + 3_600_000,
        ),
        reminder(2, "session_supervisor", "deploy ffc9fe7", NOW + 60_000),
        reminder(3, "session_res_pa", "another session's", NOW + 60_000),
    ];
    let summary = super::fleet::supervisor(&[], Some(&attention), true, NOW, &follow_ups);
    assert_eq!(summary.all_notes_count, 2, "{:?}", summary.all_notes);
    let reminder = &summary.all_notes[0];
    assert_eq!(reminder.text, "watch task 42's gate", "newest due first");
    assert_eq!(reminder.standing, NoteStanding::Current);
    assert_eq!(reminder.at_ms, Some(NOW + 3_600_000));
    assert!(
        summary
            .latest_notes
            .iter()
            .any(|note| note.text == "watch task 42's gate")
    );
}

/// Cascading alerts: a halted or paused mission's own row already says its
/// work waits (its halt/pause item carries the resume), and a mission's
/// open `controller_behind` says why its gate waits, so those missions'
/// task stalls are that item again and are not queued twice; another
/// mission's stall still is.
#[test]
fn a_waiting_or_behind_missions_task_stalls_are_its_own_items() {
    let board = json!({
        "missions": [
            {"id": 4, "mission_name": "Halted", "state": "active", "halted": "3 gate aborts in a row",
             "updated_at_ms": NOW - 9_000, "halt": {"event": 91, "at_ms": NOW - 9_000},
             "paused": null, "tasks": [{"id": 22, "state": "reported"}]},
            {"id": 5, "mission_name": "Paused", "state": "active", "halted": null, "halt": null,
             "paused": {"event_id": 7, "reason": "the owner holds it"},
             "tasks": [{"id": 23, "state": "revise"}]},
            {"id": 6, "mission_name": "Behind", "state": "active", "halted": null, "halt": null,
             "paused": null, "tasks": [{"id": 24, "state": "reported"}]},
            {"id": 7, "mission_name": "Working", "state": "active", "halted": null, "halt": null,
             "paused": null, "tasks": [{"id": 25, "state": "reported"}]},
        ],
        "residents": [],
        "holds": [],
    });
    let stall = |kind: &str, task: i64, mission: i64, at: i64| {
        json!({"key": format!("{kind}:{task}:{at}"), "kind": kind, "subject": format!("task #{task}"),
               "state": "open", "text": "a stall", "fired_at_ms": at,
               "evidence": {"task": task, "mission": mission,
                            "command": format!("spawn task restart --id {task}")}})
    };
    let alerts = json!([
        stall("task_gate_wait_stalled", 22, 4, NOW - 60_000),
        stall("task_revise_stalled", 23, 5, NOW - 50_000),
        stall("task_gate_wait_stalled", 24, 6, NOW - 40_000),
        stall("task_gate_wait_stalled", 25, 7, NOW - 30_000),
        {"key": "controller_behind:6:1", "kind": "controller_behind", "subject": "mission #6",
         "state": "open", "text": "the controller is behind", "fired_at_ms": NOW - 20_000,
         "evidence": {"mission": 6}},
    ]);
    let summary = super::actions::action_required(&super::actions::Sources {
        rows: &[],
        attention: None,
        board: Some(&board),
        alerts: Some(&alerts),
        approvals: None,
        now: NOW,
    });
    let keys: Vec<&str> = summary.items.iter().map(|item| item.key.as_str()).collect();
    for task in [22, 23, 24] {
        assert!(
            !keys.iter().any(|key| key.contains(&format!("{task}:"))),
            "task {task}'s stall is its mission's item: {keys:?}"
        );
    }
    assert!(
        keys.iter().any(|key| key.contains("25:")),
        "a working mission's stall still shows: {keys:?}"
    );
    assert!(
        keys.iter().any(|key| key.contains("controller_behind")),
        "the cause is still shown: {keys:?}"
    );
    assert!(keys.iter().any(|key| key == &"halted:4"), "{keys:?}");
}

#[test]
fn home_projects_authority_across_drivers_and_marks_expired_remote_vouch_unreachable() {
    let remote_auth = json!({
        "node_id": "node-n252", "boot_id": "b1", "lease_epoch": 3, "driver": "remote_sandbox"
    });
    let local_auth = json!({
        "node_id": "orb", "boot_id": "99", "lease_epoch": 7, "driver": "herdr_local"
    });
    let mut remote_row = row(
        "session_resident_langlogic",
        "agent_resident_langlogic",
        "worker",
        &json!({"kind": "working", "since_ms": NOW - 30_000, "authority": remote_auth}),
    );
    remote_row["live"] = json!(true);
    remote_row["watched"] = json!(true);
    remote_row["remote_job_id"] = json!("agent-langlogic-1");
    remote_row["authority"] = remote_auth.clone();

    let mut local_row = row(
        "session_local_1",
        "agent_worker_local",
        "worker",
        &json!({"kind": "working", "since_ms": NOW - 20_000, "authority": local_auth}),
    );
    local_row["live"] = json!(true);
    local_row["watched"] = json!(true);
    local_row["authority"] = local_auth.clone();

    let mut input = inputs(json!([remote_row, local_row]));
    input.missions = Ok(json!({"missions": [], "residents": [], "holds": []}));
    input.remote_agents = json!([
        {
            "job_id": "agent-langlogic-1",
            "state": "leased",
            "session_id": "session_resident_langlogic",
            "agent_id": "agent_resident_langlogic",
            "node": "n252", "engine": "claude", "model": "claude-opus-5-5",
            "leased_at_ms": NOW - 30_000, "enqueued_at_ms": NOW - 40_000,
            "resident_name": "langlogic",
            "as_of_ms": NOW,
            "vouch": {
                "driver": "remote_sandbox",
                "authority": {"node_id": "node-n252", "boot_id": "b1", "lease_epoch": 3},
                "vouched_at_ms": NOW - 2_000,
                "expires_at_ms": NOW + 28_000
            }
        },
        {
            "job_id": "agent-expired-standalone",
            "state": "leased",
            "session_id": null,
            "agent_id": null,
            "node": "n252", "engine": "claude", "model": null,
            "leased_at_ms": NOW - 90_000, "enqueued_at_ms": NOW - 100_000,
            "as_of_ms": NOW,
            "vouch": {
                "driver": "remote_sandbox",
                "authority": {"node_id": "node-n252", "boot_id": "b1", "lease_epoch": 4},
                "vouched_at_ms": NOW - 60_000,
                "expires_at_ms": NOW - 1
            }
        }
    ]);
    let answer = serde_json::to_value(build(&input)).expect("home answer");
    let agents = &answer["agents"];
    assert_eq!(agents["running"], json!(2));
    assert_eq!(agents["unreachable"], json!(1));
    assert_eq!(agents["total"], json!(3));
    let items = agents["items"].as_array().expect("items");
    let langlogic = items
        .iter()
        .find(|i| i["agent_id"] == "agent_resident_langlogic")
        .expect("langlogic");
    assert_eq!(langlogic["bucket"], json!("running"));
    assert_eq!(langlogic["authority"], remote_auth);
    assert_eq!(langlogic["remote"]["node"], json!("n252"));
    let local = items
        .iter()
        .find(|i| i["agent_id"] == "agent_worker_local")
        .expect("local");
    assert_eq!(local["bucket"], json!("running"));
    assert_eq!(local["authority"], local_auth);
    let expired = items
        .iter()
        .find(|i| i["session_id"] == "agent-expired-standalone")
        .expect("expired standalone");
    assert_eq!(expired["bucket"], json!("unreachable"));
}
