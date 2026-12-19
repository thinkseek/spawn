use super::*;
use crate::grading::{ModelProfile, PresetState};

fn sample_preset(id: &str, engine: &str, model: &str, grade: SkillGrade) -> GradedPreset {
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

fn sample_candidate(preset: GradedPreset, node_name: &str, models: Vec<&str>) -> ResourceCandidate {
    let engine = preset.driver_id().driver.to_string();
    let mut engine_models = BTreeMap::new();
    if !models.is_empty() {
        engine_models.insert(
            engine.clone(),
            models.into_iter().map(str::to_string).collect(),
        );
    }
    ResourceCandidate {
        candidate_id: format!("{}@{node_name}", preset.preset_id),
        preset,
        permission: PermissionState::Authorized {},
        capabilities: ModelCapabilities {
            tags: vec!["tool_use".into()],
            max_context_tokens: 200_000,
        },
        allowed_data_scopes: vec![DataScope::Public, DataScope::Internal],
        billing: BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(50_000),
        },
        node: NodeResourceSnapshot {
            node_id: node_name.into(),
            node_name: node_name.into(),
            health: NodeHealthState::Ready {},
            isolation: NodeIsolation::Namespace {},
            supported_engines: vec![engine],
            engine_models,
            labels: Vec::new(),
            capacity_slots: 8,
            free_slots: 8,
            active_queue_depth: 0,
            estimated_queue_wait_secs: 0,
            load1_milli: 0,
            mem_available_mb: 65_536,
            warm_base: WarmBaseState::Warm {},
        },
        peer_evidence: PeerTaskStats::default(),
    }
}

#[test]
fn engine_models_allowlist_routes_only_to_authorized_compute_nodes() {
    let helium = sample_preset("agy-l1-helium", "agy", "gemini-helium-high", SkillGrade::L1);
    let kimi = sample_preset("n199-l2-kimi", "agy", "ark/kimi-k3.1-pro", SkillGrade::L2);
    let candidates = vec![
        sample_candidate(helium.clone(), "n199", vec!["ark/kimi-k3.1-pro"]),
        sample_candidate(helium, "n252", vec!["gemini-helium-high"]),
        sample_candidate(kimi, "n199", vec!["ark/kimi-k3.1-pro"]),
    ];
    let req = ResourceRoutingRequest {
        difficulty: TaskDifficulty::L1,
        policy: RoutingPolicy::Auto,
        ..ResourceRoutingRequest::default()
    };
    let decision = select_resource(&req, &candidates, &[], 1_000);
    let selected = decision.selected.expect("helium@n252 should be selected");
    assert_eq!(selected.summary.candidate_id, "agy-l1-helium@n252");
    let rejected = decision
        .rejected
        .iter()
        .find(|r| r.candidate_id == "agy-l1-helium@n199")
        .expect("helium@n199 must be rejected");
    assert!(
        rejected
            .summary
            .contains("does not serve agy model gemini-helium-high")
    );
    assert!(rejected.reasons.iter().any(|r| matches!(
        r,
        FilterReason::NodeUnavailable {
            reason: NodeBlockReason::ModelUnsupported { engine, model }
        } if engine == "agy" && model == "gemini-helium-high"
    )));
}
