use super::{DENIED_ENGINES_ENV, DENIED_MODEL_PATTERNS_ENV, ModelPolicy, PolicyVerdict};
use crate::event::ModelProfile;
use crate::grading::{GradedPreset, PresetState, SkillGrade};

fn sample_preset(id: &str, engine: &str, model: &str) -> GradedPreset {
    GradedPreset {
        preset_id: id.into(),
        engine_label: engine.into(),
        model_label: model.into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 1,
        state: PresetState::Active,
        onboarded_grade: Some(SkillGrade::L2),
        calibrated_grade: Some(SkillGrade::L2),
        locked_grade: None,
        window_start_ms: 0,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
        cooling_until_ms: None,
        async_only: false,
    }
}

#[test]
fn empty_policy_allows_all_by_default() {
    let policy = ModelPolicy::from_lookup(&|_| None);
    assert!(
        policy
            .check("codex", Some("codex-gpt-6-3-astra"))
            .is_allowed()
    );
    assert_eq!(
        policy.check("claude", Some("passthrough/kimi-k3-2-flash-261221")),
        PolicyVerdict::Allowed {}
    );
}

#[test]
fn denied_engines_blocks_codex_case_insensitively_and_allows_others() {
    let policy = ModelPolicy::from_lookup(&|k| {
        (k == DENIED_ENGINES_ENV).then(|| " Codex , , codex ".into())
    });
    assert_eq!(
        policy.check("codex", Some("gpt-5.3-codex")),
        PolicyVerdict::DeniedEngine("codex".into(), "codex".into())
    );
    assert_eq!(
        policy.check("CODEX", None),
        PolicyVerdict::DeniedEngine("CODEX".into(), "codex".into())
    );
    assert!(policy.check("claude", Some("claude-opus-5-6")).is_allowed());
    assert!(policy.check("agy", Some("gemini-4-neon")).is_allowed());
    let err = policy.check("codex", None).into_result().unwrap_err();
    assert!(
        err.contains(DENIED_ENGINES_ENV) && err.contains("codex"),
        "{err}"
    );
}

#[test]
fn denied_model_patterns_blocks_substrings_case_insensitively_and_handles_passthrough() {
    let policy = ModelPolicy::from_lookup(&|k| {
        (k == DENIED_MODEL_PATTERNS_ENV).then(|| "seed-serving, gpt-6.2".into())
    });
    for (engine, model, expected_pat) in [
        ("claude", "model_api/seed-serving-dev-test", "seed-serving"),
        (
            "claude",
            "passthrough/Seed-Serving-Dev-Test",
            "seed-serving",
        ),
        ("agy", "GPT-6.2-Astra", "gpt-6.2"),
        ("claude", "passthrough/gpt-6.2-sol", "gpt-6.2"),
    ] {
        let verdict = policy.check(engine, Some(model));
        assert_eq!(
            verdict,
            PolicyVerdict::DeniedModel(model.into(), expected_pat.into()),
            "expected deny for {model}"
        );
    }
    assert!(
        policy
            .check("claude", Some("passthrough/kimi-k3-2-flash-261221"))
            .is_allowed()
    );
    assert!(
        policy
            .check("claude", Some("passthrough/deepseek-v4-1-flash-261214"))
            .is_allowed()
    );
}

#[test]
fn filter_presets_strips_denied_active_presets() {
    let policy = ModelPolicy::from_raw(Some("codex"), Some("seed-serving,gpt-6.2"));
    let presets = vec![
        sample_preset("codex-main", "codex", "gpt-5.3-codex"),
        sample_preset(
            "seed-grunt",
            "claude",
            "passthrough/model_api/seed-serving-dev-test",
        ),
        sample_preset("astra-hi", "claude", "passthrough/gpt-6.2-astra"),
        sample_preset("kimi-l2", "claude", "passthrough/kimi-k3-2-flash-261221"),
        sample_preset("agy-neon", "agy", "gemini-4-neon"),
    ];
    let kept: Vec<String> = policy
        .filter_presets(presets)
        .into_iter()
        .map(|p| p.preset_id)
        .collect();
    assert_eq!(kept, vec!["kimi-l2", "agy-neon"]);
}
