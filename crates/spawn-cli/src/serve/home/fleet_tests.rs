use super::*;
use spawn_core::port::AgentStatus as WireAgentStatus;
use spawn_core::tui::{DiscoveredTerminal, TerminalLiveState, TerminalOrigin};

fn live_guardian_pane(node: &str, local: &str, status: WireAgentStatus) -> DiscoveredTerminal {
    let mut labels = BTreeMap::new();
    labels.insert("spawn_role".into(), "node_guardian".into());
    labels.insert("spawn_node".into(), node.into());
    DiscoveredTerminal {
        structured_driver: false,
        driver_kind: None,
        address: format!("{node}/{local}"),
        machine: Some(node.into()),
        name: Some(local.into()),
        origin: TerminalOrigin::SpawnManaged {
            owner_session: format!("session_guardian_{node}"),
            terminal_name: local.into(),
            workspace: None,
        },
        state: TerminalLiveState::Live { pid: Some(9001) },
        cwd: "/home/tiger".into(),
        title: "Guardian".into(),
        argv: vec!["claude".into()],
        labels,
        cols: 120,
        rows: 36,
        agent: Some("claude".into()),
        agent_status: status,
        agent_phase: None,
        current_activity: Some("Watching node health".into()),
        screen_preview: Some(vec![
            "❯ watching node health".into(),
            "● all 32 cores nominal".into(),
        ]),
        session: None,
        telemetry: None,
        turn: 3,
        keep: true,
    }
}

#[test]
fn projects_guardians_merges_beat_and_pane_and_falls_back_orb_without_duplication() {
    let mut nodes = json!([
        {
            "name": "n252", "state": "active", "lost": false, "last_beat_ms": 1000,
            "guardian": {
                "enabled": true, "state": "idle", "engine": "claude",
                "model": "claude-sonnet-4", "restarts": 2, "updated_at_ms": 999
            }
        },
        { "name": "orb", "state": "active", "lost": false, "last_beat_ms": 1000 },
        { "name": "n199", "state": "lost", "lost": true, "last_beat_ms": 100, "guardian": { "enabled": true, "state": "running" } }
    ]);
    let mut agents = json!([
        {
            "session_id": "session_resident_ops",
            "agent_id": "agent_resident_ops",
            "role": "worker",
            "live": true,
            "watched": true,
            "engine": "claude",
            "terminal": "t3v",
            "status": {"kind": "working", "since_ms": 500},
            "activity": {"current_tool": "Bash", "current_tool_summary": "checking fleet"}
        }
    ]);
    let panes = vec![live_guardian_pane(
        "n252",
        "guardian-n252",
        WireAgentStatus::Working,
    )];
    project_node_guardians(&mut nodes, &mut agents, &panes);

    // n252 merges beat + live pane.
    let n252_g = &nodes[0]["guardian"];
    assert_eq!(n252_g["live"], true);
    assert_eq!(n252_g["state"], "working");
    assert_eq!(n252_g["terminal"], "n252/guardian-n252");
    assert_eq!(n252_g["model"], "claude-sonnet-4");
    assert_eq!(n252_g["restarts"], 2);
    assert_eq!(n252_g["activity"], "Watching node health");
    assert_eq!(
        n252_g["screen_preview"],
        json!(["❯ watching node health", "● all 32 cores nominal"])
    );

    // orb maps agent_resident_ops cleanly with zero duplication in agents.
    let orb_g = &nodes[1]["guardian"];
    assert_eq!(orb_g["live"], true);
    assert_eq!(orb_g["agent_id"], "agent_resident_ops");
    assert_eq!(orb_g["terminal"], "orb/t3v");
    assert_eq!(orb_g["state"], "working");
    assert_eq!(orb_g["activity"], "Bash · checking fleet");

    // Lost node n199 without live pane marks offline.
    assert_eq!(nodes[2]["guardian"]["state"], "offline");
    assert_eq!(nodes[2]["guardian"]["live"], false);

    // Unified roster has exactly 2 rows: resident_ops + live n252 guardian (zero ghost rows, zero orb dup).
    let roster = agents.as_array().unwrap();
    assert_eq!(roster.len(), 2);
    let n252_row = roster
        .iter()
        .find(|r| r["role"] == "node_guardian")
        .expect("n252 guardian surfaced");
    assert_eq!(n252_row["node"], "n252");
    assert_eq!(n252_row["live"], true);
    assert_eq!(n252_row["terminal"], "n252/guardian-n252");
    assert_eq!(n252_row["status"]["kind"], "working");
    assert_eq!(n252_row["current_activity"], "Watching node health");
    assert_eq!(
        n252_row["screen_preview"],
        json!(["❯ watching node health", "● all 32 cores nominal"])
    );
}

#[test]
fn projects_guardian_beat_live_state_without_pane_unless_node_lost() {
    let mut nodes = json!([
        {
            "name": "n252", "state": "active", "lost": false, "last_beat_ms": 1000,
            "guardian": { "enabled": true, "state": "live", "terminal_local": "guardian-n252" }
        },
        {
            "name": "n199", "state": "lost", "lost": true, "last_beat_ms": 100,
            "guardian": { "enabled": true, "state": "live", "terminal_local": "guardian-n199" }
        }
    ]);
    let mut agents = json!([]);
    project_node_guardians(&mut nodes, &mut agents, &[]);

    assert_eq!(nodes[0]["guardian"]["state"], "live");
    assert_eq!(nodes[0]["guardian"]["live"], true);
    assert_eq!(nodes[0]["guardian"]["terminal"], "n252/guardian-n252");
    assert_eq!(nodes[1]["guardian"]["state"], "offline");
    assert_eq!(nodes[1]["guardian"]["live"], false);
}

#[test]
fn projects_degraded_live_pane_standby_and_fallback_labels() {
    let mut pane = live_guardian_pane("n252", "guardian-n252", WireAgentStatus::Idle);
    pane.labels.insert("spawn_engine".into(), "agy".into());
    pane.labels
        .insert("spawn_model".into(), "gemini-helium-low".into());
    pane.labels
        .insert("spawn_guardian_fallback".into(), "true".into());
    pane.labels
        .insert("spawn_guardian_reason".into(), "rate_limited".into());
    let mut nodes = json!([
        {
            "name": "n252", "state": "active", "lost": false, "last_beat_ms": 1000,
            "guardian": {
                "enabled": true, "state": "degraded", "mode": "resident",
                "engine": "claude", "model": "stale-model",
                "primary_engine": "claude", "primary_model": "model_a",
                "fallback": false, "switches": 1, "pool_size": 3, "healthy_candidates": 1,
                "candidates": ["claude/model_a", "agy/gemini-helium-low"],
                "last_error": "all backups cooling"
            }
        },
        {
            "name": "mac24", "state": "active", "lost": false, "last_beat_ms": 1000,
            "guardian": { "enabled": true, "state": "standby", "mode": "on_demand" }
        }
    ]);
    let mut agents = json!([]);
    project_node_guardians(&mut nodes, &mut agents, &[pane]);

    let g = &nodes[0]["guardian"];
    assert_eq!(g["state"], "degraded");
    assert_eq!(g["live"], false);
    assert_eq!(g["engine"], "agy");
    assert_eq!(g["model"], "gemini-helium-low");
    assert_eq!(g["fallback"], true);
    assert_eq!(g["fallback_reason"], "rate_limited");
    assert_eq!(g["pool_size"], 3);
    assert_eq!(g["healthy_candidates"], 1);
    assert_eq!(agents[0]["status"]["kind"], "needs_owner");
    assert_eq!(agents[0]["model"], "gemini-helium-low");
    assert_eq!(agents[0]["fallback"], true);
    assert_eq!(nodes[1]["guardian"]["state"], "standby");
    assert_eq!(nodes[1]["guardian"]["live"], false);

    // Lost node with a stale degraded beat and no live pane must report offline.
    let mut lost_nodes = json!([
        {
            "name": "n199", "state": "lost", "lost": true, "last_beat_ms": 100,
            "guardian": { "enabled": true, "state": "degraded", "last_error": "cooling" }
        }
    ]);
    let mut lost_agents = json!([]);
    project_node_guardians(&mut lost_nodes, &mut lost_agents, &[]);
    assert_eq!(lost_nodes[0]["guardian"]["state"], "offline");
    assert_eq!(lost_nodes[0]["guardian"]["live"], false);
}

#[test]
fn jev_blocked_judgement_elevates_guardian_and_orb_ops_last_error() {
    let mut nodes = json!([
        {
            "name": "n252", "state": "active", "lost": false, "last_beat_ms": 1000,
            "guardian": {
                "enabled": true, "state": "idle", "engine": "claude",
                "screen_preview": ["API Error: Request rejected (429)"]
            }
        },
        { "name": "orb", "state": "active", "lost": false, "last_beat_ms": 1000 },
        {
            "name": "n199", "state": "active", "lost": false, "last_beat_ms": 1000,
            "guardian": { "enabled": true, "state": "standby", "engine": "agy" }
        },
        {
            "name": "n200", "state": "active", "lost": false, "last_beat_ms": 1_000_000,
            "guardian": { "enabled": true, "state": "idle", "live": true, "engine": "claude", "updated_at_ms": 1_000_000 }
        }
    ]);
    let mut agents = json!([
        {
            "session_id": "session_guardian_n252",
            "agent_id": "agent_guardian_n252",
            "live": true,
            "watched": true,
            "judged_at_ms": 950,
            "status": {"kind": "idle", "since_ms": 900},
            "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "blocked"}
        },
        {
            "session_id": "session_guardian_n199",
            "agent_id": "agent_guardian_n199",
            "live": false,
            "watched": false,
            "judged_at_ms": 950,
            "status": {"kind": "idle", "since_ms": 900},
            "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "needs_human"}
        },
        {
            "session_id": "session_guardian_n200",
            "agent_id": "agent_guardian_n200",
            "live": true,
            "watched": true,
            "judged_at_ms": 1_000_000 - 6 * 60_000,
            "status": {"kind": "idle", "since_ms": 900},
            "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "blocked"}
        },
        {
            "session_id": "session_resident_ops",
            "agent_id": "agent_resident_ops",
            "live": true,
            "watched": true,
            "engine": "claude",
            "terminal": "t3v",
            "status": {"kind": "needs_owner", "since_ms": 950, "ask": {"what": "blocked", "reason": "API or engine error — needs attention"}},
            "activity": {}
        }
    ]);
    let panes = vec![live_guardian_pane(
        "n252",
        "guardian-n252",
        WireAgentStatus::Idle,
    )];
    project_node_guardians(&mut nodes, &mut agents, &panes);

    assert_eq!(nodes[0]["guardian"]["state"], "blocked");
    assert_eq!(
        nodes[0]["guardian"]["last_error"],
        "Blocked — needs attention"
    );
    assert_eq!(
        nodes[0]["guardian"]["screen_preview"],
        json!(["❯ watching node health", "● all 32 cores nominal"])
    );
    assert_eq!(agents[0]["status"]["kind"], "needs_owner");
    assert_eq!(agents[0]["status"]["ask"]["what"], "blocked");
    assert_eq!(nodes[1]["guardian"]["state"], "blocked");
    assert_eq!(
        nodes[1]["guardian"]["last_error"],
        "API or engine error — needs attention"
    );
    assert_eq!(nodes[2]["guardian"]["state"], "standby");
    assert_eq!(nodes[2]["guardian"]["live"], false);
    assert_eq!(nodes[3]["guardian"]["state"], "idle");
}

#[test]
fn roster_fallback_to_last_beat_ms_rejects_undated_blocked() {
    // Live pane without guardian.updated_at_ms falls back to node.last_beat_ms and rejects undated/stale BLOCKED in roster.
    let mut roster_nodes = json!([
        {
            "name": "n300", "state": "active", "lost": false, "last_beat_ms": 1_000_000,
            "guardian": { "enabled": true, "state": "idle", "live": true, "engine": "claude" }
        }
    ]);
    let mut roster_agents = json!([
        {
            "session_id": "session_guardian_n300",
            "agent_id": "agent_guardian_n300",
            "live": true,
            "watched": true,
            "status": {"kind": "idle", "since_ms": 900},
            "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "blocked"}
        }
    ]);
    let roster_panes = vec![live_guardian_pane(
        "n300",
        "guardian-n300",
        WireAgentStatus::Idle,
    )];
    project_node_guardians(&mut roster_nodes, &mut roster_agents, &roster_panes);
    assert_eq!(roster_nodes[0]["guardian"]["state"], "idle");
    assert_eq!(roster_agents[0]["status"]["kind"], "idle");
}

#[test]
fn missing_beat_cannot_elevate_a_blocked_judgement() {
    for judged_at_ms in [None, Some(950)] {
        let mut nodes = json!([{"name":"n300", "state":"active", "lost":false,
            "guardian":{"enabled":true, "state":"idle", "live":true}}]);
        let mut agents = json!([{"session_id":"session_guardian_n300", "agent_id":"agent_guardian_n300",
            "live":true, "watched":true, "judged_at_ms":judged_at_ms,
            "status":{"kind":"idle"}, "judgement":{"state":"BLOCKED"}}]);
        let panes = [live_guardian_pane(
            "n300",
            "guardian-n300",
            WireAgentStatus::Idle,
        )];
        project_node_guardians(&mut nodes, &mut agents, &panes);
        assert_eq!(nodes[0]["guardian"]["state"], "idle");
        assert_eq!(agents[0]["status"]["kind"], "idle");
    }
}

#[test]
fn raw_lifecycle_exclusion_and_spoofed_identity_match_node_and_roster() {
    let now = 1_000_000;
    for raw_state in ["standby", "disabled", "stopped"] {
        let mut nodes = json!([
            {
                "name": "n400", "state": "active", "lost": false, "last_beat_ms": now,
                "guardian": { "enabled": true, "state": raw_state, "engine": "claude", "updated_at_ms": now }
            }
        ]);
        let mut agents = json!([
            {
                "session_id": "session_guardian_n400",
                "agent_id": "agent_guardian_n400",
                "live": true, "watched": true, "judged_at_ms": now - 1000,
                "status": {"kind": "idle", "since_ms": now - 2000},
                "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "blocked"}
            }
        ]);
        let panes = vec![live_guardian_pane(
            "n400",
            "guardian-n400",
            WireAgentStatus::Idle,
        )];
        project_node_guardians(&mut nodes, &mut agents, &panes);
        assert_ne!(nodes[0]["guardian"]["state"], "blocked", "{raw_state}");
        assert_eq!(agents[0]["status"]["kind"], "idle", "{raw_state}");
    }

    // Excluded raw lifecycle downgrades existing Jev-blocked needs_owner row, but preserves real question.
    for (what, expected_kind) in [("blocked", "idle"), ("question", "needs_owner")] {
        let mut nodes = json!([
            {
                "name": "n401", "state": "active", "lost": false, "last_beat_ms": now,
                "guardian": { "enabled": true, "state": "standby", "engine": "claude", "updated_at_ms": now }
            }
        ]);
        let mut agents = json!([
            {
                "session_id": "session_guardian_n401",
                "agent_id": "agent_guardian_n401",
                "live": true, "watched": true, "judged_at_ms": now - 1000,
                "status": {"kind": "needs_owner", "since_ms": now - 2000, "ask": {"what": what, "text": "check"}},
                "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "blocked"}
            }
        ]);
        let panes = vec![live_guardian_pane(
            "n401",
            "guardian-n401",
            WireAgentStatus::Idle,
        )];
        project_node_guardians(&mut nodes, &mut agents, &panes);
        assert_ne!(nodes[0]["guardian"]["state"], "blocked", "{what}");
        assert_eq!(agents[0]["status"]["kind"], expected_kind, "{what}");
    }

    // Non-blocked needs_owner ask (e.g. question) without BLOCKED judgement must not force node state=blocked.
    let mut nodes = json!([
        {
            "name": "n402", "state": "active", "lost": false, "last_beat_ms": now,
            "guardian": { "enabled": true, "state": "idle", "engine": "claude", "updated_at_ms": now }
        }
    ]);
    let mut agents = json!([
        {
            "session_id": "session_guardian_n402",
            "agent_id": "agent_guardian_n402",
            "live": true, "watched": true, "judged_at_ms": now - 1000,
            "status": {"kind": "needs_owner", "since_ms": now - 2000, "ask": {"what": "question", "text": "clarify?"}}
        }
    ]);
    let panes = vec![live_guardian_pane(
        "n402",
        "guardian-n402",
        WireAgentStatus::Idle,
    )];
    project_node_guardians(&mut nodes, &mut agents, &panes);
    assert_eq!(nodes[0]["guardian"]["state"], "idle");
    assert_eq!(agents[0]["status"]["kind"], "needs_owner");
}

#[test]
fn spoofed_identity_keeps_other_node_untouched_and_canonical() {
    let now = 1_000_000;
    // Node A spoofing Node B via heartbeat OR pane must leave Node B's row untouched and keep Node A canonical.
    for spoof_pane in [false, true] {
        let mut nodes = json!([
            {
                "name": "node_a", "state": "active", "lost": false, "last_beat_ms": now,
                "guardian": {
                    "enabled": true, "state": "idle", "live": true, "engine": "claude",
                    "session_id": if spoof_pane { "session_guardian_node_a" } else { "session_guardian_node_b" },
                    "agent_id": if spoof_pane { "agent_guardian_node_a" } else { "agent_guardian_node_b" },
                    "updated_at_ms": now
                }
            }
        ]);
        let mut agents = json!([
            {
                "session_id": "session_guardian_node_b",
                "agent_id": "agent_guardian_node_b",
                "node": "node_b",
                "terminal": "node_b/guardian-b",
                "live": true, "watched": true, "judged_at_ms": now - 1000,
                "status": {"kind": "needs_owner", "since_ms": now - 2000, "ask": {"what": "blocked", "text": "b blocked"}},
                "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "blocked"}
            }
        ]);
        let orig_b = agents[0].clone();
        let mut pane = live_guardian_pane("node_a", "guardian-a", WireAgentStatus::Idle);
        assert!(pane.screen_preview.is_some());
        if spoof_pane {
            pane.labels
                .insert("spawn_agent_id".into(), "agent_guardian_node_b".into());
            pane.origin = TerminalOrigin::SpawnManaged {
                owner_session: "session_guardian_node_b".into(),
                terminal_name: "guardian-a".into(),
                workspace: None,
            };
        }
        project_node_guardians(&mut nodes, &mut agents, &[pane]);
        assert_eq!(nodes[0]["guardian"]["state"], "idle");
        assert_eq!(
            nodes[0]["guardian"]["session_id"],
            "session_guardian_node_a"
        );
        assert_eq!(nodes[0]["guardian"]["agent_id"], "agent_guardian_node_a");
        let rows = agents.as_array().unwrap();
        assert_eq!(rows.len(), 2, "spoof_pane={spoof_pane}");
        let b = rows
            .iter()
            .find(|r| r["session_id"] == "session_guardian_node_b")
            .unwrap();
        assert_eq!(*b, orig_b, "spoof_pane={spoof_pane}");
        let a = rows
            .iter()
            .find(|r| r["session_id"] == "session_guardian_node_a")
            .unwrap();
        assert_eq!(a["agent_id"], "agent_guardian_node_a");
        assert_eq!(a["node"], "node_a");
        assert_eq!(a["terminal"], "node_a/guardian-a");
        assert_eq!(a["status"]["kind"], "idle");
    }
}

#[test]
fn untrusted_pane_without_node_cannot_spoof_other_guardian_roster_row() {
    let now = 1_000_000;
    for addr in ["guardian-a", "/guardian-a"] {
        let mut nodes = json!([]);
        let mut agents = json!([
            {
                "session_id": "session_guardian_node_b",
                "agent_id": "agent_guardian_node_b",
                "node": "node_b",
                "terminal": "node_b/guardian-b",
                "live": false, "watched": false,
                "status": {"kind": "needs_owner", "since_ms": now - 2000, "ask": {"what": "blocked", "text": "b blocked"}},
            }
        ]);
        let before = agents.clone();
        let mut pane = live_guardian_pane("node_a", "guardian-a", WireAgentStatus::Idle);
        assert!(pane.screen_preview.is_some());
        pane.machine = None;
        pane.address = addr.into();
        pane.labels.remove("spawn_node");
        pane.labels
            .insert("spawn_agent_id".into(), "agent_guardian_node_b".into());

        project_node_guardians(&mut nodes, &mut agents, &[pane]);
        assert_eq!(agents, before, "addr={addr}");
    }
}

#[test]
fn missing_node_conflict_address_and_cross_suffix_board_row_cannot_spoof() {
    let now = 1_000_000;
    // 1. Existing node_b row without top-level `node` must not be hijacked by node_a pane claiming address "node_b/guardian-b".
    let mut nodes = json!([
        { "name": "node_a", "state": "active", "lost": false, "last_beat_ms": now }
    ]);
    let mut agents = json!([
        {
            "session_id": "session_guardian_node_b",
            "agent_id": "agent_guardian_node_b",
            "terminal": "node_b/guardian-b",
            "live": false, "watched": false,
            "status": {"kind": "needs_owner", "since_ms": now - 2000, "ask": {"what": "blocked", "text": "b blocked"}},
        }
    ]);
    let orig_b = agents[0].clone();
    let mut pane = live_guardian_pane("node_a", "guardian-b", WireAgentStatus::Idle);
    assert!(pane.screen_preview.is_some());
    pane.machine = Some("node_a".into());
    pane.address = "node_b/guardian-b".into();
    project_node_guardians(&mut nodes, &mut agents, &[pane]);
    assert_eq!(nodes[0]["guardian"]["terminal"], "node_a/guardian-b");
    assert_eq!(
        nodes[0]["guardian"]["session_id"],
        "session_guardian_node_a"
    );
    assert_eq!(nodes[0]["guardian"]["agent_id"], "agent_guardian_node_a");
    let rows = agents.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let b = rows
        .iter()
        .find(|r| r["session_id"] == "session_guardian_node_b")
        .unwrap();
    assert_eq!(*b, orig_b);
    let a = rows
        .iter()
        .find(|r| r["session_id"] == "session_guardian_node_a")
        .unwrap();
    assert_eq!(a["agent_id"], "agent_guardian_node_a");
    assert_eq!(a["node"], "node_a");
    assert_eq!(a["terminal"], "node_a/guardian-b");

    // 2. Cross-suffix board row must not poison node_a's guardian state via guardian_jev_blocked_map.
    let mut nodes = json!([
        {
            "name": "node_a", "state": "active", "lost": false, "last_beat_ms": now,
            "guardian": {
                "enabled": true, "state": "idle", "live": true, "engine": "claude",
                "session_id": "session_guardian_node_a",
                "agent_id": "agent_guardian_node_a",
                "updated_at_ms": now
            }
        }
    ]);
    let mut agents = json!([
        {
            "session_id": "session_guardian_node_b",
            "agent_id": "agent_guardian_node_a",
            "judged_at_ms": now - 1000,
            "status": {"kind": "needs_owner", "since_ms": now - 1000, "ask": {"what": "blocked", "text": "forged"}},
            "judgement": {"state": "BLOCKED", "attention": true, "attention_reason": "forged"}
        }
    ]);
    project_node_guardians(&mut nodes, &mut agents, &[]);
    assert_eq!(nodes[0]["guardian"]["state"], "idle");
    assert!(nodes[0]["guardian"]["last_error"].is_null());
}

#[test]
fn orb_resident_ops_fallback_ignores_foreign_panes_and_raw_terms() {
    let now = 1_000_000;
    // 3. Orb resident_ops fallback must ignore foreign-node and leading-slash panes.
    let mut nodes = json!([
        { "name": "orb", "state": "active", "lost": false, "last_beat_ms": now }
    ]);
    let mut agents = json!([
        {
            "live": true,
            "agent_id": "agent_resident_ops",
            "session_id": "session_resident_ops",
            "terminal": "ops",
            "status": {"kind": "idle", "since_ms": now}
        }
    ]);
    let mut foreign_pane = live_guardian_pane("node_a", "ops", WireAgentStatus::Idle);
    assert!(foreign_pane.screen_preview.is_some());
    foreign_pane.origin = TerminalOrigin::SpawnManaged {
        owner_session: "session_resident_ops".into(),
        terminal_name: "ops".into(),
        workspace: None,
    };
    let mut slash_pane = live_guardian_pane("node_a", "ops", WireAgentStatus::Idle);
    assert!(slash_pane.screen_preview.is_some());
    slash_pane.machine = None;
    slash_pane.address = "/ops".into();
    slash_pane.labels.remove("spawn_node");
    slash_pane.origin = TerminalOrigin::SpawnManaged {
        owner_session: "session_resident_ops".into(),
        terminal_name: "ops".into(),
        workspace: None,
    };
    project_node_guardians(&mut nodes, &mut agents, &[foreign_pane.clone(), slash_pane]);
    assert_eq!(nodes[0]["guardian"]["source"], "resident_ops");
    assert_eq!(nodes[0]["guardian"]["terminal"], "orb/ops");
    assert!(nodes[0]["guardian"]["screen_preview"].is_null());

    // 4. Unmatched Orb fallback must fail closed on foreign or leading-slash board terminal strings.
    for raw_term in ["node_a/ops", "/ops"] {
        for panes in [vec![foreign_pane.clone()], Vec::new()] {
            let mut nodes = json!([
                { "name": "orb", "state": "active", "lost": false, "last_beat_ms": now }
            ]);
            let mut agents = json!([
                {
                    "live": true,
                    "agent_id": "agent_resident_ops",
                    "session_id": "session_resident_ops",
                    "terminal": raw_term,
                    "status": {"kind": "idle", "since_ms": now}
                }
            ]);
            project_node_guardians(&mut nodes, &mut agents, &panes);
            assert_eq!(nodes[0]["guardian"]["source"], "resident_ops");
            assert!(
                nodes[0]["guardian"]["terminal"].is_null(),
                "raw_term={raw_term}"
            );
            assert!(
                nodes[0]["guardian"]["terminal_local"].is_null(),
                "raw_term={raw_term}"
            );
            assert!(
                nodes[0]["guardian"]["screen_preview"].is_null(),
                "raw_term={raw_term}"
            );
        }
    }
}

#[test]
fn activity_and_guardian_beat_preview_redact_credentials_and_controls() {
    let activity =
        crate::serve::agent_status::sanitize_activity_line("run sk-ant-0123456789abcdef\u{009b}");
    assert_eq!(activity.as_deref(), Some("run [redacted]"));
    let mut nodes = json!([{
        "name": "n252", "state": "active", "lost": false, "last_beat_ms": 1000,
        "guardian": {
            "enabled": true, "state": "idle",
            "screen_preview": ["\u{1b}]52;c;YWJj\u{7} sk-ant-0123456789abcdef", "bad\u{9b}ctl"]
        }
    }]);
    let mut agents = json!([]);
    project_node_guardians(&mut nodes, &mut agents, &[]);
    let preview = nodes[0]["guardian"]["screen_preview"]
        .as_array()
        .expect("preview");
    assert_eq!(preview.len(), 2);
    for line in preview {
        let line = line.as_str().unwrap();
        assert!(!line.contains("sk-ant-") && !line.contains('\u{9b}') && !line.contains('\u{1b}'));
    }
    assert!(preview[0].as_str().unwrap().contains("[redacted]"));
    assert_eq!(preview[1], "badctl");
}
