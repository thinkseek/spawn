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
