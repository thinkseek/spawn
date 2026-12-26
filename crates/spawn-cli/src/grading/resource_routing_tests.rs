use super::*;
use spawn_core::event::ModelProfile;
use spawn_core::grading::{PresetState, SkillGrade};
use spawn_postgres::{NodeBeatCheck, NodeOutage};

fn test_node(name: &str, engine: &str, models: &Value) -> NodeV1 {
    let caps = json!({ format!("agent_{engine}"): 8 });
    NodeV1 {
        name: name.into(),
        node_id: Some(name.into()),
        cell_id: "c0".into(),
        status: NodeStatus::Active,
        drained: false,
        degraded: false,
        outage: NodeOutage::Clear,
        host_fault_strikes: 0,
        boot_id: None,
        beat_seq: 1,
        last_beat_ms: Some(1_000),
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
        beat_check: NodeBeatCheck::default(),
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

fn test_preset(id: &str, engine: &str, model: &str, grade: SkillGrade) -> GradedPreset {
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
        window_start_ms: 0,
        cooling_until_ms: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
    }
}

#[test]
fn live_node_filter_respects_spec_engine_models() {
    let nodes = vec![
        test_node("n199", "agy", &json!(["ark/kimi-k3.1-pro"])),
        test_node("n252", "agy", &json!(["gemini-helium-high"])),
        test_node("n-bad", "agy", &json!([123])),
    ];
    let catalog = vec![
        test_preset("agy-l1-helium", "agy", "gemini-helium-high", SkillGrade::L1),
        test_preset("n199-l2-kimi", "agy", "ark/kimi-k3.1-pro", SkillGrade::L2),
        test_preset(
            "agy-l3-neon",
            "agy",
            "gemini-pro-orchestrator-neon",
            SkillGrade::L3,
        ),
    ];
    let snap199 = snapshot_from_v1(&nodes[0], 1_000);
    assert_eq!(
        snap199.engine_models.get("agy"),
        Some(&vec!["ark/kimi-k3.1-pro".to_string()])
    );
    let kept: Vec<String> = filter_catalog_by_live_nodes(catalog, &nodes, 1_000)
        .into_iter()
        .map(|p| p.preset_id)
        .collect();
    assert_eq!(kept, vec!["agy-l1-helium", "n199-l2-kimi"]);
}

#[test]
fn semantic_axis_classifier_parses_json_and_falls_back_to_rules() {
    use super::super::semantic_classifier::{
        ClassifierSource, classify_task_axes, parse_axis_json,
    };

    assert_eq!(
        parse_axis_json(r#"{"difficulty":"l3","urgency":"interactive"}"#),
        Some((TaskDifficulty::L3, TaskUrgency::Interactive))
    );
    assert_eq!(
        parse_axis_json("Thinking...\n```json\n{\"difficulty\":\"l1\",\"urgency\":\"async\"}\n```"),
        Some((TaskDifficulty::L1, TaskUrgency::Async))
    );
    assert_eq!(parse_axis_json("not valid json"), None);

    // Without SPAWN_AXIS_CLASSIFIER_* env and force_llm=false, deterministically uses rule-two-axis
    let cls = classify_task_axes("修复 bwrap 沙箱软链逃逸，今晚后台跑完就行", false);
    assert_eq!(cls.difficulty, TaskDifficulty::L3);
    assert_eq!(cls.urgency, TaskUrgency::Async);
    assert_eq!(cls.source, ClassifierSource::RuleTwoAxis {});
}

#[test]
fn evaluator_report_ranks_model_harness_and_maps_six_scenarios() {
    use super::super::evaluator_report::api_evaluation;
    use spawn_core::control::TaskEpisode;
    use spawn_core::grading::FrictionSummary;

    let catalog = vec![
        test_preset(
            "fast-cc",
            "claude",
            "passthrough/deepseek-v4-1-flash-261214",
            SkillGrade::L2,
        ),
        test_preset(
            "slow-pi",
            "pi",
            "passthrough/deepseek-v4-1-flash-261214",
            SkillGrade::L2,
        ),
        test_preset(
            "l3-agy",
            "agy",
            "gemini-pro-orchestrator-neon",
            SkillGrade::L3,
        ),
    ];
    let mk_ep = |id: i64,
                 first: &str,
                 final_p: &str,
                 outcome: &str,
                 rework: u32,
                 secs: i64|
     -> TaskEpisode {
        serde_json::from_value(json!({
            "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
            "session_id": format!("s{id}"), "brief": "task", "model": "default",
            "difficulty": "l2", "preset_id": final_p, "first_preset_id": first,
            "pinned": false, "state": "landed", "outcome": outcome,
            "rework": rework, "quality_rejections": 0, "reroutes": u32::from(first != final_p),
            "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
            "review_sync_points": [], "gate_verdicts": [],
            "assigned_seq": id, "assigned_at_ms": 1_000, "delivered_at_ms": 1_000,
            "closed_at_ms": 1_000 + secs * 1_000, "updated_at_ms": 1_000 + secs * 1_000,
            "stages": []
        }))
        .expect("valid test episode")
    };
    let episodes = vec![
        mk_ep(1, "fast-cc", "fast-cc", "landed", 0, 60),
        mk_ep(2, "fast-cc", "fast-cc", "landed", 0, 70),
        mk_ep(3, "fast-cc", "fast-cc", "landed", 0, 80),
        mk_ep(4, "fast-cc", "fast-cc", "landed", 0, 75),
        mk_ep(5, "fast-cc", "fast-cc", "landed", 0, 65),
        mk_ep(6, "slow-pi", "slow-pi", "over_budget", 0, 500),
        mk_ep(7, "slow-pi", "slow-pi", "over_budget", 0, 520),
        mk_ep(8, "slow-pi", "slow-pi", "over_budget", 0, 510),
        mk_ep(9, "slow-pi", "slow-pi", "landed", 0, 400),
        mk_ep(10, "slow-pi", "slow-pi", "landed", 0, 410),
        // Two step-up reroutes caused by router misclassification (not model blame)
        mk_ep(11, "fast-cc", "l3-agy", "landed", 1, 140),
        mk_ep(12, "fast-cc", "l3-agy", "landed", 1, 150),
    ];
    let report = api_evaluation(
        &catalog,
        &[],
        &episodes,
        &Prices::built_in(),
        &FrictionSummary::default(),
        10_000,
    );
    let board = report["model_harness_leaderboard"].as_array().unwrap();
    assert_eq!(board[0]["preset_id"], "fast-cc");
    assert_eq!(board[0]["harness"], "claude");
    assert_eq!(board[0]["clean_pass_bps"], 10_000);
    assert_eq!(board[0]["recommended_fit"], "interactive_fast");

    let slow = board.iter().find(|r| r["preset_id"] == "slow-pi").unwrap();
    assert_eq!(slow["timeout_samples"], 3);
    assert_eq!(slow["clean_pass_bps"], 4_000);
    assert_eq!(slow["recommended_fit"], "degraded_review");

    let attr = &report["loss_attribution"];
    assert_eq!(attr["router_misclassification"], 2);
    assert_eq!(attr["model_capability_or_speed"], 3);
    assert_eq!(attr["primary_bottleneck"], "model_capability_or_speed");

    let diags = report["rsi_diagnostics"].as_array().unwrap();
    assert!(diags.iter().any(|d| d["id"] == "model-health:slow-pi"
        && d["blame_bucket"] == "model_capability_or_speed"
        && d["expected_score_gain"] == 12));
    assert!(diags.iter().any(|d| d["id"] == "router:misclassification"
        && d["blame_bucket"] == "router_misclassification"));
    assert_eq!(report["scenario_matrix"].as_array().unwrap().len(), 6);
    assert_eq!(report["system_score"]["pool_readiness_score"], 100);
}

#[test]
fn calibrate_preset_demotes_on_timeouts_and_p80_tail_breach() {
    use spawn_core::grading::{
        AgentTaskVerdict, CalibrationDecision, TaskOutcomeSample, calibrate_preset,
    };

    let mut p = test_preset("slow-l2", "claude", "slow-model", SkillGrade::L2);
    p.locked_grade = None;
    let timeout_samples: Vec<TaskOutcomeSample> = (1..=5)
        .map(|id| TaskOutcomeSample {
            task_id: id,
            verdict: AgentTaskVerdict::FirstPass {},
            timed_out: id <= 3,
            exec_secs: Some(300),
        })
        .collect();
    assert!(matches!(
        calibrate_preset(&p, &timeout_samples),
        CalibrationDecision::Demote {
            from_grade: SkillGrade::L2,
            to_grade: SkillGrade::L1,
            first_pass: 2,
            total: 5,
        }
    ));

    let slow_tail: Vec<TaskOutcomeSample> = (1..=5)
        .map(|id| TaskOutcomeSample {
            task_id: id,
            verdict: AgentTaskVerdict::FirstPass {},
            timed_out: false,
            exec_secs: Some(600),
        })
        .collect();
    assert!(matches!(
        calibrate_preset(&p, &slow_tail),
        CalibrationDecision::Demote {
            from_grade: SkillGrade::L2,
            to_grade: SkillGrade::L1,
            ..
        }
    ));
}
