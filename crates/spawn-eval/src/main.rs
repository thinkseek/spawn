//! CLI entry point for running Spawn's offline Observer & Jev golden evaluation suite.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::PathBuf;
use std::process::ExitCode;

use spawn_eval::{EvalError, EvalThresholds, evaluate_dataset_path};

fn default_dataset_path() -> PathBuf {
    let local = PathBuf::from("evals/observer/golden_cases.json");
    if local.exists() {
        return local;
    }
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../evals/observer/golden_cases.json"
    ))
}

/// Parse a `--min-*` threshold value: a finite f64 in the inclusive
/// `[0.0, 1.0]` range. Parse or range failures are reported to stderr and
/// return `None` so the caller exits with code 2 (usage error).
fn parse_threshold(raw: &str, flag: &str) -> Option<f64> {
    match raw.parse::<f64>() {
        Ok(value) if value.is_finite() && (0.0..=1.0).contains(&value) => Some(value),
        Ok(value) => {
            eprintln!("spawn-eval: {flag} must be a finite number in [0.0, 1.0], got {value}");
            None
        }
        Err(_) => {
            eprintln!("spawn-eval: invalid {flag} '{raw}' (expected a float in [0.0, 1.0])");
            None
        }
    }
}

fn usage() -> &'static str {
    "Usage: spawn-eval [--dataset <path>] [--json] \
     [--min-accuracy <0.0..1.0>] [--min-precision <0.0..1.0>] \
     [--min-recall <0.0..1.0>] [--min-f1 <0.0..1.0>]"
}

/// Map a dataset-loading/validation error to the process exit code.
///
/// Malformed candidate fixtures — invalid JSON (`EvalError::Json`) or an
/// invalid dataset shape (`EvalError::InvalidDataset`, for example a Tier-2
/// case missing `jev_reply`) — are candidate failures and exit `1`, so the
/// gate's `solo_run` records a verdict instead of classifying the run as a
/// harness fault. An I/O failure (`EvalError::Io`, such as a nonexistent
/// dataset path) is a launch/harness fault and exits `2`, matching usage
/// errors.
fn exit_code_for_eval_error(err: &EvalError) -> ExitCode {
    match err {
        EvalError::Json(_) | EvalError::InvalidDataset(_) => ExitCode::from(1),
        EvalError::Io(_) => ExitCode::from(2),
    }
}

fn main() -> ExitCode {
    let mut dataset_path: Option<PathBuf> = None;
    let mut json_output = false;
    let mut thresholds = EvalThresholds::default();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dataset" => {
                let Some(path) = args.next() else {
                    eprintln!("spawn-eval: --dataset requires a file path");
                    return ExitCode::from(2);
                };
                dataset_path = Some(PathBuf::from(path));
            }
            "--json" => json_output = true,
            "--min-accuracy" => {
                let Some(raw) = args.next() else {
                    eprintln!("spawn-eval: --min-accuracy requires a float");
                    return ExitCode::from(2);
                };
                let Some(value) = parse_threshold(&raw, "--min-accuracy") else {
                    return ExitCode::from(2);
                };
                thresholds.min_accuracy = value;
            }
            "--min-precision" => {
                let Some(raw) = args.next() else {
                    eprintln!("spawn-eval: --min-precision requires a float");
                    return ExitCode::from(2);
                };
                let Some(value) = parse_threshold(&raw, "--min-precision") else {
                    return ExitCode::from(2);
                };
                thresholds.min_precision = value;
            }
            "--min-recall" => {
                let Some(raw) = args.next() else {
                    eprintln!("spawn-eval: --min-recall requires a float");
                    return ExitCode::from(2);
                };
                let Some(value) = parse_threshold(&raw, "--min-recall") else {
                    return ExitCode::from(2);
                };
                thresholds.min_recall = value;
            }
            "--min-f1" => {
                let Some(raw) = args.next() else {
                    eprintln!("spawn-eval: --min-f1 requires a float");
                    return ExitCode::from(2);
                };
                let Some(value) = parse_threshold(&raw, "--min-f1") else {
                    return ExitCode::from(2);
                };
                thresholds.min_f1 = value;
            }
            "--help" | "-h" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("spawn-eval: unknown argument '{other}'");
                eprintln!("{}", usage());
                return ExitCode::from(2);
            }
        }
    }

    let path = dataset_path.unwrap_or_else(default_dataset_path);
    let report = match evaluate_dataset_path(&path) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("spawn-eval: {err}");
            return exit_code_for_eval_error(&err);
        }
    };

    if json_output {
        match serde_json::to_string_pretty(&report) {
            Ok(rendered) => println!("{rendered}"),
            Err(err) => {
                eprintln!("spawn-eval: failed to serialize report: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        print!("{}", report.render_summary());
    }

    if report.meets_thresholds(&thresholds) {
        ExitCode::SUCCESS
    } else {
        eprintln!(
            "spawn-eval: thresholds not met (accuracy={:.4}, precision={:.4}, recall={:.4}, \
             f1={:.4}, structural_failures={}, contract_failures={})",
            report.accuracy,
            report.needs_you.precision(),
            report.needs_you.recall(),
            report.needs_you.f1(),
            report.structural_failures,
            report.contract.failures.len(),
        );
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};
    use std::process::ExitCode;

    use spawn_eval::EvalError;

    use super::{exit_code_for_eval_error, parse_threshold};

    fn assert_threshold(raw: &str, flag: &str, expected: f64) {
        let value = parse_threshold(raw, flag).expect("threshold parses");
        assert!((value - expected).abs() < f64::EPSILON, "{raw} -> {value}");
    }

    #[test]
    fn threshold_parser_accepts_inclusive_unit_range() {
        assert_threshold("0", "--min-accuracy", 0.0);
        assert_threshold("0.0", "--min-accuracy", 0.0);
        assert_threshold("1", "--min-accuracy", 1.0);
        assert_threshold("1.0", "--min-accuracy", 1.0);
        assert_threshold("0.90", "--min-precision", 0.90);
    }

    #[test]
    fn threshold_parser_rejects_out_of_range_and_non_finite() {
        assert_eq!(parse_threshold("-0.01", "--min-accuracy"), None);
        assert_eq!(parse_threshold("1.01", "--min-recall"), None);
        assert_eq!(parse_threshold("2", "--min-f1"), None);
        assert_eq!(parse_threshold("NaN", "--min-accuracy"), None);
        assert_eq!(parse_threshold("inf", "--min-accuracy"), None);
        assert_eq!(parse_threshold("-inf", "--min-accuracy"), None);
        assert_eq!(parse_threshold("not-a-float", "--min-precision"), None);
        assert_eq!(parse_threshold("", "--min-recall"), None);
    }

    /// R4 P2-4: malformed candidate fixtures (invalid JSON and an invalid
    /// dataset shape such as a Tier-2 case missing `jev_reply`) map to exit
    /// `1` (candidate failure), while an I/O error maps to exit `2` (harness
    /// fault). The gate's `solo_run` classifies these differently.
    #[test]
    fn eval_error_exit_codes_separate_candidate_and_harness_faults() {
        let json_error = EvalError::Json(
            serde_json::from_str::<serde_json::Value>("{not valid json").expect_err("json fails"),
        );
        assert_eq!(exit_code_for_eval_error(&json_error), ExitCode::from(1));

        let invalid_dataset = EvalError::InvalidDataset(
            "tier-2 case 'synthetic_missing_reply' is missing jev_reply".to_string(),
        );
        assert_eq!(
            exit_code_for_eval_error(&invalid_dataset),
            ExitCode::from(1)
        );

        let io_error = EvalError::Io(Error::new(ErrorKind::NotFound, "no such dataset file"));
        assert_eq!(exit_code_for_eval_error(&io_error), ExitCode::from(2));
    }
}
