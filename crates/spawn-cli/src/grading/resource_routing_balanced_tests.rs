use super::engine_model_routing_tests::{test_ep, test_node, test_preset};
use super::*;
use spawn_core::grading::SkillGrade;

fn balanced_fixture(now: i64) -> (Vec<ResourceCandidate>, Vec<SharedQuotaPool>) {
    let mut cooling_l2 = test_preset(
        "p-cool",
        "claude",
        "passthrough/deepseek-v4-1-flash-261214",
        SkillGrade::L2,
    );
    cooling_l2.cooling_until_ms = Some(now + 60_000);
    let catalog = vec![
        test_preset(
            "agy-l3",
            "agy",
            "gemini-pro-orchestrator-neon",
            SkillGrade::L3,
        ),
        test_preset(
            "kimi-l2",
            "claude",
            "passthrough/kimi-k3-2-flash-261221",
            SkillGrade::L2,
        ),
        test_preset(
            "ds-l2",
            "claude",
            "passthrough/deepseek-v4-1-flash-261214",
            SkillGrade::L2,
        ),
        cooling_l2,
        test_preset(
            "tiny-l1",
            "claude",
            "passthrough/deepseek-v4-1-flash-261214",
            SkillGrade::L1,
        ),
    ];
    let mut n1 = test_node("n252", "agy", &json!(["gemini-pro-orchestrator-neon"]));
    let mut n2 = test_node(
        "n199",
        "claude",
        &json!([
            "passthrough/kimi-k3-2-flash-261221",
            "passthrough/deepseek-v4-1-flash-261214"
        ]),
    );
    n1.last_beat_ms = Some(now);
    n2.last_beat_ms = Some(now);
    let mut episodes = Vec::new();
    for id in 1..=6 {
        episodes.push(test_ep(id, "agy-l3", TaskDifficulty::L2, now - 60_000));
        episodes.push(test_ep(
            id + 10,
            "kimi-l2",
            TaskDifficulty::L2,
            now - 60_000,
        ));
        episodes.push(test_ep(id + 20, "ds-l2", TaskDifficulty::L2, now - 60_000));
    }
    build_live_candidates(
        &catalog,
        &[n1, n2],
        &episodes,
        &Prices::built_in(),
        TaskDifficulty::L2,
        now,
    )
}

#[test]
fn select_resource_balanced_spills_by_soft_cap_and_respects_locks_and_eligibility() {
    let now = 40 * 86_400_000i64;
    let (candidates, pools) = balanced_fixture(now);
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        urgency: TaskUrgency::Async,
        policy: RoutingPolicy::Auto,
        ..ResourceRoutingRequest::default()
    };

    let base = select_resource(&req, &candidates, &pools, now);
    let primary = base
        .selected
        .as_ref()
        .unwrap_or_else(|| panic!("expected primary selection, got: {base:#?}"))
        .summary
        .preset_id
        .clone();
    let other_eligible: Vec<String> = ["agy-l3", "kimi-l2", "ds-l2"]
        .into_iter()
        .filter(|p| *p != primary)
        .map(String::from)
        .collect();

    // Below soft_cap (2 < 3): stays on primary.
    let under = BTreeMap::from([(primary.clone(), 2usize)]);
    let picked = select_resource_balanced(&req, &candidates, &pools, &under, 3, now);
    assert_eq!(picked.selected.unwrap().summary.preset_id, primary);

    // At soft_cap (3 >= 3): spills to a bucket-0 eligible peer (never cooling or L1).
    let at_cap = BTreeMap::from([(primary.clone(), 3usize)]);
    let spilled = select_resource_balanced(&req, &candidates, &pools, &at_cap, 3, now);
    let spilled_id = spilled.selected.unwrap().summary.preset_id;
    assert!(
        other_eligible.contains(&spilled_id),
        "expected spill to eligible peer {other_eligible:?}, got {spilled_id}"
    );

    // soft_cap == 0 disables spilling; explicit preset lock also disables spilling.
    let no_cap = select_resource_balanced(&req, &candidates, &pools, &at_cap, 0, now);
    assert_eq!(no_cap.selected.unwrap().summary.preset_id, primary);
    let locked_req = ResourceRoutingRequest {
        lock: Some(ResourceLock::Preset {
            preset_id: primary.clone(),
        }),
        ..req.clone()
    };
    let locked = select_resource_balanced(&locked_req, &candidates, &pools, &at_cap, 3, now);
    assert_eq!(locked.selected.unwrap().summary.preset_id, primary);

    // When all eligible peers are also in bucket 1, falls back to primary rather than
    // selecting cooling or below-grade L1 candidates still at bucket 0.
    let all_busy = BTreeMap::from([
        ("agy-l3".into(), 3usize),
        ("kimi-l2".into(), 3usize),
        ("ds-l2".into(), 3usize),
    ]);
    let fallback = select_resource_balanced(&req, &candidates, &pools, &all_busy, 3, now);
    assert_eq!(fallback.selected.unwrap().summary.preset_id, primary);
}

#[test]
fn select_resource_balanced_prefers_free_slot_nodes_before_full_pools() {
    let now = 40 * 86_400_000i64;
    let (mut candidates, pools) = balanced_fixture(now);
    // Simulate n252 agent_agy completely saturated (0/8 free) while n199 agent_claude is open.
    for c in &mut candidates {
        if c.node.node_name == "n252" {
            c.node.free_slots = 0;
        }
    }
    let empty_in_flight = BTreeMap::new();
    let l2_req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L2,
        urgency: TaskUrgency::Async,
        policy: RoutingPolicy::Auto,
        ..ResourceRoutingRequest::default()
    };
    let picked = select_resource_balanced(&l2_req, &candidates, &pools, &empty_in_flight, 3, now);
    let sel = picked.selected.expect("should pick open claude peer");
    assert_eq!(sel.summary.node_name, "n199");
    assert!(
        sel.summary.preset_id == "kimi-l2" || sel.summary.preset_id == "ds-l2",
        "expected open claude preset on n199, got {}",
        sel.summary.preset_id
    );

    // L3 task must NOT downgrade to L2 when only L2 nodes have free slots; falls back to agy-l3.
    let l3_req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L3,
        ..l2_req.clone()
    };
    let l3_picked =
        select_resource_balanced(&l3_req, &candidates, &pools, &empty_in_flight, 3, now);
    assert_eq!(l3_picked.selected.unwrap().summary.preset_id, "agy-l3");

    // Explicit lock still honors locked preset even when its node has free_slots == 0.
    let locked_req = ResourceRoutingRequest {
        lock: Some(ResourceLock::Preset {
            preset_id: "agy-l3".into(),
        }),
        ..l2_req
    };
    let locked =
        select_resource_balanced(&locked_req, &candidates, &pools, &empty_in_flight, 3, now);
    assert_eq!(locked.selected.unwrap().summary.preset_id, "agy-l3");
}

#[test]
fn fast_path_gates_clear_briefs_and_cascade_eval_reports_savings() {
    use super::super::eval_router::eval_cascade_offline_json;
    use serde_json::json;
    use spawn_core::grading::classify_axes_fast_path;

    let l1 = classify_axes_fast_path("Fix typo in README copyright badge");
    assert_eq!(l1.difficulty, TaskDifficulty::L1);
    assert_eq!(l1.urgency, TaskUrgency::Interactive);
    assert!(l1.high_confidence);
    assert_eq!(l1.reason, "clear_l1");

    let l2 = classify_axes_fast_path("Write a streaming CSV parser with property tests");
    assert_eq!(l2.difficulty, TaskDifficulty::L2);
    assert!(l2.high_confidence);
    assert_eq!(l2.reason, "clear_l2");

    let l3 = classify_axes_fast_path("Audit sandbox escape and auth bypass overnight");
    assert_eq!(l3.difficulty, TaskDifficulty::L3);
    assert_eq!(l3.urgency, TaskUrgency::Async);
    assert!(l3.high_confidence);
    assert_eq!(l3.reason, "clear_l3");

    let zero = classify_axes_fast_path("Adjust quarterly billing reconciliation behavior");
    assert!(!zero.high_confidence);
    assert_eq!(zero.reason, "no_signal_default");

    let l3_mech = classify_axes_fast_path("Fix typo in sandbox auth bypass docs");
    assert!(!l3_mech.high_confidence);
    assert_eq!(l3_mech.reason, "l3_with_mechanical_cue");

    let urg_conflict =
        classify_axes_fast_path("Production outage 500s right now, run batch check overnight");
    assert!(!urg_conflict.high_confidence);
    assert_eq!(urg_conflict.reason, "urgency_conflict");

    let cases = json!([
        {"id":"c1","prompt":"Fix typo in README badge link","difficulty":"l1","urgency":"interactive"},
        {"id":"c2","prompt":"Audit sandbox escape and privilege escalation in worker","difficulty":"l3","urgency":"interactive"},
        {"id":"c3","prompt":"Handle quarterly ledger reconciliation edge behavior","difficulty":"l2","urgency":"interactive"}
    ]);
    let rep = eval_cascade_offline_json(&cases.to_string()).unwrap();
    assert_eq!(rep["method"], "cascade-fast-path-rules", "{rep}");
    assert_eq!(rep["fast_path_cases"], 2, "{rep}");
    assert_eq!(rep["rule_fallback_cases"], 1, "{rep}");
    assert_eq!(rep["llm_cases"], 0, "{rep}");
    assert_eq!(rep["llm_saved_bps"], 6_666, "{rep}");
    assert_eq!(rep["fatal_l3_to_l1_misses"], 0, "{rep}");
}
