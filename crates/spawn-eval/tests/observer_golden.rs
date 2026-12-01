use std::path::PathBuf;

use spawn_core::observation::SemanticState;
use spawn_eval::{
    EvalThresholds, GoldenCase, GoldenDataset, evaluate_case, evaluate_dataset,
    evaluate_dataset_path,
};

fn golden_path() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../evals/observer/golden_cases.json"
    ))
}

#[test]
fn golden_dataset_meets_all_accuracy_attention_and_contract_thresholds() {
    let report = evaluate_dataset_path(&golden_path()).expect("golden dataset should load");
    assert!(
        report.total_cases >= 24,
        "expected >= 24 golden cases, found {}",
        report.total_cases
    );
    assert_eq!(
        report.passed_cases,
        report.total_cases,
        "golden failures:\n{}",
        report.render_summary()
    );
    assert!(
        report.meets_thresholds(&EvalThresholds::default()),
        "thresholds failed:\n{}",
        report.render_summary()
    );
    assert_eq!(report.contract.failures.len(), 0);
    assert!(report.contract.total >= 15);
    // Verify all 5 semantic states appear on the diagonal of the confusion matrix.
    for state in SemanticState::ALL {
        let diag = report.confusion.count(state, state);
        assert!(diag >= 1, "missing golden coverage for {state:?}");
    }
    assert!(report.needs_you.tp >= 10);
    assert!(report.needs_you.tn >= 10);
    assert_eq!(report.needs_you.fp, 0);
    assert_eq!(report.needs_you.fn_count, 0);
}

#[test]
fn synthetic_regression_updates_confusion_matrix_and_fails_threshold() {
    let mut dataset = GoldenDataset::load(&golden_path()).expect("golden dataset should load");
    let first: &mut GoldenCase = &mut dataset.cases[0];
    // Flip expected state on case 0 (`NeverRan`, which actually produces `WAITING`)
    // to `COMPLETED` and expect `WAITING` confusion + failed threshold.
    first.expected.state = SemanticState::Completed;
    let outcome = evaluate_case(first);
    assert!(!outcome.is_passed());

    let report = evaluate_dataset(&dataset);
    assert!(!report.meets_thresholds(&EvalThresholds::default()));
    assert_eq!(
        report
            .confusion
            .count(SemanticState::Completed, SemanticState::Waiting),
        1
    );
    assert!(report.accuracy < 1.0);
}
