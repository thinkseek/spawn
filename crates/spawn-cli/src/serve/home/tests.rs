//! Home read-model contract matrix: cluster topology, supervisor states &
//! notes, agent buckets & always-on, mission progress & stalls, action queue
//! dedup/triage/supervisor-first routing, remote overlay, and Wave S2A
//! cross-driver authority + expired vouch `unreachable`.

use serde_json::{Value, json};

use super::fleet::{
    AgentLiveBucket, AskCode, ClusterTopology, Context, NodeKind, NodeState, NotStartedReason,
    NoteStanding, SupervisorState,
};
use super::test_fixtures::{
    NOW, board, fleet_rows, idle, inputs, queue_with_alerts, remote_board, rich_inputs, row,
    supervisor_with, v1_node, working,
};
use super::{HealthReason, SupervisorDownCause, SystemHealthTone, build};

fn assert_supervisor_and_agents_projection() {
    let active = super::fleet::supervisor(
        &[row(
            "session_supervisor",
            "agent_supervisor",
            "supervisor",
            &working(),
        )],
        None,
        true,
        NOW,
        &[],
    )
    .state;
    assert!(matches!(active, SupervisorState::Active { .. }));
    assert!(matches!(
        supervisor_with(Some(&idle()), None, true),
        SupervisorState::Idle { .. }
    ));
    let asked = json!({"kind": "needs_owner", "since_ms": NOW - 9_000, "ask": {"what": "question", "text": null}});
    let att = json!({"supervisor": {"question": {"text": "Did X.\n\nDeploy?", "human": null}, "for_owner": [
        {"text": "deploy ffc9fe7", "at_ms": NOW - 60_000, "current": true, "settled": false, "tasks": [{"id": 198, "state": "accepted"}]},
        {"text": "said before", "at_ms": NOW - 10_000, "current": false, "settled": false, "tasks": []},
    ]}});
    assert!(matches!(
        supervisor_with(Some(&asked), Some(&att), true),
        SupervisorState::NeedsHuman {
            reason_code: AskCode::Question,
            ..
        }
    ));
    let unreach = supervisor_with(
        Some(&json!({"kind": "unreachable", "since_ms": NOW - 1_000})),
        None,
        true,
    );
    assert_eq!(
        super::fleet::supervisor_reason(&unreach, true),
        Some(HealthReason::SupervisorDown {
            cause: SupervisorDownCause::Unreachable
        })
    );
    assert_eq!(
        supervisor_with(None, None, false),
        SupervisorState::NotStarted {
            reason: NotStartedReason::NotConfigured {}
        }
    );
    let summary = super::fleet::supervisor(&[], Some(&att), true, NOW, &[]);
    assert_eq!(
        (summary.all_notes_count, summary.all_notes[0].standing),
        (2, NoteStanding::Earlier)
    );
    assert_eq!(summary.latest_notes.len(), 1);

    let b = board();
    let ctx = Context::new(Some(&b));
    let agents = super::fleet::agents(&fleet_rows(), &ctx);
    assert_eq!(
        agents.running + agents.idle + agents.waiting_human + agents.unreachable,
        agents.total
    );
    assert_eq!(agents.items[0].bucket, AgentLiveBucket::Running);
}

#[test]
fn home_cluster_topology_supervisor_agents_and_missions_contract() {
    let none = super::super::merge_nodes_with_v1(json!([]), &[], 1_000_000, 0, 30_000, None);
    let c0 = super::fleet::cluster(Some(&none), NOW);
    assert_eq!(c0.topology, ClusterTopology::SingleHost {});
    assert_eq!(
        (c0.nodes.len(), c0.nodes[0].kind),
        (1, NodeKind::ControlPlane)
    );

    let p1 = json!([
        {"name": "legacy-live", "state": "live", "heartbeat": {"at_ms": 999_000}},
        {"name": "legacy-lost", "state": "lost", "heartbeat": null},
    ]);
    let mut lost = v1_node("v1-lost");
    lost.last_beat_ms = Some(1_000_000 - 200_000);
    let mut revoked = v1_node("v1-revoked");
    revoked.status = spawn_postgres::NodeStatus::Revoked;
    let mut pending = v1_node("v1-pending");
    pending.status = spawn_postgres::NodeStatus::Pending;
    let merged = super::super::merge_nodes_with_v1(
        p1,
        &[v1_node("v1-live"), lost, revoked, pending],
        1_000_000,
        0,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    let c = super::fleet::cluster(Some(&merged), NOW);
    assert!(matches!(
        c.topology,
        ClusterTopology::Cluster {
            workers_online: 2,
            workers_offline: 2,
            ..
        }
    ));
    assert!(c.nodes.iter().all(|n| n.name != "v1-revoked"));
    assert_eq!(
        c.nodes
            .iter()
            .find(|n| n.name == "v1-pending")
            .unwrap()
            .state,
        NodeState::Degraded
    );
    assert_eq!(
        super::fleet::cluster(None, NOW).topology,
        ClusterTopology::Unknown {}
    );
    assert!(matches!(
        super::fleet::node_reasons(&c, false)[0],
        HealthReason::NodeOffline { .. }
    ));

    assert_supervisor_and_agents_projection();
}

#[test]
fn home_action_queue_health_tone_triage_and_remote_overlay_contract() {
    let rich = rich_inputs();
    let out = build(&rich);
    assert_ne!(out.system_status.tone, SystemHealthTone::Healthy);
    assert_eq!(
        out.action_required.act_count + out.action_required.know_count,
        out.action_required.items.len()
    );

    let quiet = inputs(json!([row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &idle()
    )]));
    let q_out = build(&quiet);
    assert_eq!(q_out.system_status.tone, SystemHealthTone::Healthy);
    assert!(q_out.system_status.reasons.is_empty());

    let alerts = json!([
        {"key": "drill_failed:ctl:1", "kind": "drill_failed", "subject": "ctl", "state": "open",
         "text": "drill failed", "fired_at_ms": NOW - 1_000, "verdict": "right", "evidence": {}},
        {"key": "unknown_kind:1", "kind": "unknown_kind", "subject": "host", "state": "open",
         "text": "mystery", "fired_at_ms": NOW - 500, "verdict": " ", "evidence": {}},
    ]);
    let q = queue_with_alerts(&alerts);
    let v = serde_json::to_value(&q).unwrap();
    let items = v["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["key"] == "alert:drill_failed:ctl:1"));
    assert!(items.iter().any(|i| i["key"] == "alert:unknown_kind:1"));
    assert!(remote_board()["missions"].is_array());

    let mut rem_in = inputs(json!([]));
    rem_in.remote_agents = json!([{
        "job_id": "agent-q-1", "state": "queued", "session_id": "session_w_q",
        "agent_id": "agent_w_q", "node": null, "engine": "claude", "model": "claude-opus-5-5",
        "leased_at_ms": null, "enqueued_at_ms": NOW - 5_000, "as_of_ms": NOW, "vouch": null
    }]);
    let rem_out: Value = serde_json::to_value(build(&rem_in)).unwrap();
    assert!(
        rem_out["agents"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["session_id"] == "session_w_q")
    );
}

// =========================================================================
// Wave S2A mandatory regression contract (preserved verbatim)
// =========================================================================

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
