use serde_json::{Value, json};

use super::fleet::{
    AgentLiveBucket, AskCode, ClusterTopology, Context, NodeKind, NodeState, NotStartedReason,
    NoteStanding, SupervisorState,
};
use super::test_fixtures::{
    NOW, board, fleet_rows, idle, inputs, remote_board, rich_inputs, row, supervisor_with, v1_node,
    working,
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
    let agents = super::fleet::agents(&fleet_rows(), &Context::new(Some(&b)));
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
    let mut standby = v1_node("v1-standby");
    standby.drained = true;
    standby.last_beat_ms = Some(1_000_000 - 200_000);
    let mut revoked = v1_node("v1-revoked");
    revoked.status = spawn_postgres::NodeStatus::Revoked;
    let mut pending = v1_node("v1-pending");
    pending.status = spawn_postgres::NodeStatus::Pending;
    let merged = super::super::merge_nodes_with_v1(
        p1,
        &[v1_node("v1-live"), lost, standby, revoked, pending],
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
    assert!(
        c.nodes
            .iter()
            .all(|n| n.name != "v1-revoked" && n.name != "v1-standby")
    );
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
    let out = build(rich_inputs());
    assert_ne!(out.system_status.tone, SystemHealthTone::Healthy);
    assert_eq!(
        out.action_required.act_count + out.action_required.know_count,
        out.action_required.items.len()
    );

    let q_out = build(inputs(json!([row(
        "session_supervisor",
        "agent_supervisor",
        "supervisor",
        &idle()
    )])));
    assert_eq!(q_out.system_status.tone, SystemHealthTone::Healthy);
    assert!(q_out.system_status.reasons.is_empty());

    assert!(
        out.system_status
            .reasons
            .iter()
            .any(|r| matches!(r, HealthReason::OutageAlert { .. }))
    );
    assert!(
        !out.action_required
            .items
            .iter()
            .any(|i| i.key.starts_with("alert:"))
    );
    assert!(remote_board()["missions"].is_array());

    let mut rem_in = inputs(json!([]));
    rem_in.remote_agents = json!([{
        "job_id": "agent-q-1", "state": "queued", "session_id": "session_w_q",
        "agent_id": "agent_w_q", "node": null, "engine": "claude", "model": "claude-opus-5-5",
        "leased_at_ms": null, "enqueued_at_ms": NOW - 5_000, "as_of_ms": NOW, "vouch": null
    }]);
    let rem_out: Value = serde_json::to_value(build(rem_in)).unwrap();
    assert!(
        rem_out["agents"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["session_id"] == "session_w_q")
    );
}

#[test]
fn home_projects_authority_across_drivers_and_marks_expired_remote_vouch_unreachable() {
    let remote_auth = json!({"node_id": "node-n252", "boot_id": "b1", "lease_epoch": 3, "driver": "remote_sandbox"});
    let local_auth =
        json!({"node_id": "orb", "boot_id": "99", "lease_epoch": 7, "driver": "herdr_local"});
    let mk_live = |sess: &str, agent: &str, since: i64, auth: &Value, job: Option<&str>| {
        let mut r = row(
            sess,
            agent,
            "worker",
            &json!({"kind": "working", "since_ms": since, "authority": auth}),
        );
        r["live"] = json!(true);
        r["watched"] = json!(true);
        r["authority"] = auth.clone();
        if let Some(j) = job {
            r["remote_job_id"] = json!(j);
        }
        r
    };
    let remote_row = mk_live(
        "session_resident_langlogic",
        "agent_resident_langlogic",
        NOW - 30_000,
        &remote_auth,
        Some("agent-langlogic-1"),
    );
    let local_row = mk_live(
        "session_local_1",
        "agent_worker_local",
        NOW - 20_000,
        &local_auth,
        None,
    );

    let mut input = inputs(json!([remote_row, local_row]));
    input.missions = Ok(json!({"missions": [], "residents": [], "holds": []}));
    input.remote_agents = json!([
        {"job_id": "agent-langlogic-1", "state": "leased", "session_id": "session_resident_langlogic",
         "agent_id": "agent_resident_langlogic", "node": "n252", "engine": "claude",
         "model": "claude-opus-5-5", "leased_at_ms": NOW - 30_000, "enqueued_at_ms": NOW - 40_000,
         "resident_name": "langlogic", "as_of_ms": NOW,
         "vouch": {"driver": "remote_sandbox", "authority": {"node_id": "node-n252", "boot_id": "b1", "lease_epoch": 3},
                   "vouched_at_ms": NOW - 2_000, "expires_at_ms": NOW + 28_000}},
        {"job_id": "agent-expired-standalone", "state": "leased", "session_id": null, "agent_id": null,
         "node": "n252", "engine": "claude", "model": null, "leased_at_ms": NOW - 90_000,
         "enqueued_at_ms": NOW - 100_000, "as_of_ms": NOW,
         "vouch": {"driver": "remote_sandbox", "authority": {"node_id": "node-n252", "boot_id": "b1", "lease_epoch": 4},
                   "vouched_at_ms": NOW - 60_000, "expires_at_ms": NOW - 1}}
    ]);
    let answer = serde_json::to_value(build(input)).expect("home answer");
    let agents = &answer["agents"];
    assert_eq!(
        (&agents["running"], &agents["unreachable"], &agents["total"]),
        (&json!(2), &json!(1), &json!(3))
    );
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
        .expect("expired");
    assert_eq!(expired["bucket"], json!("unreachable"));
}

#[test]
fn host_resources_prefers_real_disk_over_healthy_tmpdir_but_surfaces_low_tmpdir() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let place = |label: &str, free: u64, total: u64, warn: u64| {
        json!({
            "label": label,
            "free_bytes": free,
            "total_bytes": total,
            "warn_bytes": warn,
            "floor_bytes": warn / 2,
        })
    };

    // Healthy 1.9 GiB tmpfs tmpdir + healthy 36 GiB root/workspace -> picks tightest real disk.
    let mut input = inputs(json!([]));
    input.disk = json!([
        place("tmpdir", 1_900_000_000, 1_900_000_000, 475_000_000),
        place("root", 40 * GIB, 49 * GIB, 10 * GIB),
        place("workspace", 36 * GIB, 49 * GIB, 10 * GIB),
    ]);
    let healthy_disk = build(input).system_status.host_resources.disk.unwrap();
    assert_eq!(healthy_disk.label, "workspace");
    assert_eq!(healthy_disk.available_bytes, 36 * GIB);
    assert!(!healthy_disk.low);

    // Genuinely low 0.2 GiB tmpdir + healthy 36 GiB root -> still surfaces low tmpdir!
    let mut input = inputs(json!([]));
    input.disk = json!([
        place("root", 36 * GIB, 49 * GIB, 10 * GIB),
        place("tmpdir", 200_000_000, 1_900_000_000, 475_000_000),
    ]);
    let low_tmpdir = build(input).system_status.host_resources.disk.unwrap();
    assert_eq!(low_tmpdir.label, "tmpdir");
    assert_eq!(low_tmpdir.available_bytes, 200_000_000);
    assert!(low_tmpdir.low);

    // When both tmpdir and root are low, picks the smallest available_bytes among low mounts.
    let mut input = inputs(json!([]));
    input.disk = json!([
        place("root", 1_000_000_000, 49 * GIB, 10 * GIB),
        place("tmpdir", 200_000_000, 1_900_000_000, 475_000_000),
    ]);
    let both_low = build(input).system_status.host_resources.disk.unwrap();
    assert_eq!(both_low.label, "tmpdir");
    assert_eq!(both_low.available_bytes, 200_000_000);
    assert!(both_low.low);

    // Only tmpdir present -> falls back cleanly to tmpdir.
    let mut input = inputs(json!([]));
    input.disk = json!([place("tmpdir", 1_900_000_000, 1_900_000_000, 475_000_000)]);
    let sole_tmpdir = build(input).system_status.host_resources.disk.unwrap();
    assert_eq!(sole_tmpdir.label, "tmpdir");
    assert_eq!(sole_tmpdir.available_bytes, 1_900_000_000);
    assert!(!sole_tmpdir.low);
}

#[test]
fn pending_supervisor_internal_escalations_stay_know_while_owner_escalations_stay_act() {
    use super::actions::{ActionCapability, ActionTone};
    use crate::dispatch::{Why, heading};

    let mut input = inputs(super::test_fixtures::healthy_supervisor());
    input.attention = Ok(json!({
        "pending": [{
            "session_id": "session_resident_ops",
            "agent_id": "agent_resident_ops",
            "why": heading(Why::Human),
            "line": "a human's message could not be delivered (waiting input expired before pane became ready (attempt 16, state Drafted)): check deploy",
            "label": "resident ops · idle",
            "tag": "human-42",
            "since_ms": NOW - 60_000,
        }],
        "told": [],
        "holds": [],
        "supervisor": null,
    }));
    let out = build(input);
    assert_eq!(out.action_required.act_count, 0);
    assert_eq!(out.action_required.know_count, 1);
    assert_eq!(out.system_status.tone, SystemHealthTone::Healthy);
    assert_eq!(out.action_required.items[0].tone, ActionTone::Know);
    assert_eq!(
        out.action_required.items[0].capability,
        ActionCapability::InfoOnly {}
    );

    // Other supervisor bookkeeping pending digests also map to Know, not Act.
    for why in [
        Why::Completed,
        Why::Idle,
        Why::Mission,
        Why::Report,
        Why::Approved,
        Why::DeliveryFailed,
        Why::NudgeFailed,
        Why::ResumeFailed,
        Why::Charter,
        Why::BackgroundJob,
        Why::ObjectiveYielded,
    ] {
        let mut input = inputs(super::test_fixtures::healthy_supervisor());
        input.attention = Ok(json!({
            "pending": [{
                "session_id": "session_w1",
                "agent_id": "agent_w1",
                "why": heading(why),
                "line": "internal digest note",
                "tag": format!("internal-{why:?}"),
                "since_ms": NOW - 30_000,
            }],
            "told": [],
            "holds": [],
            "supervisor": null,
        }));
        let check = build(input);
        assert_eq!(check.action_required.act_count, 0, "why={why:?}");
        assert_eq!(check.action_required.know_count, 1, "why={why:?}");
        assert_eq!(
            check.system_status.tone,
            SystemHealthTone::Healthy,
            "why={why:?}"
        );
    }

    // Owner-actionable pending escalation (`attention`) still stays Act.
    let mut input = inputs(super::test_fixtures::healthy_supervisor());
    input
        .agents
        .as_array_mut()
        .unwrap()
        .push(row("session_w2", "agent_w2", "worker", &idle()));
    input.attention = Ok(json!({
        "pending": [{
            "session_id": "session_w2",
            "agent_id": "agent_w2",
            "why": heading(Why::Attention),
            "line": "needs owner decision on rollout",
            "tag": "attn-7",
            "since_ms": NOW - 30_000,
        }],
        "told": [],
        "holds": [],
        "supervisor": null,
    }));
    let attn = build(input);
    assert_eq!(attn.action_required.act_count, 1);
    assert_eq!(attn.action_required.know_count, 0);
    assert_eq!(attn.system_status.tone, SystemHealthTone::Attention);
    assert_eq!(attn.action_required.items[0].tone, ActionTone::Act);
    assert!(matches!(
        attn.action_required.items[0].capability,
        ActionCapability::InlineText { .. }
    ));
}

#[test]
fn host_ops_digests_do_not_leak_into_inbox() {
    use crate::dispatch::{Why, heading};

    for why in [
        Why::OperationalAlert,
        Why::Disk,
        Why::DiskRecovered,
        Why::GateRoom,
        Why::GateHostFault,
        Why::GateBaseDisagrees,
        Why::MainRed,
        Why::MainGreen,
        Why::SourceAway,
        Why::SourceBack,
        Why::DrainExpired,
    ] {
        let mut input = inputs(super::test_fixtures::healthy_supervisor());
        input.attention = Ok(json!({
            "pending": [{
                "session_id": "host",
                "agent_id": null,
                "why": heading(why),
                "line": "host ops digest",
                "tag": format!("host-{why:?}"),
                "since_ms": NOW - 30_000,
            }],
            "told": [],
            "holds": [],
            "supervisor": null,
        }));
        let check = build(input);
        assert_eq!(check.action_required.act_count, 0, "why={why:?}");
        assert_eq!(check.action_required.know_count, 0, "why={why:?}");
        assert_eq!(
            check.system_status.tone,
            SystemHealthTone::Healthy,
            "why={why:?}"
        );
    }
}

#[test]
fn inbox_partitions_live_decisions_and_diagnostic_alerts() {
    use super::actions::{ActionCapability, OpsHandler};

    let mut rows = super::test_fixtures::healthy_supervisor();
    rows.as_array_mut().unwrap().push(row(
        "session_resident_ops",
        "agent_resident_ops",
        "worker",
        &idle(),
    ));
    let mut input = inputs(rows);
    input.alerts = Ok(json!([
        {"kind":"credential_health","state":"open","subject":"pool","fired_at_ms":NOW - 60_000,"evidence":{"command":"check"}},
        {"kind":"archive_failed","state":"open","key":"archive:1","subject":"disk","fired_at_ms":NOW - 60_000,"text":"archive failed"},
        {"kind":"drill_failed","state":"open","key":"drill:1","subject":"host","fired_at_ms":NOW - 60_000,"text":"drill failed"},
        {"kind":"server_error","state":"open","key":"server_error:1","subject":"control","fired_at_ms":NOW - 60_000,"text":"http 500"},
        {"kind":"unknown","state":"open","subject":"ctl","fired_at_ms":NOW - 60_000},
        {"kind":"mission_idle","state":"open","fired_at_ms":NOW - 60_000},
        {"kind":"disk_low","state":"cleared","fired_at_ms":NOW - 60_000},
        {"kind":"source_main_red","state":"open","key":"main_red:1","fired_at_ms":NOW - 60_000,"text":"main red"},
        {"kind":"command_failed","state":"open","key":"cmd:live","subject":"session_supervisor","fired_event_id":401,"fired_at_ms":NOW - 60_000,"text":"cmd exited 1"}
    ]));
    let home = build(input);
    // Owner-boundary (`credential_health`) and unclassified (`unknown`) surface as OpsAlert (Attention).
    assert_eq!(home.system_status.tone, SystemHealthTone::Attention);
    assert!(home.system_status.reasons.iter().any(|r| matches!(r, HealthReason::OpsAlert { alerts }
        if alerts.iter().map(|a| a.kind.as_str()).collect::<Vec<_>>() == ["credential_health", "unknown"])));
    // Ordinary ops alerts (including command_failed targeting a live session) are auto-handled,
    // never promoted to Inbox Act without an explicit supervisor owner-decision escalation.
    assert_eq!(home.action_required.act_count, 0);
    assert_eq!(home.action_required.items.len(), 0);
    let handled_kinds: Vec<(&str, OpsHandler)> = home
        .system_status
        .ops_handling
        .iter()
        .map(|a| (a.kind.as_str(), a.handler))
        .collect();
    assert_eq!(
        handled_kinds,
        vec![
            ("archive_failed", OpsHandler::OpsResident),
            ("drill_failed", OpsHandler::OpsResident),
            ("server_error", OpsHandler::Supervisor),
            ("source_main_red", OpsHandler::Supervisor),
            ("command_failed", OpsHandler::Supervisor),
        ]
    );

    // Explicit supervisor `For the owner: [ops:<fired_event_id>] ...` promotes ONLY that bound alert to Act.
    let mut escalated = inputs(super::test_fixtures::healthy_supervisor());
    escalated.alerts = Ok(json!([
        {"kind":"server_error","state":"open","key":"server_error:2","subject":"spawn-serve","fired_event_id":777,"fired_at_ms":NOW - 60_000,"text":"500 on /api/x"},
        {"kind":"graft_unhealthy","state":"open","key":"graft:1","subject":"graftd","fired_event_id":778,"fired_at_ms":NOW - 60_000,"text":"graft lag"}
    ]));
    escalated.attention = Ok(json!({
        "pending": [],
        "told": [],
        "holds": [],
        "supervisor": {
            "session_id": "session_supervisor",
            "agent_id": "agent_supervisor",
            "execution_id": "exec_session_supervisor",
            "question": null,
            "for_owner": [
                {"text": "[ops:777] 3 repair cycles failed on /api/x; approve rollback?", "at_ms": NOW - 10_000, "current": true, "settled": false, "tasks": []},
                {"text": "[ops:778] stale note before firing", "at_ms": NOW - 90_000, "current": true, "settled": false, "tasks": []}
            ]
        }
    }));
    let esc_home = build(escalated);
    assert_eq!(esc_home.action_required.act_count, 1);
    assert_eq!(esc_home.action_required.items[0].key, "ops-decision:777");
    assert!(matches!(
        &esc_home.action_required.items[0].capability,
        ActionCapability::InlineText { session_id, .. } if session_id == "session_supervisor"
    ));
    // Alert 777 is now escalated (no longer quietly auto-handling); alert 778 remains in ops_handling.
    assert_eq!(
        esc_home
            .system_status
            .ops_handling
            .iter()
            .map(|a| a.kind.as_str())
            .collect::<Vec<_>>(),
        vec!["graft_unhealthy"]
    );
}

#[test]
fn ordinary_ops_alerts_recover_quietly_never_green_and_escalate_on_boundaries() {
    // 1. Universal default-autonomous ops alerts (including graft_host_alert and brand-new
    // operational kinds) with healthy supervisor -> Recovering (NOT Healthy/green, NOT Attention),
    // zero Inbox Act/Know, full queryable ops_handling state.
    let mut input = inputs(super::test_fixtures::healthy_supervisor());
    input.alerts = Ok(json!([
        {"kind":"server_error","state":"open","key":"se:1","subject":"spawn-serve","fired_event_id":10,"fired_at_ms":NOW - 30_000,"text":"500 on /api/foo"},
        {"kind":"graft_host_alert","state":"open","key":"graft_host_alert:desktop","subject":"desktop","fired_event_id":11,"fired_at_ms":NOW - 30_000,"text":"graft unhealthy peers"},
        {"kind":"custom_future_ops_alert","state":"open","key":"custom:1","subject":"svc","fired_event_id":12,"fired_at_ms":NOW - 30_000,"text":"generic new ops alert"}
    ]));
    let recovering = build(input);
    assert_eq!(recovering.system_status.tone, SystemHealthTone::Recovering);
    assert!(recovering.system_status.reasons.is_empty());
    assert_eq!(recovering.system_status.ops_handling.len(), 3);
    assert_eq!(recovering.action_required.act_count, 0);
    assert_eq!(recovering.action_required.know_count, 0);

    // 1b. Explicit OwnerBoundary alerts (credentials/auth/budget) always surface to Attention.
    let mut boundary = inputs(super::test_fixtures::healthy_supervisor());
    boundary.alerts = Ok(json!([
        {"kind":"credential_health","state":"open","key":"cred:1","subject":"claude","fired_event_id":13,"fired_at_ms":NOW - 10_000,"text":"account expired"}
    ]));
    let bound_home = build(boundary);
    assert_eq!(bound_home.system_status.tone, SystemHealthTone::Attention);
    assert!(bound_home.system_status.ops_handling.is_empty());

    // 1c. Blocked/needs_owner supervisor cannot claim autonomous handling -> fails closed.
    let mut blocked_sup = inputs(json!([{
        "agent_id": "agent_supervisor", "session_id": "session_supervisor", "live": true,
        "status": {"kind": "needs_owner", "ask": {"what": "permission", "summary": "API 503"}}
    }]));
    blocked_sup.alerts = Ok(json!([
        {"kind":"graft_host_alert","state":"open","key":"graft_host_alert:desktop","subject":"desktop","fired_event_id":14,"fired_at_ms":NOW - 10_000,"text":"graft unhealthy"}
    ]));
    let blocked_home = build(blocked_sup);
    assert_eq!(blocked_home.system_status.tone, SystemHealthTone::Attention);
    assert!(blocked_home.system_status.ops_handling.is_empty());

    // 2. Backstop (>4h) or host_fault_streak >= 10 escalates to OpsAlert (Attention).
    let mut expired = inputs(super::test_fixtures::healthy_supervisor());
    expired.alerts = Ok(json!([
        {"kind":"server_error","state":"open","key":"se:old","subject":"spawn-serve","fired_at_ms":NOW - super::actions::SUPERVISOR_ESCALATION_WINDOW_MS - 1,"text":"old 500"},
        {"kind":"host_fault_streak","state":"open","key":"hfs:1","subject":"m1","fired_at_ms":NOW - 10_000,"evidence":{"streak":10},"text":"10 faults"}
    ]));
    let exp_home = build(expired);
    assert_eq!(exp_home.system_status.tone, SystemHealthTone::Attention);
    assert!(exp_home.system_status.ops_handling.is_empty());
    assert!(
        exp_home
            .system_status
            .reasons
            .iter()
            .any(|r| matches!(r, HealthReason::OpsAlert { alerts } if alerts.len() == 2))
    );

    // 3. Supervisor down or judge_down or major outage -> fails closed (Degraded / OpsAlert).
    let mut outage = inputs(super::test_fixtures::healthy_supervisor());
    outage.alerts = Ok(json!([
        {"kind":"postgres_crash","state":"open","key":"pg:1","subject":"pg","fired_at_ms":NOW - 5_000,"text":"PANIC"},
        {"kind":"rewrite_refused","state":"open","key":"rw:1","subject":"repo","fired_at_ms":NOW - 5_000,"text":"force push refused"},
        {"kind":"judge_down","state":"open","key":"jd:1","subject":"jev","fired_at_ms":NOW - 5_000,"text":"judge down"},
        {"kind":"server_error","state":"open","key":"se:2","subject":"serve","fired_at_ms":NOW - 5_000,"text":"500"}
    ]));
    let out_home = build(outage);
    assert_eq!(out_home.system_status.tone, SystemHealthTone::Degraded);
    assert!(out_home.system_status.ops_handling.is_empty());
    assert!(
        out_home
            .system_status
            .reasons
            .iter()
            .any(|r| matches!(r, HealthReason::OutageAlert { alerts } if alerts.len() == 3))
    );
    assert!(out_home.system_status.reasons.iter().any(|r| matches!(r, HealthReason::OpsAlert { alerts } if alerts.len() == 1 && alerts[0].kind == "server_error")));
}

#[test]
fn duplicate_open_ops_alerts_for_same_kind_and_subject_collapse_to_newest() {
    let mut input = inputs(super::test_fixtures::healthy_supervisor());
    let old = NOW - super::actions::SUPERVISOR_ESCALATION_WINDOW_MS - 60_000;
    input.alerts = Ok(json!([
        {"kind":"drill_failed","state":"open","key":"drill_failed:1","subject":"missions","fired_at_ms":old,"text":"old"},
        {"kind":"drill_failed","state":"open","key":"drill_failed:2","subject":"missions","fired_at_ms":old - 10_000,"text":"older"},
        {"kind":"drill_failed","state":"open","key":"drill_failed:3","subject":"missions","fired_at_ms":old + 10_000,"text":"newest"},
        {"kind":"drill_failed","state":"open","key":"drill_failed:4","subject":"archive","fired_at_ms":old,"text":"other"}
    ]));
    let home = build(input);
    let ops = home
        .system_status
        .reasons
        .iter()
        .find_map(|reason| match reason {
            HealthReason::OpsAlert { alerts } => Some(alerts),
            _ => None,
        })
        .expect("ops alert reason");
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0].key, "drill_failed:3");
    assert_eq!(ops[0].subject, "missions");
    assert_eq!(ops[1].key, "drill_failed:4");
    assert_eq!(ops[1].subject, "archive");
}

#[test]
fn terminal_mission_only_residents_are_not_flagged_missing() {
    // `media` belongs only to a closed (done) mission; `live` to an active one; `ops` is standalone.
    let board = json!({
        "residents": [
            {"name": "media", "agent_id": "agent_media", "session_id": "session_media", "state": "approved"},
            {"name": "live", "agent_id": "agent_live", "session_id": "session_live", "state": "approved"},
            {"name": "ops", "agent_id": "agent_ops", "session_id": "session_ops", "state": "approved"},
        ],
        "missions": [
            {"id": 1, "state": "done", "objectives": {"resident": "media"}, "tasks": []},
            {"id": 2, "state": "active", "objectives": {"resident": "live"}, "tasks": []},
        ],
    });
    let context = Context::new(Some(&board));
    let summary = super::fleet::always_on(&[], &context, false, 0);
    let missing_names: Vec<String> = summary
        .missing
        .iter()
        .filter(|m| m.role == super::fleet::AlwaysOnRole::Resident)
        .map(|m| m.name.clone())
        .collect();
    assert_eq!(missing_names, vec!["live".to_string(), "ops".to_string()]);
    assert!(
        !summary.residents.iter().any(|r| r.name == "media"),
        "a terminal-mission-only resident is not expected: {summary:?}"
    );
    assert_eq!(
        summary.resident_reason(),
        Some(HealthReason::ResidentMissing {
            residents: vec!["live".to_string(), "ops".to_string()]
        })
    );

    // Same terminal-mission exemption holds when a historical ended session row still exists.
    let ended_rows = vec![json!({
        "session_id": "session_media",
        "agent_id": "agent_media",
        "status": {"kind": "ended"},
    })];
    let with_ended = super::fleet::always_on(&ended_rows, &context, false, 0);
    assert!(
        !with_ended.residents.iter().any(|r| r.name == "media"),
        "historical ended row for a terminal-mission resident must not trigger ResidentMissing: {with_ended:?}"
    );
    assert_eq!(
        with_ended.resident_reason(),
        Some(HealthReason::ResidentMissing {
            residents: vec!["live".to_string(), "ops".to_string()]
        })
    );

    // A resident referenced by BOTH a done and an active mission stays expected.
    let mixed = json!({
        "residents": [
            {"name": "shared", "agent_id": "agent_shared", "session_id": "session_shared", "state": "approved"},
        ],
        "missions": [
            {"id": 1, "state": "done", "objectives": {"resident": "shared"}, "tasks": []},
            {"id": 2, "state": "open", "objectives": {"resident": "shared"}, "tasks": []},
        ],
    });
    let mixed_ctx = Context::new(Some(&mixed));
    let mixed_summary = super::fleet::always_on(&[], &mixed_ctx, false, 0);
    assert_eq!(
        mixed_summary.resident_reason(),
        Some(HealthReason::ResidentMissing {
            residents: vec!["shared".to_string()]
        })
    );
}

#[test]
fn only_live_prompts_and_unpaused_halts_require_decisions() {
    let mut input = inputs(Value::Array(fleet_rows()));
    input.missions = Ok(json!({"missions":[
        {"id":1,"state":"active","halted":"failed","halt":{"event":10}},
        {"id":2,"state":"open","halted":"failed","halt":{"event":20},"paused":{"event_id":22}},
        {"id":3,"state":"done","halted":"failed","halt":{"event":30}},
        {"id":4,"state":"open","halted":"no event"},
        {"id":5,"state":"open","tasks":[{"id":50,"state":"delivered","remote":{"agent":{"state":"dead_letter"}}}]}
    ],"holds":[{"source":"project","hold":1,"waiting":[1]}]}));
    input.alerts = Ok(json!([
        {"kind":"mission_halted","subject":"mission #1","state":"open"},
        {"kind":"mission_halted","subject":"mission #2","state":"open"},
        {"kind":"agent_stuck","subject":"session_done","state":"open"},
        {"kind":"unverified_landings","subject":"objectives","state":"open"}
    ]));
    input.approvals = Ok(json!([
        {"id":"mission:2:20","kind":"mission_halted","resume":{"endpoint":"/api/missions/2/resume","halt":20}},
        {"id":"a","kind":"permission","session_id":"session_w1","options":[]},
        {"id":"b","kind":"confirm","session_id":"session_w2","options":[{"id":"1"}]},
        {"id":"c","kind":"choice","session_id":"session_w3","options":[{"id":"1"},{"id":"2"}]}
    ]));
    input.attention =
        Ok(json!({"pending":[{"session_id":"missions","tag":"stall-mission-2-halted-20"}]}));
    let home = serde_json::to_value(build(input)).unwrap();
    assert_eq!(home["missions"]["paused"], 1);
    assert!(
        !home["system_status"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "ops_alert")
    );
    let q = &home["action_required"];
    assert_eq!(q["act_count"], 4);
    assert_eq!(q["know_count"], 3);
    let items = q["items"].as_array().unwrap();
    for (key, kind) in [
        ("approval:a", "inline_text"),
        ("approval:b", "inline_text"),
        ("approval:c", "choices"),
        ("halted:1", "resume_mission"),
    ] {
        assert!(
            items
                .iter()
                .any(|i| i["key"] == key && i["tone"] == "act" && i["capability"]["kind"] == kind)
        );
    }
    for key in ["halted:4", "hold:1", "task_stall:50"] {
        assert!(items.iter().any(|i| i["key"] == key
            && i["tone"] == "know"
            && i["capability"]["kind"] == "read_only"));
    }
}

#[test]
fn reader_pool_helpers_stay_serial_outside_pooled_context_and_scope_cleanly() {
    assert!(super::super::clone_reader_pool().is_none());
    super::super::with_reader_url("postgres://example/unused", || {
        assert!(super::super::clone_reader_pool().is_none());
    });
    let pool = super::super::ipc::RoleConnPool::new(
        "reads",
        zeroize::Zeroizing::new("postgres://example/unused".to_string()),
        3,
        std::time::Duration::from_millis(50),
    );
    let seen = super::super::run_with_reader_pool_status(
        &pool,
        false,
        || {
            let cloned = super::super::clone_reader_pool().expect("pooled context exposes pool");
            assert_eq!(cloned.capacity(), 3);
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        super::super::with_scoped_reader(&cloned, || {
                            Ok(super::super::clone_reader_pool().is_some())
                        })
                    })
                    .join()
                    .unwrap()
            })
        },
        Result::is_err,
        |e| Err(e.to_string()),
    );
    assert_eq!(seen, Ok(true));
    assert!(super::super::clone_reader_pool().is_none());
}

#[test]
fn merge_nodes_with_v1_emits_explicit_guardian_fallback_false() {
    let mut omitted = v1_node("n-omitted");
    omitted.guardian = Some(json!({"enabled": true, "state": "live", "mode": "on_demand"}));
    let mut switched = v1_node("n-switched");
    switched.guardian = Some(json!({"enabled": true, "state": "live", "fallback": true}));
    let mut absent = v1_node("n-absent");
    absent.guardian = None;

    let merged = super::super::merge_nodes_with_v1(
        json!([]),
        &[omitted, switched, absent],
        1_000_000,
        0,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    let nodes = merged.as_array().expect("merged array");
    let find = |name: &str| nodes.iter().find(|n| n["name"] == name).unwrap();
    assert_eq!(find("n-omitted")["guardian"]["fallback"], json!(false));
    assert_eq!(find("n-switched")["guardian"]["fallback"], json!(true));
    assert_eq!(find("n-absent")["guardian"], Value::Null);
}

#[test]
fn home_cluster_projects_live_node_slots_and_omits_revoked_nodes() {
    use super::NodeSlotUsage;

    let mut n252 = v1_node("n252");
    n252.capacities = Some(json!({
        "agent_claude": {"free": 26, "total": 32},
        "agent_agy": {"free": 32, "total": 32},
        "agent_codex": {"free": 16, "total": 16},
        "gate_sandbox": {"free": 20, "total": 24}
    }));
    let mut n199 = v1_node("n199");
    n199.capacities = Some(json!({
        "agent_session": {"free": 44, "total": 48},
        "gate_sandbox": {"free": 10, "total": 12}
    }));
    let mut lost = v1_node("n-lost");
    lost.last_beat_ms = Some(1_000_000 - 200_000);
    lost.capacities = Some(json!({"agent_claude": {"free": 1, "total": 4}}));
    let mut mac24 = v1_node("mac24");
    mac24.status = spawn_postgres::NodeStatus::Revoked;
    mac24.degraded = true;
    let bare = v1_node("n-bare");

    let merged = super::super::merge_nodes_with_v1(
        json!([{"name": "orb", "state": "revoked", "status": "revoked"}]),
        &[n252, n199, lost, mac24, bare],
        1_000_000,
        0,
        spawn_postgres::DEFAULT_NODE_LOST_MS,
        None,
    );
    let c = super::fleet::cluster(Some(&merged), NOW);
    assert!(c.nodes.iter().all(|n| n.name != "mac24" && n.name != "orb"));
    let by_name = |name: &str| c.nodes.iter().find(|n| n.name == name).unwrap();
    assert_eq!(
        by_name("n252").slots,
        Some(NodeSlotUsage {
            agent_used: 6,
            agent_total: 80,
            gate_used: 4,
            gate_total: 24,
        })
    );
    assert_eq!(
        by_name("n199").slots,
        Some(NodeSlotUsage {
            agent_used: 4,
            agent_total: 48,
            gate_used: 2,
            gate_total: 12,
        })
    );
    assert_eq!(by_name("n-bare").slots, None);
    assert_eq!(by_name("n-lost").slots, None);
    assert!(
        serde_json::to_value(by_name("n-bare"))
            .unwrap()
            .get("slots")
            .is_none()
    );
    let reasons = super::fleet::node_reasons(&c, false);
    assert!(
        !reasons
            .iter()
            .any(|r| matches!(r, HealthReason::NodeDegraded { .. }))
    );
}
