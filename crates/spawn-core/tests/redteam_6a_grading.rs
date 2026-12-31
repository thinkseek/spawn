//! Red-Team 6A grading calibration and friction-tax regressions.

use spawn_core::event::ModelProfile;
use spawn_core::grading::{
    AgentTaskVerdict, CalibrationDecision, FrictionSummary, GradedPreset, PresetState, SkillGrade,
    TaskOutcomeSample, calibrate_preset,
};

#[test]
fn calibration_p80_uses_nearest_rank_so_n5_ignores_max_outlier() {
    let preset = GradedPreset {
        preset_id: "p-l1".into(),
        engine_label: "claude".into(),
        model_label: "model/p-l1".into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 1,
        state: PresetState::Active,
        onboarded_grade: Some(SkillGrade::L2),
        calibrated_grade: Some(SkillGrade::L1),
        locked_grade: None,
        window_start_ms: 0,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
        cooling_until_ms: None,
        async_only: false,
    };
    let outcomes: Vec<TaskOutcomeSample> = [10, 20, 30, 100, 400]
        .into_iter()
        .enumerate()
        .map(|(idx, secs)| TaskOutcomeSample {
            task_id: i64::try_from(idx).expect("small index"),
            verdict: AgentTaskVerdict::FirstPass {},
            timed_out: false,
            exec_secs: Some(secs),
        })
        .collect();
    assert!(matches!(
        calibrate_preset(&preset, &outcomes),
        CalibrationDecision::Hold { .. }
    ));
}

#[test]
fn friction_tax_milli_does_not_overflow_on_large_counts() {
    let summary = FrictionSummary {
        judged_tasks: i64::MAX as u64,
        judged_affected_tasks: i64::MAX as u64,
        ..FrictionSummary::default()
    };
    assert_eq!(summary.tax_milli(), Some(1000));
}
