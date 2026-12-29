use serde_json::json;
use spawn_core::control::TaskEpisode;
use spawn_core::event::ModelProfile;
use spawn_core::grading::resource_router::RoutingPolicy;
use spawn_core::grading::{
    FrictionBucket, FrictionIncident, GradedPreset, PresetState, SkillGrade,
};
use spawn_postgres::TaskFriction;

use super::SystemFrictionView;
use super::drift_matrix::{DAY_MS, append_drift_and_harness_diagnostics};
use super::evaluator_report::{LiveEvalContext, api_evaluation_live};
use super::resource_routing::evaluate_live_replays;
use crate::model_prices::Prices;

pub(crate) fn api_evaluation(
    catalog: &[GradedPreset],
    nodes: &[spawn_postgres::NodeV1],
    episodes: &[TaskEpisode],
    prices: &Prices,
    friction: &spawn_core::grading::FrictionSummary,
    now_ms: i64,
) -> serde_json::Value {
    let view = SystemFrictionView {
        summary: friction.clone(),
        since_ms: super::friction_since_ms(catalog),
        recency: None,
    };
    let ctx = LiveEvalContext {
        friction: &view,
        activity: &[],
        now_ms,
        classifier_status: None,
        reprobe_interval_secs: None,
    };
    api_evaluation_live(catalog, nodes, episodes, prices, &ctx)
}

fn preset(id: &str, engine: &str, model: &str, grade: SkillGrade, since: i64) -> GradedPreset {
    GradedPreset {
        preset_id: id.into(),
        engine_label: engine.into(),
        model_label: model.into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 10,
        state: PresetState::Active,
        onboarded_grade: Some(grade),
        calibrated_grade: Some(grade),
        locked_grade: Some(grade),
        window_start_ms: since,
        cooling_until_ms: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
    }
}

fn ep(id: i64, p: &str, diff: &str, secs: i64, closed: i64, rej: u32) -> TaskEpisode {
    serde_json::from_value(json!({
        "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": format!("s{id}"), "brief": "task", "model": "default",
        "difficulty": diff, "preset_id": p, "first_preset_id": p,
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": 0, "quality_rejections": rej, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": id, "assigned_at_ms": closed - secs * 1_000,
        "delivered_at_ms": closed - secs * 1_000,
        "closed_at_ms": closed, "updated_at_ms": closed, "stages": []
    }))
    .expect("valid test episode")
}

fn assert_loss_attr_fields(attr: &serde_json::Value, since: i64) {
    assert_eq!(
        (
            &attr["system_friction"],
            &attr["system_friction_tasks"],
            &attr["system_friction_24h"],
            &attr["system_friction_tasks_24h"],
            &attr["window_since_ms"],
            &attr["primary_bottleneck"]
        ),
        (
            &json!(3),
            &json!(1),
            &json!(0),
            &json!(0),
            &json!(since),
            &json!("model_capability_or_speed")
        )
    );
    assert_eq!(
        (
            &attr["router_misclassification_tasks"],
            &attr["router_misclassification_tasks_24h"],
            &attr["model_capability_or_speed_tasks"],
            &attr["model_capability_or_speed_tasks_24h"],
            &attr["harness_compat_tasks"],
            &attr["harness_compat_tasks_24h"],
        ),
        (
            &attr["router_misclassification"],
            &attr["router_misclassification_24h"],
            &attr["model_capability_or_speed"],
            &attr["model_capability_or_speed_24h"],
            &attr["harness_compat"],
            &attr["harness_compat_24h"],
        )
    );
}

#[test]
fn timed_friction_view_exposes_24h_recency_samples_and_task_primary_bottleneck() {
    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let catalog = vec![
        preset("fast-l1", "agy", "gemini-helium-low", SkillGrade::L1, since),
        preset("steady-l2", "claude", "model-l2", SkillGrade::L2, since),
    ];
    let eps: Vec<_> = (0..10)
        .map(|i| {
            ep(
                i + 1,
                "steady-l2",
                "l2",
                200,
                now - 2 * DAY_MS + i * 1_000,
                1,
            )
        })
        .collect();
    let mk = |d: i64, w: u64, s: &str| TaskFriction {
        task_id: 501,
        mission_id: Some(1),
        recorded_at_ms: now - d * DAY_MS,
        incident: FrictionIncident {
            bucket: FrictionBucket::ControllerHostFault {},
            wasted_secs: w,
        },
        sample: Some(s.into()),
        judged: true,
    };
    let rows = vec![
        mk(4, 60, "oldest"),
        mk(3, 120, "older"),
        mk(2, 180, "latest host fault"),
    ];
    let view = SystemFrictionView::from_rows(&rows, 10, since, now);
    let rec = view.recency.as_ref().unwrap();
    assert_eq!(
        (rec.incidents_24h, rec.incidents_7d, rec.affected_tasks_24h),
        (0, 3, 0)
    );
    assert_eq!(
        rec.by_bucket[&FrictionBucket::ControllerHostFault {}]
            .2
            .as_deref(),
        Some("latest host fault")
    );
    let cls = json!({"mode": "auto", "effective_method": "llm-two-axis", "configured_endpoints": 2, "cooling_endpoints": 1, "primary_model": "model_api/test"});
    let ctx = LiveEvalContext {
        friction: &view,
        activity: &[],
        now_ms: now,
        classifier_status: Some(cls.clone()),
        reprobe_interval_secs: Some(3600),
    };
    let rep = api_evaluation_live(&catalog, &[], &eps, &Prices::built_in(), &ctx);
    assert_eq!(
        (&rep["reprobe_interval_secs"], &rep["classifier_status"]),
        (&json!(3600), &cls)
    );
    assert_loss_attr_fields(&rep["loss_attribution"], since);
    let row = rep["model_harness_leaderboard"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["preset_id"] == "steady-l2")
        .unwrap();
    assert_eq!(
        (
            &row["median_exec_secs"],
            &row["median_queue_secs"],
            &row["median_verify_secs"],
            &row["infra_fault_samples"]
        ),
        (&json!(200), &json!(0), &json!(30), &json!(0))
    );
    let fr = rep["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "friction:controller_host_fault")
        .unwrap();
    assert_eq!(fr["severity"], "info");
    assert!(fr["finding"].as_str().unwrap().contains("0 in 24h"));
}

#[test]
fn latency_only_drift_reports_before_after_and_medium_severity() {
    let mut drift_diags = Vec::new();
    append_drift_and_harness_diagnostics(
        &mut drift_diags,
        &[json!({
            "preset_id": "steady-l2", "drift_status": "degraded", "quality_drift": false, "latency_drift": true,
            "baseline_clean_pass_bps": 4000, "recent_clean_pass_bps": 8077, "baseline_samples": 5, "recent_samples": 52,
            "baseline_p80_secs": 1646, "recent_p80_secs": 2500, "p80_ratio_bps": 15188,
        })],
        &[],
    );
    assert_eq!(drift_diags[0]["severity"], "medium");
    assert_eq!(drift_diags[0]["rsi_command"], "spawn grade diagnose --json");
    assert!(
        drift_diags[0]["finding"]
            .as_str()
            .unwrap()
            .contains("40.0%->80.7% (n=5->52)")
    );
}

#[test]
fn live_replay_respects_preset_window_start_ms() {
    let now = 40 * DAY_MS;
    let catalog = vec![preset(
        "reset-l2",
        "claude",
        "model-l2",
        SkillGrade::L2,
        now - 5 * DAY_MS,
    )];
    let eps = vec![
        ep(1, "reset-l2", "l2", 100, now - 10 * DAY_MS, 0),
        ep(2, "reset-l2", "l2", 120, now - DAY_MS, 0),
    ];
    let reports = evaluate_live_replays(
        &catalog,
        &[],
        &eps,
        &Prices::built_in(),
        &[RoutingPolicy::Auto],
    );
    assert_eq!(reports[0].sample_coverage.total_records, 1);
}

#[test]
fn router_diag_reflects_24h_and_live_llm_classifier_and_canary_due() {
    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let catalog = vec![
        preset("l1-due", "agy", "gemini-helium-low", SkillGrade::L1, since),
        preset(
            "l2-fresh",
            "agy",
            "gemini-helium-high",
            SkillGrade::L2,
            since,
        ),
        preset(
            "l3-top",
            "agy",
            "gemini-helium-xhigh",
            SkillGrade::L3,
            since,
        ),
        preset("l2-emp", "claude", "model-l2", SkillGrade::L2, since),
    ];
    let mut eps: Vec<_> = (0..5)
        .map(|i| ep(i + 1, "l2-emp", "l2", 200, now - 4 * DAY_MS + i * 1_000, 0))
        .collect();
    let mut step = ep(99, "l2-emp", "l2", 300, now - 4 * DAY_MS, 2);
    step.preset_id = Some("l3-top".into());
    eps.push(step);
    let mut step2 = ep(100, "l2-emp", "l2", 300, now - 3 * DAY_MS, 1);
    step2.preset_id = Some("l3-top".into());
    eps.push(step2);
    let activity = vec![spawn_core::grading::PresetActivity {
        preset_id: "l2-fresh".into(),
        difficulty: spawn_core::grading::TaskDifficulty::L2,
        last_assigned_ms: now - 600_000,
    }];
    let view = SystemFrictionView::default();
    let cls = json!({"mode": "auto", "effective_method": "llm-two-axis", "configured_endpoints": 3, "cooling_endpoints": 0, "primary_model": "deepseek-chat"});
    let ctx = LiveEvalContext {
        friction: &view,
        activity: &activity,
        now_ms: now,
        classifier_status: Some(cls),
        reprobe_interval_secs: Some(3600),
    };
    let rep = api_evaluation_live(&catalog, &[], &eps, &Prices::built_in(), &ctx);
    assert_eq!(
        rep["loss_attribution"]["router_misclassification_24h"],
        json!(0)
    );
    let rd = rep["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "router:misclassification")
        .unwrap();
    assert_eq!(rd["severity"], "info");
    assert!(rd["finding"].as_str().unwrap().contains("(0 in 24h)"));
    let act = rd["recommended_action"].as_str().unwrap();
    assert!(act.contains("llm-two-axis is active") && !act.contains("Enable llm-two-axis"));
    let due_of = |id: &str| {
        rep["model_harness_leaderboard"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["preset_id"] == id)
            .unwrap()["canary_due"]
            .as_bool()
            .unwrap()
    };
    assert_eq!(
        (
            due_of("l1-due"),
            due_of("l2-fresh"),
            due_of("l3-top"),
            due_of("l2-emp")
        ),
        (true, false, false, false)
    );
}

#[test]
fn sla_breach_blames_system_friction_when_exec_within_sla_and_gate_pushes_over() {
    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let catalog = vec![
        preset(
            "l3-top",
            "agy",
            "gemini-helium-xhigh",
            SkillGrade::L3,
            since,
        ),
        preset("l2-weak", "claude", "model-l2", SkillGrade::L2, since),
    ];
    let mut eps: Vec<_> = (0..5)
        .map(|i| {
            let base = now - 2 * DAY_MS + i * 1_000_000;
            serde_json::from_value(json!({
                "task_id": i + 1, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
                "session_id": format!("s{i}"), "brief": "task", "model": "default",
                "difficulty": "l2", "preset_id": "l3-top", "first_preset_id": "l3-top",
                "pinned": false, "state": "landed", "outcome": "landed",
                "rework": 0, "quality_rejections": 0, "reroutes": 0,
                "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
                "review_sync_points": [], "gate_verdicts": [],
                "assigned_seq": i + 1, "assigned_at_ms": base,
                "delivered_at_ms": base + 16_000,
                "closed_at_ms": base + 468_000, "updated_at_ms": base + 468_000,
                "stages": [
                    {"event_seq": 1, "at_ms": base + 16_000, "kind": "TaskDelivered"},
                    {"event_seq": 2, "at_ms": base + 275_000, "kind": "TaskReported"},
                    {"event_seq": 3, "at_ms": base + 452_000, "kind": "TaskGated"},
                    {"event_seq": 4, "at_ms": base + 468_000, "kind": "TaskLanded"}
                ]
            }))
            .unwrap()
        })
        .collect();
    for i in 0..5 {
        eps.push(ep(
            20 + i,
            "l2-weak",
            "l2",
            400,
            now - 2 * DAY_MS + i * 1_000,
            u32::from(i < 3),
        ));
    }
    let view = SystemFrictionView::default();
    let ctx = LiveEvalContext {
        friction: &view,
        activity: &[],
        now_ms: now,
        classifier_status: None,
        reprobe_interval_secs: None,
    };
    let rep = api_evaluation_live(&catalog, &[], &eps, &Prices::built_in(), &ctx);
    let d = rep["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "sla-breach:l2:interactive")
        .unwrap();
    assert_eq!(d["blame_bucket"], json!("system_friction"));
    assert!(
        d["finding"]
            .as_str()
            .unwrap()
            .contains("exec 259s, q/verify 193s")
    );
}

#[test]
fn active_rework_secs_excludes_idle_pause_and_preserves_fallback() {
    use spawn_core::grading::resource_router::PeerOutcome;
    let base = 40 * DAY_MS;
    let gap = 4 * 3_600_000;
    let paused: TaskEpisode = serde_json::from_value(json!({
        "task_id": 1, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": "s1", "brief": "rework", "model": "default",
        "difficulty": "l2", "preset_id": "p1", "first_preset_id": "p1",
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": 1, "quality_rejections": 1, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 2, "reports": 2,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": 1, "assigned_at_ms": base,
        "first_delivered_at_ms": base, "delivered_at_ms": base + 200_000 + gap,
        "closed_at_ms": base + 310_000 + gap, "updated_at_ms": base + 310_000 + gap,
        "stages": [
            {"event_seq": 1, "at_ms": base, "kind": "TaskDelivered"},
            {"event_seq": 2, "at_ms": base + 150_000, "kind": "TaskReported"},
            {"event_seq": 3, "at_ms": base + 200_000, "kind": "TaskGated"},
            {"event_seq": 4, "at_ms": base + 200_000 + gap, "kind": "TaskDelivered"},
            {"event_seq": 5, "at_ms": base + 260_000 + gap, "kind": "TaskReported"},
            {"event_seq": 6, "at_ms": base + 300_000 + gap, "kind": "TaskGated"},
            {"event_seq": 7, "at_ms": base + 310_000 + gap, "kind": "TaskLanded"}
        ]
    }))
    .unwrap();
    let obs = super::resource_routing::observation_from_episode(&paused).unwrap();
    assert!(matches!(
        obs.outcome,
        PeerOutcome::QualityRework {
            rework_secs: 100,
            ..
        }
    ));
    let legacy: TaskEpisode = serde_json::from_value(json!({
        "task_id": 2, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": "s2", "brief": "legacy", "model": "default",
        "difficulty": "l2", "preset_id": "p1", "first_preset_id": "p1",
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": 1, "quality_rejections": 1, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": 2, "assigned_at_ms": base,
        "delivered_at_ms": base, "closed_at_ms": base + 500_000, "updated_at_ms": base + 500_000,
        "stages": [
            {"event_seq": 1, "at_ms": base, "kind": "TaskDelivered"},
            {"event_seq": 2, "at_ms": base + 150_000, "kind": "TaskReported"},
            {"event_seq": 3, "at_ms": base + 200_000, "kind": "TaskGated"}
        ]
    }))
    .unwrap();
    let leg_obs = super::resource_routing::observation_from_episode(&legacy).unwrap();
    assert!(matches!(
        leg_obs.outcome,
        PeerOutcome::QualityRework {
            rework_secs: 300,
            ..
        }
    ));
}
