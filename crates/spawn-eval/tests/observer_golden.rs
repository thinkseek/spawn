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
        report.total_cases >= 35,
        "expected >= 35 golden cases, found {}",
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

/// R2 P2-1 end-to-end through the compiled CLI: a one-case dataset whose state
/// and `needs_you` match (so all four aggregate metrics are 1.0) but whose
/// expected `wait_reason` drifts must make `spawn-eval --min-accuracy 1.0`
/// exit non-zero (1) and name `structural_failures=1` in both the summary and
/// the threshold error. Before the R2 fix this run exited 0.
#[test]
fn r2_cli_exits_nonzero_on_wait_reason_structural_failure() {
    use std::process::Command;

    // Running phase with one open tool and a pending permission prompt
    // derives `WAITING_FOR_USER_PERMISSION`; the expectation deliberately
    // names a different reason.
    let dataset_json = r#"{
      "version": 1,
      "cases": [
        {
          "id": "cli_r2_wait_reason_drift",
          "description": "perfect aggregate metrics but a drifted wait reason",
          "tier": "rules",
          "input": {
            "execution_active": true,
            "open_tools": 1,
            "permission_pending": true
          },
          "expected": {
            "state": "BLOCKED",
            "wait_reason": "JUDGE_UNAVAILABLE",
            "needs_you": true,
            "attention_reason": "permission"
          }
        }
      ]
    }"#;

    let dataset_path = std::env::temp_dir().join(format!(
        "spawn-eval-r2-structural-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos()
    ));
    std::fs::write(&dataset_path, dataset_json).expect("write temporary dataset");

    let binary = env!("CARGO_BIN_EXE_spawn-eval");
    let output = Command::new(binary)
        .arg("--dataset")
        .arg(&dataset_path)
        .arg("--min-accuracy")
        .arg("1.0")
        .output()
        .expect("spawn-eval binary runs");

    let _ = std::fs::remove_file(&dataset_path);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "structural wait_reason drift must exit 1\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("structural_failures=1"),
        "summary must report structural_failures=1, got stdout:\n{stdout}"
    );
    assert!(
        stderr.contains("structural_failures=1"),
        "threshold error must name structural_failures=1, got stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("thresholds not met"),
        "expected the threshold failure message, got stderr:\n{stderr}"
    );
}
