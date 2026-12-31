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
        async_only: false,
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

fn active_node(name: &str, beat_ms: Option<i64>) -> spawn_postgres::NodeV1 {
    spawn_postgres::NodeV1 {
        name: name.into(),
        status: spawn_postgres::NodeStatus::Active,
        last_beat_ms: beat_ms,
        ..Default::default()
    }
}

fn staged_ep(id: i64, p: &str, diff: &str, base: i64, q: i64, ex: i64, ve: i64) -> TaskEpisode {
    let del = base + q * 1_000;
    let rep = del + ex * 1_000;
    let gat = rep + ve * 1_000;
    serde_json::from_value(json!({
        "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": format!("s{id}"), "brief": "task", "model": "default",
        "difficulty": diff, "preset_id": p, "first_preset_id": p,
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": 0, "quality_rejections": 0, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": id, "assigned_at_ms": base, "delivered_at_ms": del,
        "closed_at_ms": gat + 1_000, "updated_at_ms": gat + 1_000,
        "stages": [
            {"event_seq": 1, "at_ms": del, "kind": "TaskDelivered"},
            {"event_seq": 2, "at_ms": rep, "kind": "TaskReported"},
            {"event_seq": 3, "at_ms": gat, "kind": "TaskGated"},
            {"event_seq": 4, "at_ms": gat + 1_000, "kind": "TaskLanded"}
        ]
    }))
    .expect("valid staged episode")
}

fn closed_ep(id: i64, p: &str, diff: &str, outcome: &str, closed: i64, rej: u32) -> TaskEpisode {
    let mut e = ep(id, p, diff, 60, closed, rej);
    e.outcome = serde_json::from_value(json!(outcome)).expect("valid outcome");
    e
}

fn eval_with_nodes(
    catalog: &[GradedPreset],
    nodes: &[spawn_postgres::NodeV1],
    episodes: &[TaskEpisode],
    friction: &SystemFrictionView,
    now_ms: i64,
) -> serde_json::Value {
    let ctx = LiveEvalContext {
        friction,
        activity: &[],
        now_ms,
        classifier_status: None,
        reprobe_interval_secs: None,
    };
    api_evaluation_live(catalog, nodes, episodes, &Prices::built_in(), &ctx)
}

#[test]
fn pillars_performance_waterfall_percentiles_score_and_ceiling() {
    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let catalog = vec![preset("p-l2", "claude", "model-l2", SkillGrade::L2, since)];
    let q = [10, 10, 20, 20, 20, 30, 30, 40, 50, 100];
    let ex = [100, 120, 140, 160, 180, 200, 220, 240, 260, 300];
    let ve = [30, 30, 30, 40, 40, 50, 50, 60, 80, 120];
    let eps: Vec<_> = (0..10)
        .map(|i| {
            let idx = i64::try_from(i).expect("small index");
            staged_ep(
                idx + 1,
                "p-l2",
                "l2",
                now - 2 * DAY_MS + idx * 10_000,
                q[i],
                ex[i],
                ve[i],
            )
        })
        .collect();
    let rep = eval_with_nodes(&catalog, &[], &eps, &SystemFrictionView::default(), now);
    let p = &rep["pillars"]["performance"];
    assert_eq!(p["samples"], json!(10));
    assert_eq!(
        p["waterfall"]["queue"],
        json!({"p50_secs": 20, "p90_secs": 50})
    );
    assert_eq!(
        p["waterfall"]["prep"],
        json!({"p50_secs": 15, "p90_secs": 15})
    );
    assert_eq!(
        p["waterfall"]["exec"],
        json!({"p50_secs": 180, "p90_secs": 260})
    );
    assert_eq!(
        p["waterfall"]["verify"],
        json!({"p50_secs": 40, "p90_secs": 80})
    );
    assert_eq!(
        (&p["total_p50_secs"], &p["total_p90_secs"]),
        (&json!(255), &json!(405))
    );
    assert_eq!(
        (&p["dominant_stage"], &p["dominant_share_pct"], &p["score"]),
        (&json!("exec"), &json!(71), &json!(47))
    );
    assert_eq!(
        p["ceiling_target"],
        json!({"stage": "exec", "current_p90_secs": 260, "target_p90_secs": 195, "label": "exec p90 260s -> 195s"})
    );

    let empty = eval_with_nodes(&catalog, &[], &[], &SystemFrictionView::default(), now);
    let ep_val = &empty["pillars"]["performance"];
    assert_eq!(
        (
            &ep_val["samples"],
            &ep_val["score"],
            &ep_val["ceiling_target"]
        ),
        (&json!(0), &json!(0), &json!(null))
    );
    assert_eq!(ep_val["dominant_stage"], json!("queue"));
}

#[test]
fn pillars_stability_metrics_and_score() {
    let (now, since) = (40 * DAY_MS, 10 * DAY_MS);
    let catalog = vec![preset("p-l2", "claude", "model-l2", SkillGrade::L2, since)];
    let mut eps: Vec<_> = (0..5)
        .map(|i| {
            closed_ep(
                i + 1,
                "p-l2",
                "l2",
                "landed",
                now - 15 * DAY_MS + i * 1_000,
                0,
            )
        })
        .collect();
    for i in 0..5 {
        eps.push(closed_ep(
            10 + i,
            "p-l2",
            "l2",
            "landed",
            now - 2 * DAY_MS + i * 1_000,
            u32::from(i < 2),
        ));
    }
    eps.push(closed_ep(20, "p-l2", "l2", "aborted", now - DAY_MS, 0));
    eps.push(closed_ep(
        21,
        "p-l2",
        "l2",
        "aborted",
        now - DAY_MS + 1_000,
        0,
    ));
    let n1 = active_node("n1", Some(now - 30_000));
    let mut n2 = active_node("n2", Some(now - 30_000));
    n2.degraded = true;
    n2.host_fault_strikes = 2;
    let mut n3 = active_node("n3", Some(now - 200_000));
    n3.host_fault_strikes = 1;
    let mut n4 = active_node("n4", Some(now - 10_000));
    n4.status = spawn_postgres::NodeStatus::Revoked;
    let rows: Vec<_> = (0..3)
        .map(|i| TaskFriction {
            task_id: 900 + i,
            mission_id: Some(1),
            recorded_at_ms: now - 3_600_000,
            incident: FrictionIncident {
                bucket: FrictionBucket::ControllerHostFault {},
                wasted_secs: 30,
            },
            sample: None,
            judged: true,
        })
        .collect();
    let fr = SystemFrictionView::from_rows(&rows, 10, since, now);
    let rep = eval_with_nodes(&catalog, &[n1, n2, n3, n4], &eps, &fr, now);
    let s = &rep["pillars"]["stability"];
    assert_eq!(s["clean_first_pass_pct"], json!(80));
    assert_eq!(s["infra_friction_tax_bps"], json!(1666));
    assert_eq!(s["friction_incidents_24h"], json!(3));
    assert_eq!(
        (&s["healthy_nodes"], &s["total_nodes"]),
        (&json!(1), &json!(3))
    );
    assert_eq!(
        (
            &s["active_host_fault_strikes"],
            &s["drifted_presets"],
            &s["score"]
        ),
        (&json!(3), &json!(1), &json!(17))
    );
    let nd = rep["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "pillar:stability:degraded-nodes")
        .expect("degraded nodes diag");
    assert_eq!(nd["severity"], json!("high"));
}

fn test_quota(
    (engine, profile, family): (&str, &str, &str),
    rem: u8,
    reset: Option<i64>,
    fp: Option<&str>,
    label: Option<&str>,
    disabled: bool,
) -> spawn_postgres::NodeLocalQuota {
    spawn_postgres::NodeLocalQuota {
        engine: engine.into(),
        profile: profile.into(),
        family: family.into(),
        remaining_pct: Some(rem),
        reset_at_ms: reset,
        account_fp: fp.map(Into::into),
        account_label: label.map(Into::into),
        disabled,
        ..Default::default()
    }
}

fn resource_fixture_nodes(now: i64) -> [spawn_postgres::NodeV1; 3] {
    let (mut n1, mut n2, mut n3) = (
        active_node("n1", Some(now - 10_000)),
        active_node("n2", Some(now - 10_000)),
        active_node("n3", Some(now - 10_000)),
    );
    (n1.cpu_pct_tenths, n1.mem_total_bytes, n1.mem_avail_bytes) =
        (Some(255), Some(1_000), Some(400));
    (n2.cpu_pct_tenths, n2.mem_total_bytes, n2.mem_avail_bytes) =
        (Some(300), Some(1_000), Some(200));
    n1.local_quotas = vec![
        test_quota(
            ("agy", "pro1", "gemini"),
            80,
            Some(now + 30 * 60_000),
            Some("fp-shared"),
            Some("acct-1"),
            false,
        ),
        test_quota(
            ("codex", "work", "codex"),
            40,
            Some(now + 10 * 60_000),
            None,
            None,
            false,
        ),
    ];
    n2.local_quotas = vec![
        test_quota(
            ("agy", "pro2", "gemini"),
            10,
            None,
            Some("fp-shared"),
            None,
            false,
        ),
        test_quota(
            ("agy", "off", "gemini"),
            90,
            Some(now + 10 * 60_000),
            Some("fp-off"),
            None,
            true,
        ),
    ];
    (n3.status, n3.cpu_pct_tenths) = (spawn_postgres::NodeStatus::Revoked, Some(999));
    n3.local_quotas = vec![test_quota(
        ("agy", "rev", "gemini"),
        100,
        None,
        Some("fp-rev"),
        None,
        false,
    )];
    [n1, n2, n3]
}

#[test]
fn pillars_resource_goodput_overspend_cpu_mem_and_deduped_quotas() {
    let (now, since) = (40 * DAY_MS, 10 * DAY_MS);
    let catalog = vec![
        preset("p-l1", "agy", "m1", SkillGrade::L1, since),
        preset("p-l2", "claude", "m2", SkillGrade::L2, since),
        preset("p-l3", "agy", "m3", SkillGrade::L3, since),
    ];
    let eps = vec![
        closed_ep(1, "p-l2", "l2", "landed", now - DAY_MS, 0),
        closed_ep(2, "p-l2", "l2", "landed", now - DAY_MS, 0),
        closed_ep(3, "p-l3", "l1", "landed", now - DAY_MS, 0),
        closed_ep(4, "p-l3", "l2", "accepted", now - DAY_MS, 0),
        closed_ep(5, "p-l1", "l1", "over_budget", now - DAY_MS, 0),
        closed_ep(6, "p-l2", "l2", "cancelled", now - DAY_MS, 0),
    ];
    let nodes = resource_fixture_nodes(now);
    let rep = eval_with_nodes(&catalog, &nodes, &eps, &SystemFrictionView::default(), now);
    let r = &rep["pillars"]["resource"];
    assert_eq!(
        (&r["goodput_pct"], &r["l3_overspend_pct"]),
        (&json!(80), &json!(33))
    );
    assert_eq!(
        (&r["fleet_cpu_pct"], &r["fleet_mem_used_pct"]),
        (&json!(27.8), &json!(70.0))
    );
    assert_eq!(
        (
            r["local_quotas"].as_array().unwrap().len(),
            &r["local_quotas"][0]["remaining_pct"]
        ),
        (3, &json!(80))
    );
    assert_eq!(
        (
            &r["quota_headroom_pct"],
            &r["near_expiry_unused_buckets"],
            &r["score"]
        ),
        (&json!(60), &json!(1), &json!(61))
    );
    let exp = rep["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "pillar:resource:expiring-quota")
        .expect("expiring quota diag");
    let f = exp["finding"].as_str().unwrap();
    assert!(
        f.contains('1') && f.contains("80%"),
        "unexpected finding: {f}"
    );
    let bare = eval_with_nodes(&catalog, &[], &eps, &SystemFrictionView::default(), now);
    let br = &bare["pillars"]["resource"];
    assert_eq!(
        (
            &br["fleet_cpu_pct"],
            &br["fleet_mem_used_pct"],
            &br["score"]
        ),
        (&json!(null), &json!(null), &json!(76))
    );
}

#[test]
fn pillars_steering_modes_diagnostics_and_tie_break() {
    use spawn_postgres::NodeLocalQuota;
    let (now, since) = (60 * DAY_MS, 10 * DAY_MS);
    let catalog = vec![
        preset("p-l2", "claude", "m2", SkillGrade::L2, since),
        preset("p-l3", "agy", "m3", SkillGrade::L3, since),
    ];
    let eps_healthy = vec![staged_ep(1, "p-l2", "l2", now - 35 * DAY_MS, 20, 20, 20)];
    let healthy = eval_with_nodes(
        &catalog,
        &[active_node("n1", Some(now - 5_000))],
        &eps_healthy,
        &SystemFrictionView::default(),
        now,
    );
    let hp = &healthy["pillars"];
    assert_eq!(
        (&hp["rsi_mode"], &hp["weakest_pillar"]),
        (&json!("ceiling_raising"), &json!("performance"))
    );
    assert_eq!(
        (
            &hp["performance"]["score"],
            &hp["stability"]["score"],
            &hp["resource"]["score"]
        ),
        (&json!(100), &json!(100), &json!(100))
    );

    let mut eps_tie: Vec<_> = (0..7)
        .map(|i| {
            staged_ep(
                i + 1,
                "p-l2",
                "l2",
                now - 35 * DAY_MS + i * 1_000,
                20,
                20,
                20,
            )
        })
        .collect();
    for i in 0..3 {
        eps_tie.push(closed_ep(
            10 + i,
            "p-l3",
            "l2",
            "landed",
            now - 35 * DAY_MS,
            0,
        ));
    }
    let mut tn = active_node("n1", Some(now - 5_000));
    tn.drained = true;
    let tie = eval_with_nodes(
        &catalog,
        &[tn],
        &eps_tie,
        &SystemFrictionView::default(),
        now,
    );
    assert_eq!(tie["pillars"]["stability"]["score"], json!(90));
    assert_eq!(tie["pillars"]["resource"]["score"], json!(90));
    assert_eq!(tie["pillars"]["weakest_pillar"], json!("stability"));

    let eps_low = vec![
        staged_ep(1, "p-l3", "l2", now - DAY_MS, 10, 200, 10),
        closed_ep(2, "p-l3", "l1", "over_budget", now - DAY_MS, 0),
    ];
    let mut dn = active_node("n1", Some(now - 5_000));
    dn.degraded = true;
    dn.local_quotas = vec![NodeLocalQuota {
        engine: "agy".into(),
        profile: "p".into(),
        family: "gemini".into(),
        remaining_pct: Some(85),
        reset_at_ms: Some(now + 15 * 60_000),
        ..Default::default()
    }];
    let low = eval_with_nodes(
        &catalog,
        &[dn],
        &eps_low,
        &SystemFrictionView::default(),
        now,
    );
    assert_eq!(low["pillars"]["rsi_mode"], json!("floor_raising"));
    let ids: std::collections::BTreeSet<_> = low["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    for want in [
        "pillar:performance:dominant-stage:exec",
        "pillar:resource:l3-overspend",
        "pillar:resource:goodput",
        "pillar:resource:expiring-quota",
        "pillar:stability:degraded-nodes",
    ] {
        assert!(ids.contains(want), "missing {want} in {ids:?}");
    }
}

fn canary_test_node(
    name: &str,
    engine: &str,
    models: &serde_json::Value,
    now: i64,
) -> spawn_postgres::NodeV1 {
    let caps = json!({ format!("agent_{engine}"): 8 });
    spawn_postgres::NodeV1 {
        name: name.into(),
        node_id: Some(name.into()),
        cell_id: "c0".into(),
        status: spawn_postgres::NodeStatus::Active,
        drained: false,
        degraded: false,
        outage: spawn_postgres::NodeOutage::Clear,
        host_fault_strikes: 0,
        boot_id: None,
        beat_seq: 1,
        last_beat_ms: Some(now),
        spec_sha256: None,
        spec: Some(json!({
            "capacities_total": caps,
            "engine_models": { engine: models }
        })),
        warm_bases: Vec::new(),
        power: None,
        build_sha: None,
        node_version: None,
        load1_milli: Some(0),
        cpu_pct_tenths: Some(10),
        mem_available_mb: Some(65_536),
        mem_total_bytes: None,
        mem_avail_bytes: None,
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        capacities: Some(caps),
        beat_check: spawn_postgres::NodeBeatCheck::default(),
        beat_state: Some("idle".into()),
        unready_reasons: Vec::new(),
        scratch_free_mb: None,
        scratch_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        disks: Vec::new(),
        upgrade: None,
        guardian: None,
        gate_toolchain: None,
        local_quotas: Vec::new(),
    }
}

fn timed_stage_ep(
    id: i64,
    preset_id: &str,
    diff: spawn_core::grading::TaskDifficulty,
    ts: i64,
    exec_secs: i64,
    verify_secs: i64,
    rework: u32,
) -> TaskEpisode {
    let delivered = ts + 4_000;
    let reported = delivered + exec_secs * 1_000;
    let verified = reported + verify_secs * 1_000;
    serde_json::from_value(json!({
        "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": format!("s{id}"), "brief": "task", "model": "default",
        "difficulty": diff.as_str(), "preset_id": preset_id, "first_preset_id": preset_id,
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": rework, "quality_rejections": rework, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": id, "assigned_at_ms": ts, "first_delivered_at_ms": delivered,
        "delivered_at_ms": delivered, "closed_at_ms": verified, "updated_at_ms": verified,
        "stages": [
            {"event_seq": 1, "at_ms": delivered, "kind": "TaskDelivered"},
            {"event_seq": 2, "at_ms": reported, "kind": "TaskReported"},
            {"event_seq": 3, "at_ms": verified, "kind": "TaskGated"},
            {"event_seq": 4, "at_ms": verified, "kind": "TaskLanded"}
        ]
    }))
    .expect("valid timed stage episode")
}

fn sel_id(s: &spawn_core::grading::resource_router::ResourceSelectionDecision) -> &str {
    s.selected.as_ref().unwrap().summary.preset_id.as_str()
}

fn sel_secs(s: &spawn_core::grading::resource_router::ResourceSelectionDecision) -> u64 {
    s.selected
        .as_ref()
        .unwrap()
        .summary
        .estimate
        .time
        .total_expected_secs
}

fn canary_test_catalog() -> (Vec<GradedPreset>, Vec<spawn_postgres::NodeV1>, i64) {
    let now = 40 * DAY_MS;
    let locked = |id: &str, model: &str, grade: SkillGrade| {
        let mut p = preset(id, "agy", model, grade, 0);
        p.locked_grade = Some(grade);
        p
    };
    let catalog = vec![
        locked("agy-helium-low", "gemini-helium-low", SkillGrade::L1),
        locked("agy-helium-medium", "gemini-helium-medium", SkillGrade::L1),
        locked("agy-hydrogen-high", "gemini-hydrogen-high", SkillGrade::L2),
        locked(
            "agy-hydrogen-medium",
            "gemini-hydrogen-medium",
            SkillGrade::L2,
        ),
        preset(
            "agy-helium-xhigh",
            "agy",
            "gemini-helium-xhigh",
            SkillGrade::L3,
            0,
        ),
    ];
    let nodes = vec![canary_test_node(
        "n252",
        "agy",
        &json!([
            "gemini-helium-low",
            "gemini-helium-medium",
            "gemini-hydrogen-high",
            "gemini-hydrogen-medium",
            "gemini-helium-xhigh"
        ]),
        now,
    )];
    (catalog, nodes, now)
}

fn canary_route_auto(
    catalog: &[GradedPreset],
    nodes: &[spawn_postgres::NodeV1],
    eps: &[TaskEpisode],
    diff: spawn_core::grading::TaskDifficulty,
    now: i64,
) -> spawn_core::grading::resource_router::ResourceSelectionDecision {
    use spawn_core::grading::TaskUrgency;
    use spawn_core::grading::resource_router::{ResourceRoutingRequest, select_resource};

    let (cands, pools) = super::resource_routing::build_live_candidates(
        catalog,
        nodes,
        eps,
        &Prices::built_in(),
        diff,
        now,
    );
    let req = ResourceRoutingRequest {
        difficulty: diff,
        urgency: TaskUrgency::Interactive,
        policy: RoutingPolicy::Auto,
        ..Default::default()
    };
    select_resource(&req, &cands, &pools, now)
}

fn slow_xhigh_episodes(now: i64) -> Vec<TaskEpisode> {
    use spawn_core::grading::TaskDifficulty;

    let mut eps: Vec<_> = (1..=48)
        .map(|id| {
            timed_stage_ep(
                id,
                "agy-helium-xhigh",
                TaskDifficulty::L3,
                now - 2 * DAY_MS,
                259,
                193,
                0,
            )
        })
        .collect();
    eps.push(timed_stage_ep(
        49,
        "agy-helium-low",
        TaskDifficulty::L1,
        now - 2 * DAY_MS,
        90,
        30,
        0,
    ));
    eps
}

#[test]
fn interactive_sla_canary_probes_l1_and_l2_and_respects_guardrails() {
    use std::collections::BTreeMap;

    use spawn_core::grading::{PresetActivity, TaskDifficulty, TaskUrgency};

    use super::resource_routing::{
        AsyncCanaryInputs, select_async_canary_preset, select_interactive_sla_canary_preset,
    };

    let iv = 3_600_000i64;
    let (catalog, nodes, now) = canary_test_catalog();
    let slow_l3_eps = slow_xhigh_episodes(now);
    let l1_sel = canary_route_auto(&catalog, &nodes, &slow_l3_eps, TaskDifficulty::L1, now);
    let l2_sel = canary_route_auto(&catalog, &nodes, &slow_l3_eps, TaskDifficulty::L2, now);
    let l3_sel = canary_route_auto(&catalog, &nodes, &slow_l3_eps, TaskDifficulty::L3, now);
    assert_eq!(sel_id(&l1_sel), "agy-helium-xhigh");
    assert_eq!(sel_id(&l2_sel), "agy-helium-xhigh");
    assert!(sel_secs(&l1_sel) > 300 && sel_secs(&l2_sel) > 420);

    let act = |id: &str, diff: TaskDifficulty, ms: i64| PresetActivity {
        preset_id: id.into(),
        difficulty: diff,
        last_assigned_ms: ms,
    };
    let activity = vec![
        act("agy-helium-low", TaskDifficulty::L1, now - 30 * 60_000),
        act("agy-helium-medium", TaskDifficulty::L1, now - 2 * DAY_MS),
        act("agy-hydrogen-high", TaskDifficulty::L2, now - 2 * DAY_MS),
        act("agy-hydrogen-medium", TaskDifficulty::L2, now - 3 * DAY_MS),
    ];
    let empty_flight = BTreeMap::new();
    let inputs = AsyncCanaryInputs {
        catalog: &catalog,
        episodes: &slow_l3_eps,
        activity: &activity,
        in_flight: &empty_flight,
    };
    assert!(
        select_async_canary_preset(
            TaskDifficulty::L1,
            TaskUrgency::Interactive,
            &inputs,
            (now, iv),
            |_| true,
        )
        .is_none()
    );
    let probe = |d, sel, inp, every, ok: &dyn Fn(&str) -> bool| {
        select_interactive_sla_canary_preset(
            d,
            TaskUrgency::Interactive,
            sel,
            inp,
            (now, every),
            ok,
        )
    };
    let l1_probe = probe(TaskDifficulty::L1, &l1_sel, &inputs, iv, &|_| true).expect("l1 canary");
    assert_eq!(l1_probe.preset_id, "agy-helium-medium");
    assert!(l1_probe.reprobe);
    let l2_probe = probe(TaskDifficulty::L2, &l2_sel, &inputs, iv, &|_| true).expect("l2 canary");
    assert_eq!(l2_probe.preset_id, "agy-hydrogen-medium");
    assert!(l2_probe.reprobe);
    assert_eq!(
        probe(TaskDifficulty::L2, &l2_sel, &inputs, iv, &|id| {
            id != "agy-hydrogen-medium"
        })
        .expect("hard-eligible fallback")
        .preset_id,
        "agy-hydrogen-high"
    );
    assert!(probe(TaskDifficulty::L1, &l1_sel, &inputs, 0, &|_| true).is_none());
    assert!(probe(TaskDifficulty::L1, &l1_sel, &inputs, i64::MAX, &|_| true).is_none());
    assert!(probe(TaskDifficulty::L3, &l3_sel, &inputs, iv, &|_| true).is_none());
    let busy = BTreeMap::from([("agy-helium-medium".to_string(), 1usize)]);
    let busy_inputs = AsyncCanaryInputs {
        in_flight: &busy,
        ..inputs
    };
    assert!(probe(TaskDifficulty::L1, &l1_sel, &busy_inputs, iv, &|_| true).is_none());
    let fresh_act = vec![
        act("agy-helium-low", TaskDifficulty::L1, now - 10 * 60_000),
        act("agy-helium-medium", TaskDifficulty::L1, now - 5 * 60_000),
    ];
    let fresh_inputs = AsyncCanaryInputs {
        activity: &fresh_act,
        ..inputs
    };
    assert!(probe(TaskDifficulty::L1, &l1_sel, &fresh_inputs, iv, &|_| true).is_none());
}

#[test]
fn interactive_sla_canary_skips_when_sla_met_or_fast_peer_proven_and_graduates() {
    use std::collections::BTreeMap;

    use spawn_core::grading::{PresetActivity, TaskDifficulty, TaskUrgency};

    use super::resource_routing::{AsyncCanaryInputs, select_interactive_sla_canary_preset};

    let iv = 3_600_000i64;
    let (catalog, nodes, now) = canary_test_catalog();
    let slow_l3_eps = slow_xhigh_episodes(now);
    let activity = vec![PresetActivity {
        preset_id: "agy-helium-medium".into(),
        difficulty: TaskDifficulty::L1,
        last_assigned_ms: now - 2 * DAY_MS,
    }];
    let empty_flight = BTreeMap::new();
    let probe = |sel, eps| {
        let inputs = AsyncCanaryInputs {
            catalog: &catalog,
            episodes: eps,
            activity: &activity,
            in_flight: &empty_flight,
        };
        select_interactive_sla_canary_preset(
            TaskDifficulty::L1,
            TaskUrgency::Interactive,
            sel,
            &inputs,
            (now, iv),
            |_| true,
        )
    };

    let cold_sel = canary_route_auto(&catalog, &nodes, &[], TaskDifficulty::L1, now);
    assert!(probe(&cold_sel, &[]).is_none());
    let fast_l3_eps: Vec<_> = (1..=5)
        .map(|id| {
            timed_stage_ep(
                id,
                "agy-helium-xhigh",
                TaskDifficulty::L3,
                now - DAY_MS,
                120,
                40,
                0,
            )
        })
        .collect();
    let fast_l3_sel = canary_route_auto(&catalog, &nodes, &fast_l3_eps, TaskDifficulty::L1, now);
    assert!(sel_secs(&fast_l3_sel) <= 300);
    assert!(probe(&fast_l3_sel, &fast_l3_eps).is_none());

    let mut mixed_eps = slow_l3_eps.clone();
    for id in 100..110 {
        mixed_eps.push(timed_stage_ep(
            id,
            "agy-helium-low",
            TaskDifficulty::L1,
            now - DAY_MS,
            90,
            30,
            u32::from(id == 100),
        ));
    }
    let mixed_sel = canary_route_auto(&catalog, &nodes, &mixed_eps, TaskDifficulty::L1, now);
    assert_eq!(sel_id(&mixed_sel), "agy-helium-xhigh");
    assert!(probe(&mixed_sel, &mixed_eps).is_none());

    let mut graduated_eps = slow_l3_eps;
    for id in 200..205 {
        graduated_eps.push(timed_stage_ep(
            id,
            "agy-helium-low",
            TaskDifficulty::L1,
            now - DAY_MS,
            90,
            30,
            0,
        ));
    }
    let grad_sel = canary_route_auto(&catalog, &nodes, &graduated_eps, TaskDifficulty::L1, now);
    assert_eq!(sel_id(&grad_sel), "agy-helium-low");
    assert!(sel_secs(&grad_sel) <= 300);
    assert!(probe(&grad_sel, &graduated_eps).is_none());
}

fn canary_assign_flags(mission: &str, worker: &str, brief: &str, extra: &[&str]) -> crate::Flags {
    let mut args = vec![
        "--mission",
        mission,
        "--kind",
        "ephemeral",
        "--worker",
        worker,
        "--brief",
        brief,
    ];
    args.extend_from_slice(extra);
    crate::Flags::parse_with_switches(
        &args.into_iter().map(str::to_string).collect::<Vec<_>>(),
        &["again", "pin"],
    )
    .unwrap()
}

fn seed_canary_pg_fixture(schema: &spawn_postgres::testing::TestSchema) -> String {
    use crate::missions::assign_with_options;

    let store = schema.store();
    let mission = store
        .mission_add("InteractiveCanary", &json!([]), "human")
        .unwrap();
    let m = mission.to_string();
    let register = |id: &str, model: &str, rank: i64, grade: &str, lock: bool| {
        store
            .grading_record(&json!({
                "type": "preset.registered", "preset_id": id, "engine_label": "agy",
                "model_label": model, "model_profile": "default", "cost_rank": rank
            }))
            .unwrap();
        store
            .grading_record(&json!({
                "type": "preset.onboarded", "preset_id": id, "from_state": "unexamined",
                "to_state": "active", "to_grade": grade, "passed": 1, "total": 1,
                "failed_cases": [], "suite": "s"
            }))
            .unwrap();
        if lock {
            store
                .grading_record(&json!({
                    "type": "preset.grade_locked", "preset_id": id,
                    "from_grade": null, "to_grade": grade,
                    "from_state": "active", "to_state": "active",
                }))
                .unwrap();
        }
    };
    register("agy-helium-low", "gemini-helium-low", 1, "l1", true);
    register("agy-helium-high", "gemini-helium-high", 2, "l2", true);
    register("agy-helium-xhigh", "gemini-helium-xhigh", 3, "l3", false);

    let mut task_ids = Vec::new();
    for i in 0..5 {
        let f = canary_assign_flags(
            &m,
            &format!("seed{i}"),
            "architecture audit",
            &["--preset", "agy-helium-xhigh"],
        );
        let t = assign_with_options(&store, &f, &mut std::io::empty(), i64::MAX).unwrap()["task"]
            .as_i64()
            .unwrap();
        store.task_delivered(t, i + 1).unwrap();
        assert!(store.task_reported(t, &format!("done {i}")).unwrap());
        store.task_review(t, true, "", None).unwrap();
        task_ids.push(t);
    }
    let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
    client
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .unwrap();
    let base = super::now_ms() - 4 * 3_600_000;
    client
        .execute(
            "update grading_presets set window_start_ms = $1 where preset_id in ('agy-helium-low', 'agy-helium-high', 'agy-helium-xhigh')",
            &[&(base - 3_600_000)],
        )
        .unwrap();
    for (idx, t) in task_ids.iter().enumerate() {
        let start = base + i64::try_from(idx).unwrap() * 600_000;
        client
            .execute(
                "update mission_tasks set created_at_ms = $1, updated_at_ms = $2 where id = $3",
                &[&start, &(start + 480_000), t],
            )
            .unwrap();
        for (etype, offset) in [
            ("task.assigned", 0i64),
            ("task.delivered", 10_000),
            ("task.reported", 270_000),
            ("task.reviewed", 480_000),
        ] {
            client
                .execute(
                    "update spawn_events set recorded_at_ms = $1
                      where session_id = 'session_control'
                        and kind -> 'detail' -> 'record' ->> 'type' = $2
                        and (kind -> 'detail' -> 'record' ->> 'id')::bigint = $3",
                    &[&(start + offset), &etype, t],
                )
                .unwrap();
        }
    }
    m
}

#[test]
fn pg_interactive_sla_canary_routes_assignment_paths_once_per_interval() {
    use crate::missions::assign_with_options;
    use spawn_core::grading::TaskDifficulty;
    use spawn_postgres::testing::TestSchema;

    let schema = TestSchema::new("cli_grading_int_sla_canary");
    let store = schema.store();
    let m = seed_canary_pg_fixture(&schema);
    let iv = 3_600_000i64;

    let first_l1 = assign_with_options(
        &store,
        &canary_assign_flags(
            &m,
            "w-l1-a",
            "fix typo in README.md",
            &["--difficulty", "l1"],
        ),
        &mut std::io::empty(),
        iv,
    )
    .unwrap();
    assert_eq!(first_l1["preset_id"], json!("agy-helium-low"));
    assert_eq!(first_l1["reprobe"], json!(true));

    let second_l1 = assign_with_options(
        &store,
        &canary_assign_flags(&m, "w-l1-b", "fix typo in LICENSE", &["--difficulty", "l1"]),
        &mut std::io::empty(),
        iv,
    )
    .unwrap();
    assert_eq!(second_l1["preset_id"], json!("agy-helium-xhigh"));
    assert!(second_l1.get("reprobe").is_none());

    let first_l2 = assign_with_options(
        &store,
        &canary_assign_flags(
            &m,
            "w-l2-a",
            "update crates/a/parser.rs and crates/a/lexer.rs retry handling",
            &[],
        ),
        &mut std::io::empty(),
        iv,
    )
    .unwrap();
    assert_eq!(first_l2["difficulty"], json!("l2"));
    assert_eq!(first_l2["preset_id"], json!("agy-helium-high"));
    assert_eq!(first_l2["reprobe"], json!(true));

    let l2_task = first_l2["task"].as_i64().unwrap();
    store.task_delivered(l2_task, 99).unwrap();
    assert!(store.task_reported(l2_task, "done").unwrap());
    store.task_review(l2_task, true, "", None).unwrap();
    let second_l2 = assign_with_options(
        &store,
        &canary_assign_flags(
            &m,
            "w-l2-b",
            "update crates/b/parser.rs and crates/b/lexer.rs error handling",
            &[],
        ),
        &mut std::io::empty(),
        iv,
    )
    .unwrap();
    assert_eq!(second_l2["difficulty"], json!("l2"));
    assert_eq!(second_l2["preset_id"], json!("agy-helium-xhigh"));
    assert!(second_l2.get("reprobe").is_none());

    let (off_dec, _) = super::resource_routing::route_auto_with_canary(
        &store,
        TaskDifficulty::L1,
        spawn_core::grading::TaskUrgency::Interactive,
        None,
        (super::now_ms() + 2 * iv, i64::MAX),
    )
    .unwrap();
    assert_eq!(off_dec.preset_id, "agy-helium-xhigh");
    assert!(!off_dec.reprobe);
}

#[test]
fn performance_calibration_curve_is_smooth_bounded_and_no_600s_cliff() {
    use spawn_core::grading::{TaskDifficulty, TaskUrgency};
    let diffs = [TaskDifficulty::L1, TaskDifficulty::L2, TaskDifficulty::L3];
    let urgencies = [TaskUrgency::Interactive, TaskUrgency::Async];
    for diff in diffs {
        for urgency in urgencies {
            let mut prev = 100u64;
            for t in 0..=2_000u64 {
                let cal = super::pillars::calibrate_performance(true, diff, urgency, t, None, None);
                assert!(cal.score <= 100 && cal.score <= prev && prev - cal.score <= 1);
                prev = cal.score;
            }
            let at_599 =
                super::pillars::calibrate_performance(true, diff, urgency, 599, None, None).score;
            let at_600 =
                super::pillars::calibrate_performance(true, diff, urgency, 600, None, None).score;
            let at_1200 =
                super::pillars::calibrate_performance(true, diff, urgency, 1_200, None, None).score;
            assert!(at_600 > 0 && at_1200 > 0 && at_599.saturating_sub(at_600) <= 1);
            assert_eq!(
                super::pillars::calibrate_performance(false, diff, urgency, 50, None, None).score,
                0
            );
            assert_eq!(
                super::pillars::calibrate_performance(true, diff, urgency, u64::MAX, None, None)
                    .score,
                0
            );
        }
    }
    let l2_at = |t| {
        super::pillars::calibrate_performance(
            true,
            TaskDifficulty::L2,
            TaskUrgency::Interactive,
            t,
            None,
            None,
        )
        .score
    };
    assert_eq!((l2_at(405), l2_at(600)), (47, 32));
}

#[test]
fn performance_calibration_curve_monotonic_across_difficulty_and_urgency() {
    use spawn_core::grading::{TaskDifficulty, TaskUrgency};
    let diffs = [TaskDifficulty::L1, TaskDifficulty::L2, TaskDifficulty::L3];
    let urgencies = [TaskUrgency::Interactive, TaskUrgency::Async];
    let score_of = |d, u, t| super::pillars::calibrate_performance(true, d, u, t, None, None).score;
    for t in [0, 180, 300, 420, 600, 900, 1_200, 1_800] {
        for urgency in urgencies {
            let (s1, s2, s3) = (
                score_of(TaskDifficulty::L1, urgency, t),
                score_of(TaskDifficulty::L2, urgency, t),
                score_of(TaskDifficulty::L3, urgency, t),
            );
            assert!(s1 <= s2 && s2 <= s3, "{urgency:?} t={t}: {s1},{s2},{s3}");
        }
        for diff in diffs {
            let si = score_of(diff, TaskUrgency::Interactive, t);
            let sa = score_of(diff, TaskUrgency::Async, t);
            assert!(si <= sa, "{diff:?} t={t}: {si} > {sa}");
        }
    }
}

#[test]
fn performance_calibration_distinguishes_gate_wait_from_gate_exec() {
    use spawn_core::grading::{TaskDifficulty, TaskUrgency};
    let total = 600u64;
    let gate_total = 240u64;
    for urgency in [TaskUrgency::Interactive, TaskUrgency::Async] {
        let exec_heavy = super::pillars::calibrate_performance(
            true,
            TaskDifficulty::L2,
            urgency,
            total,
            Some(0),
            Some(gate_total),
        );
        let balanced = super::pillars::calibrate_performance(
            true,
            TaskDifficulty::L2,
            urgency,
            total,
            Some(gate_total / 2),
            Some(gate_total / 2),
        );
        let wait_heavy = super::pillars::calibrate_performance(
            true,
            TaskDifficulty::L2,
            urgency,
            total,
            Some(gate_total),
            Some(0),
        );
        assert!(
            exec_heavy.effective_p90_secs < balanced.effective_p90_secs
                && balanced.effective_p90_secs < wait_heavy.effective_p90_secs,
            "gate wait must carry heavier effective latency than gate exec for {urgency:?}: {exec_heavy:?} {balanced:?} {wait_heavy:?}"
        );
        assert!(
            exec_heavy.score >= balanced.score && balanced.score >= wait_heavy.score,
            "gate wait must never score above gate exec for {urgency:?}"
        );
    }

    // Proportional scaling conserves total_p90_secs when split exceeds total.
    let (ng, gw, ge) = super::pillars::split_gate_latency(300, Some(200), Some(400));
    assert_eq!((ng, gw, ge), (0, 100, 200));
    assert_eq!(
        super::pillars::split_gate_latency(300, None, None),
        (300, 0, 0)
    );

    // Integration via EvaluationTelemetry funnel split.
    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let catalog = vec![preset("p-l2", "claude", "model-l2", SkillGrade::L2, since)];
    let eps = vec![staged_ep(1, "p-l2", "l2", now - DAY_MS, 20, 325, 240)];
    let mk_telem = |wait_s: i64, exec_s: i64| super::telemetry::EvaluationTelemetry {
        funnel: vec![spawn_postgres::EvalFunnelSample {
            task_id: 1,
            created_at_ms: now - DAY_MS,
            leased_at_ms: Some(now - DAY_MS + 20_000),
            reported_at_ms: Some(now - DAY_MS + 345_000),
            gate_start_at_ms: Some(now - DAY_MS + 345_000 + wait_s * 1_000),
            gate_enqueued_at_ms: None,
            gate_verdict_at_ms: Some(now - DAY_MS + 345_000 + (wait_s + exec_s) * 1_000),
            landed_at_ms: Some(now - DAY_MS + 586_000),
        }],
        ..Default::default()
    };
    let friction = SystemFrictionView::default();
    let exec_ctx = super::pillars::PillarContext {
        friction: &friction,
        board: &[],
        drift: &[],
        telemetry: &mk_telem(0, 240),
        now_ms: now,
    };
    let wait_ctx = super::pillars::PillarContext {
        friction: &friction,
        board: &[],
        drift: &[],
        telemetry: &mk_telem(240, 0),
        now_ms: now,
    };
    let (exec_val, _) = super::pillars::build_pillars(&catalog, &[], &eps, &exec_ctx);
    let (wait_val, _) = super::pillars::build_pillars(&catalog, &[], &eps, &wait_ctx);
    assert_eq!(
        exec_val["performance"]["calibration"]["curve"],
        json!("hyperbolic_v2")
    );
    assert_eq!(
        exec_val["performance"]["calibration"]["gate_exec_p90_secs"],
        json!(240)
    );
    assert_eq!(
        wait_val["performance"]["calibration"]["gate_wait_p90_secs"],
        json!(240)
    );
    assert!(
        exec_val["performance"]["score"].as_u64().unwrap()
            > wait_val["performance"]["score"].as_u64().unwrap()
    );
}

#[test]
fn three_pillar_cairn_kernel_bounds_tie_breaks_and_enum_roundtrips() {
    use super::three_pillar_score_verified as tps;

    for v in 0..=2 {
        let d = tps::SpawnThreePillarScoreDifficulty::from_i32(v).unwrap();
        assert_eq!(d.as_i32(), v);
        let p = tps::SpawnThreePillarScorePillarId::from_i32(v).unwrap();
        assert_eq!(p.as_i32(), v);
    }
    for v in 0..=1 {
        let u = tps::SpawnThreePillarScoreUrgency::from_i32(v).unwrap();
        assert_eq!(u.as_i32(), v);
        let m = tps::SpawnThreePillarScoreRsiMode::from_i32(v).unwrap();
        assert_eq!(m.as_i32(), v);
    }
    assert!(tps::SpawnThreePillarScoreDifficulty::from_i32(9).is_none());
    assert!(tps::SpawnThreePillarScoreUrgency::from_i32(-1).is_none());
    assert!(tps::SpawnThreePillarScorePillarId::from_i32(3).is_none());
    assert!(tps::SpawnThreePillarScoreRsiMode::from_i32(2).is_none());

    // Extreme i64 values never overflow or escape [0, 100].
    for extreme in [i64::MIN, -1, 0, 1, 100, 10_000, i64::MAX] {
        let eff = tps::spawn_three_pillar_score_effective_latency_secs(
            tps::SpawnThreePillarScoreUrgency::Interactive,
            extreme,
            extreme,
            extreme,
        );
        assert!(eff >= 0);
        let ps = tps::spawn_three_pillar_score_performance_score(
            true,
            tps::SpawnThreePillarScoreDifficulty::DiffL2,
            tps::SpawnThreePillarScoreUrgency::Interactive,
            extreme,
            extreme,
            extreme,
        );
        assert!((0..=100).contains(&ps));
        let ss = tps::spawn_three_pillar_score_stability_score(
            extreme, extreme, extreme, extreme, extreme,
        );
        assert!((0..=100).contains(&ss));
        let rs = tps::spawn_three_pillar_score_resource_score(
            extreme, extreme, true, extreme, true, extreme, extreme,
        );
        assert!((0..=100).contains(&rs));
    }

    // Weakest-pillar tie-break: Performance < Stability < Resource.
    assert_eq!(
        tps::spawn_three_pillar_score_weakest_pillar(80, 80, 80),
        tps::SpawnThreePillarScorePillarId::Performance
    );
    assert_eq!(
        tps::spawn_three_pillar_score_weakest_pillar(90, 70, 70),
        tps::SpawnThreePillarScorePillarId::Stability
    );
    assert_eq!(
        tps::spawn_three_pillar_score_weakest_pillar(90, 80, 70),
        tps::SpawnThreePillarScorePillarId::Resource
    );

    // Steering mode boundary at 80 and high-severity override.
    assert_eq!(
        tps::spawn_three_pillar_score_select_rsi_mode(80, 80, 80, false),
        tps::SpawnThreePillarScoreRsiMode::CeilingRaising
    );
    assert_eq!(
        tps::spawn_three_pillar_score_select_rsi_mode(80, 80, 80, true),
        tps::SpawnThreePillarScoreRsiMode::FloorRaising
    );
    assert_eq!(
        tps::spawn_three_pillar_score_select_rsi_mode(100, 79, 100, false),
        tps::SpawnThreePillarScoreRsiMode::FloorRaising
    );
}

#[test]
fn pillars_gate_wait_p90_uses_matched_gate_enqueued_and_keeps_fallback() {
    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let catalog = vec![preset("p-l2", "claude", "model-l2", SkillGrade::L2, since)];
    let eps = vec![staged_ep(1, "p-l2", "l2", now - DAY_MS, 20, 200, 60)];
    let friction = SystemFrictionView::default();
    let mk_ctx = |telem| super::pillars::PillarContext {
        friction: &friction,
        board: &[],
        drift: &[],
        telemetry: telem,
        now_ms: now,
    };

    let matched = super::telemetry::EvaluationTelemetry {
        funnel: vec![spawn_postgres::EvalFunnelSample {
            task_id: 1,
            created_at_ms: now - DAY_MS,
            leased_at_ms: Some(now - DAY_MS + 20_000),
            reported_at_ms: Some(now - DAY_MS + 60_000),
            gate_enqueued_at_ms: Some(now - DAY_MS + 7_255_000),
            gate_start_at_ms: Some(now - DAY_MS + 7_260_000),
            gate_verdict_at_ms: Some(now - DAY_MS + 7_290_000),
            landed_at_ms: Some(now - DAY_MS + 7_295_000),
        }],
        ..Default::default()
    };
    let (val, _) = super::pillars::build_pillars(&catalog, &[], &eps, &mk_ctx(&matched));
    assert_eq!(
        val["performance"]["calibration"]["gate_wait_p90_secs"],
        json!(5)
    );

    let fallback = super::telemetry::EvaluationTelemetry {
        funnel: vec![spawn_postgres::EvalFunnelSample {
            gate_enqueued_at_ms: None,
            ..matched.funnel[0].clone()
        }],
        ..Default::default()
    };
    let (fb_val, _) = super::pillars::build_pillars(&catalog, &[], &eps, &mk_ctx(&fallback));
    assert_eq!(
        fb_val["performance"]["calibration"]["gate_wait_p90_secs"],
        json!(7200)
    );
}

#[test]
fn pillars_floor_breach_emits_high_diagnostic_for_any_pillar_below_40() {
    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let catalog = vec![
        preset("p-l2", "claude", "model-l2", SkillGrade::L2, since),
        preset("p-l3", "agy", "model-l3", SkillGrade::L3, since),
    ];
    let friction = SystemFrictionView::default();
    let healthy_node = active_node("n1", Some(now - 5_000));
    let telem = super::telemetry::EvaluationTelemetry::default();
    let build = |nodes: &[spawn_postgres::NodeV1], eps: &[TaskEpisode]| {
        let ctx = super::pillars::PillarContext {
            friction: &friction,
            board: &[],
            drift: &[],
            telemetry: &telem,
            now_ms: now,
        };
        super::pillars::build_pillars(&catalog, nodes, eps, &ctx)
    };
    let find_diag =
        |diags: &[serde_json::Value], id: &str| diags.iter().find(|d| d["id"] == id).cloned();

    // Performance < 40 (and extreme ~2/100) with dominant_share_pct < 50% still emits high breach.
    for span in [200, 3_300] {
        let eps = vec![staged_ep(1, "p-l2", "l2", now - DAY_MS, span, span, span)];
        let (val, diags) = build(std::slice::from_ref(&healthy_node), &eps);
        let perf = &val["performance"];
        assert!(perf["dominant_share_pct"].as_u64().unwrap() < 50, "{perf}");
        assert!(perf["score"].as_u64().unwrap() < 40, "{perf}");
        if span == 3_300 {
            assert!(perf["score"].as_u64().unwrap() <= 5, "{perf}");
        }
        assert_eq!(val["rsi_mode"], json!("floor_raising"));
        let d = find_diag(&diags, "pillar:performance:floor-breach").expect("perf floor breach");
        assert_eq!(
            (&d["severity"], &d["target"]),
            (&json!("high"), &json!("performance"))
        );
    }

    // Performance >= 40 emits no floor breach.
    let ok_eps = vec![staged_ep(1, "p-l2", "l2", now - DAY_MS, 100, 100, 100)];
    let (ok_val, ok_diags) = build(std::slice::from_ref(&healthy_node), &ok_eps);
    assert!(ok_val["performance"]["score"].as_u64().unwrap() >= 40);
    assert!(find_diag(&ok_diags, "pillar:performance:floor-breach").is_none());

    // Stability < 40 emits high pillar:stability:floor-breach.
    let bad_nodes: Vec<_> = (0..7)
        .map(|i| {
            let mut n = active_node(&format!("n{i}"), Some(now - 5_000));
            n.degraded = true;
            n
        })
        .collect();
    let (stab_val, stab_diags) = build(&bad_nodes, &ok_eps);
    assert!(stab_val["stability"]["score"].as_u64().unwrap() < 40);
    let sd = find_diag(&stab_diags, "pillar:stability:floor-breach").expect("stab floor breach");
    assert_eq!(
        (&sd["severity"], &sd["target"]),
        (&json!("high"), &json!("stability"))
    );

    // Resource < 40 emits high pillar:resource:floor-breach.
    let res_eps = vec![closed_ep(2, "p-l3", "l1", "over_budget", now - DAY_MS, 0)];
    let (res_val, res_diags) = build(std::slice::from_ref(&healthy_node), &res_eps);
    assert!(res_val["resource"]["score"].as_u64().unwrap() < 40);
    let rd = find_diag(&res_diags, "pillar:resource:floor-breach").expect("res floor breach");
    assert_eq!(
        (&rd["severity"], &rd["target"]),
        (&json!("high"), &json!("resource"))
    );

    // Empty cold-start (no episodes, no nodes) emits no spurious floor-breach diagnostics.
    let (_, empty_diags) = build(&[], &[]);
    assert!(
        !empty_diags.iter().any(|d| d["id"]
            .as_str()
            .is_some_and(|id| id.ends_with(":floor-breach"))),
        "unexpected cold-start breach: {empty_diags:?}"
    );
}
