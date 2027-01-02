use spawn_core::event::ModelProfile;
use spawn_core::grading::{GradedPreset, PresetState, SkillGrade};
use spawn_core::model_policy::ModelPolicy;

use crate::Flags;

use super::{enforce_preset, registered_with_policy};

#[test]
fn model_policy_guards_preset_registration_and_activation_fail_closed() {
    let policy = ModelPolicy::from_raw(Some("codex"), Some("seed-serving,gpt-6.2"));
    let mk_flags = |args: &[&str]| {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        Flags::parse(&owned).unwrap()
    };

    let codex_err = registered_with_policy(
        "codex-main",
        &mk_flags(&[
            "--engine-label",
            "codex",
            "--model-label",
            "gpt-5.3-codex",
            "--cost-rank",
            "1",
        ]),
        &policy,
    )
    .unwrap_err();
    assert!(codex_err.contains("SPAWN_DENIED_ENGINES"), "{codex_err}");

    for bad_model in [
        "model_api/seed-serving-dev-test",
        "passthrough/Seed-Serving-Dev-Test",
        "passthrough/GPT-6.2-Astra",
    ] {
        let err = registered_with_policy(
            "bad-preset",
            &mk_flags(&[
                "--engine-label",
                "claude",
                "--model-label",
                bad_model,
                "--cost-rank",
                "1",
            ]),
            &policy,
        )
        .unwrap_err();
        assert!(
            err.contains("SPAWN_DENIED_MODEL_PATTERNS"),
            "{bad_model}: {err}"
        );
    }

    for (id, eng, model) in [
        ("kimi-l2", "claude", "passthrough/kimi-k3-2-flash-261221"),
        ("agy-neon", "agy", "gemini-4-neon"),
    ] {
        assert!(
            registered_with_policy(
                id,
                &mk_flags(&[
                    "--engine-label",
                    eng,
                    "--model-label",
                    model,
                    "--cost-rank",
                    "1",
                ]),
                &policy,
            )
            .is_ok()
        );
    }

    let legacy = GradedPreset {
        preset_id: "legacy-codex".into(),
        engine_label: "codex".into(),
        model_label: "gpt-5.3-codex".into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 1,
        state: PresetState::Disabled,
        onboarded_grade: Some(SkillGrade::L2),
        calibrated_grade: Some(SkillGrade::L2),
        locked_grade: Some(SkillGrade::L2),
        window_start_ms: 0,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
        cooling_until_ms: None,
        async_only: false,
    };
    let err = enforce_preset(&legacy, &policy).unwrap_err();
    assert!(
        err.contains("legacy-codex") && err.contains("SPAWN_DENIED_ENGINES"),
        "{err}"
    );
    assert!(enforce_preset(&legacy, &ModelPolicy::default()).is_ok());
}
