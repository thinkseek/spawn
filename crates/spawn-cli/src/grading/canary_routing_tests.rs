use std::collections::BTreeMap;

use serde_json::json;
use spawn_core::control::TaskEpisode;
use spawn_core::grading::{
    GradedPreset, PresetActivity, PresetState, SkillGrade, TaskDifficulty, TaskUrgency,
};

use super::canary_routing_verified::{
    CanaryAdmissibilityInput, CanaryPresetReadiness, SpawnCanaryRoutingCanaryVerdict as Verdict,
    spawn_canary_routing_canary_context_allowed, spawn_canary_routing_decide_canary_admissibility,
};
use super::resource_routing::{AsyncCanaryInputs, select_async_canary_preset};

fn test_preset(id: &str, engine: &str, model: &str, grade: SkillGrade) -> GradedPreset {
    GradedPreset {
        preset_id: id.to_string(),
        engine_label: engine.to_string(),
        model_label: model.to_string(),
        model_profile: spawn_core::event::ModelProfile::Default,
        execution_profile: None,
        cost_rank: 100,
        state: PresetState::Active,
        onboarded_grade: Some(grade),
        calibrated_grade: Some(grade),
        locked_grade: Some(grade),
        window_start_ms: 0,
        cooling_until_ms: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
        async_only: false,
    }
}

#[test]
fn canary_routing_verified_kernel_enforces_all_invariants() {
    for code in 0..=9 {
        let v = Verdict::from_i32(code).expect("known verdict code");
        assert_eq!(v.as_i32(), code);
    }
    assert_eq!(Verdict::from_i32(-1), None);
    assert_eq!(Verdict::from_i32(10), None);

    // Exhaustive check over small domain covering every Cairn rule.
    for target_grade in [0, 1, 2, 3, 4] {
        for preset_grade in [0, 1, 2, 3] {
            for urgency_async in [false, true] {
                for interval in [-1i64, 0, 1_000, i64::MAX] {
                    let ctx_ok = spawn_canary_routing_canary_context_allowed(
                        target_grade,
                        urgency_async,
                        interval,
                    );
                    assert_eq!(
                        ctx_ok,
                        urgency_async
                            && (1..=2).contains(&target_grade)
                            && interval > 0
                            && interval < i64::MAX
                    );

                    for elapsed in [0i64, 999, 1_000, 5_000] {
                        for in_flight in [-1, 0, 1, 2] {
                            for peer_suff in [false, true] {
                                for preset_readiness in [
                                    CanaryPresetReadiness::Ready,
                                    CanaryPresetReadiness::NotRoutable,
                                    CanaryPresetReadiness::Cooling,
                                ] {
                                    let v = spawn_canary_routing_decide_canary_admissibility(
                                        CanaryAdmissibilityInput {
                                            target_grade,
                                            preset_grade,
                                            urgency_async,
                                            reprobe_interval_ms: interval,
                                            elapsed_ms: elapsed,
                                            in_flight,
                                            peer_evidence_sufficient: peer_suff,
                                            preset_readiness,
                                        },
                                    );
                                    let expected_allowed = urgency_async
                                        && (1..=2).contains(&target_grade)
                                        && interval > 0
                                        && interval < i64::MAX
                                        && preset_readiness == CanaryPresetReadiness::Ready
                                        && preset_grade == target_grade
                                        && in_flight == 0
                                        && !peer_suff
                                        && elapsed >= interval;
                                    assert_eq!(v == Verdict::CanaryAllowed, expected_allowed);
                                    if target_grade == 3 {
                                        assert_ne!(v, Verdict::CanaryAllowed);
                                    }
                                    if in_flight != 0 {
                                        assert_ne!(v, Verdict::CanaryAllowed);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn canary_episode(id: i64, preset: &str, diff: TaskDifficulty, ts: i64) -> TaskEpisode {
    serde_json::from_value(json!({
        "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": format!("s{id}"), "brief": "canary", "model": "default",
        "difficulty": diff.as_str(), "preset_id": preset, "first_preset_id": preset,
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": 0, "quality_rejections": 0, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": id, "assigned_at_ms": ts, "delivered_at_ms": ts,
        "closed_at_ms": ts + 120_000, "updated_at_ms": ts + 120_000,
        "stages": []
    }))
    .expect("valid canary test episode")
}

fn canary_catalog() -> Vec<GradedPreset> {
    vec![
        test_preset("l1-due", "claude", "m-l1", SkillGrade::L1),
        test_preset("l1-busy", "claude", "m-l1b", SkillGrade::L1),
        test_preset("l2-recent", "claude", "m-l2r", SkillGrade::L2),
        test_preset("l2-suff", "claude", "m-l2s", SkillGrade::L2),
        test_preset("l2-due", "claude", "m-l2d", SkillGrade::L2),
        test_preset("l3-never", "agy", "m-l3", SkillGrade::L3),
    ]
}

#[test]
fn async_canary_selection_enforces_l1_l2_interval_in_flight_and_evidence() {
    let day = 86_400_000i64;
    let now = 30 * day;
    let iv = 6 * 3_600_000i64;
    let catalog = canary_catalog();
    let episodes: Vec<_> = (1..=5)
        .map(|id| canary_episode(id, "l2-suff", TaskDifficulty::L2, now - 2 * day))
        .collect();
    let activity = vec![
        PresetActivity {
            preset_id: "l2-recent".into(),
            difficulty: TaskDifficulty::L2,
            last_assigned_ms: now - iv + 1_000,
        },
        PresetActivity {
            preset_id: "l2-due".into(),
            difficulty: TaskDifficulty::L2,
            last_assigned_ms: now - iv,
        },
    ];
    let in_flight = BTreeMap::from([("l1-busy".into(), 1usize)]);
    let inputs = AsyncCanaryInputs {
        catalog: &catalog,
        episodes: &episodes,
        activity: &activity,
        in_flight: &in_flight,
    };

    // L1 async picks l1-due (skips l1-busy with in_flight=1).
    let l1_pick = select_async_canary_preset(
        TaskDifficulty::L1,
        TaskUrgency::Async,
        &inputs,
        (now, iv),
        |_| true,
    )
    .expect("L1 async canary should pick l1-due");
    assert_eq!(l1_pick.preset_id, "l1-due");
    assert!(l1_pick.reprobe);

    // L2 async picks l2-due (skips l2-recent and l2-suff).
    let l2_pick = select_async_canary_preset(
        TaskDifficulty::L2,
        TaskUrgency::Async,
        &inputs,
        (now, iv),
        |_| true,
    )
    .expect("L2 async canary should pick l2-due");
    assert_eq!(l2_pick.preset_id, "l2-due");
    assert!(l2_pick.reprobe);

    // Interactive, L3, interval=0, and interval=i64::MAX all return None.
    assert!(
        select_async_canary_preset(
            TaskDifficulty::L2,
            TaskUrgency::Interactive,
            &inputs,
            (now, iv),
            |_| true,
        )
        .is_none()
    );
    assert!(
        select_async_canary_preset(
            TaskDifficulty::L3,
            TaskUrgency::Async,
            &inputs,
            (now, iv),
            |_| true
        )
        .is_none()
    );
    assert!(
        select_async_canary_preset(
            TaskDifficulty::L2,
            TaskUrgency::Async,
            &inputs,
            (now, 0),
            |_| true
        )
        .is_none()
    );
    assert!(
        select_async_canary_preset(
            TaskDifficulty::L2,
            TaskUrgency::Async,
            &inputs,
            (now, i64::MAX),
            |_| true,
        )
        .is_none()
    );

    // Interval not elapsed for l2-recent when l2-due is ineligible.
    assert!(
        select_async_canary_preset(
            TaskDifficulty::L2,
            TaskUrgency::Async,
            &inputs,
            (now, iv),
            |id| id != "l2-due",
        )
        .is_none()
    );
}
