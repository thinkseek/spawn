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
