//! CLI entry point for running Spawn's offline Observer & Jev golden evaluation suite.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use spawn_eval::{EvalError, EvalThresholds, evaluate_dataset_path};

/// Write `text` to standard output without panicking.
///
/// R9 P2-3: the standard stdout/stderr printing macros panic when the
/// underlying write fails (for example stdout redirected to `/dev/full`,
/// which returns `ENOSPC`), turning a successful golden run into exit `101`.
/// These helpers lock the stream and explicitly ignore write/flush errors so
/// the process always reaches its intended `ExitCode`; the gate probes
/// `/dev/full` and requires the real verdict code (`0`/`1`/`2`), never
/// `101`.
fn write_stdout(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// Write `text` followed by a newline to standard output, ignoring I/O errors.
fn write_stdout_line(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Write `text` followed by a newline to standard error, ignoring I/O errors.
fn write_stderr_line(text: &str) {
    let mut err = io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.write_all(b"\n");
    let _ = err.flush();
}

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
            write_stderr_line(&format!(
                "spawn-eval: {flag} must be a finite number in [0.0, 1.0], got {value}"
            ));
            None
        }
        Err(_) => {
            write_stderr_line(&format!(
                "spawn-eval: invalid {flag} '{raw}' (expected a float in [0.0, 1.0])"
            ));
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

/// The parsed CLI action.
#[derive(Debug)]
enum CliCommand {
    /// Run the golden evaluation.
    Run {
        /// Raw `--dataset` path as OS bytes; `None` selects the built-in
        /// default dataset path. Keeping [`OsString`] preserves valid Unix
        /// paths containing non-UTF-8 bytes.
        dataset_path: Option<OsString>,
        /// Emit the full report as pretty JSON instead of the summary.
        json_output: bool,
        /// Aggregate threshold floors.
        thresholds: EvalThresholds,
    },
    /// Print the usage text and exit successfully (`--help`/`-h`).
    Help,
}

/// Consume the next argument as a `--min-*` threshold operand.
///
/// The operand is an [`OsString`]: a missing operand or one that is not valid
/// UTF-8 is a usage error (exit `2`) without panicking, and a present
/// UTF-8 operand is delegated to [`parse_threshold`] for the finite
/// `[0.0, 1.0]` range check (which already prints the diagnostic).
fn parse_threshold_arg<I>(args: &mut I, flag: &'static str) -> Result<f64, i32>
where
    I: Iterator<Item = OsString>,
{
    let Some(raw_arg) = args.next() else {
        write_stderr_line(&format!("spawn-eval: {flag} requires a float"));
        return Err(2);
    };
    let Some(raw) = raw_arg.to_str() else {
        write_stderr_line(&format!("spawn-eval: {flag} value is not valid UTF-8"));
        return Err(2);
    };
    parse_threshold(raw, flag).ok_or(2)
}

/// Parse the command-line arguments supplied AFTER the program name.
///
/// Arguments are read as [`OsString`] (via `std::env::args_os` in `main`) so
/// a valid Unix `--dataset` path containing non-UTF-8 bytes is accepted and
/// handed to [`PathBuf`] losslessly. Flag names and threshold operands are
/// matched as UTF-8; a non-UTF-8 token or a malformed value prints a crisp
/// stderr diagnostic and returns `Err(2)` (the process usage exit code),
/// never panicking on `std::env::args`'s UTF-8 requirement.
fn parse_cli_args<I>(args: I) -> Result<CliCommand, i32>
where
    I: IntoIterator<Item = OsString>,
{
    let mut dataset_path: Option<OsString> = None;
    let mut json_output = false;
    let mut thresholds = EvalThresholds::default();

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let Some(flag) = arg.to_str() else {
            write_stderr_line(&format!(
                "spawn-eval: unknown argument '{}' (non-UTF-8 command-line bytes)",
                arg.to_string_lossy()
            ));
            write_stderr_line(usage());
            return Err(2);
        };
        match flag {
            "--dataset" => {
                let Some(path) = args.next() else {
                    write_stderr_line("spawn-eval: --dataset requires a file path");
                    return Err(2);
                };
                dataset_path = Some(path);
            }
            "--json" => json_output = true,
            "--min-accuracy" => {
                thresholds.min_accuracy = parse_threshold_arg(&mut args, "--min-accuracy")?;
            }
            "--min-precision" => {
                thresholds.min_precision = parse_threshold_arg(&mut args, "--min-precision")?;
            }
            "--min-recall" => {
                thresholds.min_recall = parse_threshold_arg(&mut args, "--min-recall")?;
            }
            "--min-f1" => {
                thresholds.min_f1 = parse_threshold_arg(&mut args, "--min-f1")?;
            }
            "--help" | "-h" => return Ok(CliCommand::Help),
            other => {
                write_stderr_line(&format!("spawn-eval: unknown argument '{other}'"));
                write_stderr_line(usage());
                return Err(2);
            }
        }
    }

    Ok(CliCommand::Run {
        dataset_path,
        json_output,
        thresholds,
    })
}

fn main() -> ExitCode {
    let command = match parse_cli_args(std::env::args_os().skip(1)) {
        Ok(command) => command,
        Err(code) => {
            let code = u8::try_from(code).unwrap_or(2);
            return ExitCode::from(code);
        }
    };
    let CliCommand::Run {
        dataset_path,
        json_output,
        thresholds,
    } = command
    else {
        write_stdout_line(usage());
        return ExitCode::SUCCESS;
    };

    // `PathBuf::from(OsString)` preserves every byte of a non-UTF-8 path.
    let path = dataset_path.map_or_else(default_dataset_path, PathBuf::from);
    let report = match evaluate_dataset_path(&path) {
        Ok(report) => report,
        Err(err) => {
            write_stderr_line(&format!("spawn-eval: {err}"));
            return exit_code_for_eval_error(&err);
        }
    };

    if json_output {
        match serde_json::to_string_pretty(&report) {
            Ok(rendered) => write_stdout_line(&rendered),
            Err(err) => {
                write_stderr_line(&format!("spawn-eval: failed to serialize report: {err}"));
                return ExitCode::from(2);
            }
        }
    } else {
        write_stdout(&report.render_summary());
    }

    if report.meets_thresholds(&thresholds) {
        ExitCode::SUCCESS
    } else {
        write_stderr_line(&format!(
            "spawn-eval: thresholds not met (accuracy={:.4}, precision={:.4}, recall={:.4}, \
             f1={:.4}, structural_failures={}, contract_failures={})",
            report.accuracy,
            report.needs_you.precision(),
            report.needs_you.recall(),
            report.needs_you.f1(),
            report.structural_failures,
            report.contract.failures.len(),
        ));
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::{Error, ErrorKind};
    use std::process::ExitCode;

    use spawn_eval::EvalError;

    use super::{CliCommand, exit_code_for_eval_error, parse_cli_args, parse_threshold};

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

    /// R6 P2-3: a valid `--dataset` path containing a non-UTF-8 byte (`0xff`)
    /// parses through `args_os`/`OsString` without panicking and survives into
    /// the `PathBuf` with the exact original bytes.
    #[cfg(unix)]
    #[test]
    fn r6_p2_3_dataset_path_accepts_non_utf8_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let raw_bytes: Vec<u8> = b"/tmp/spawn-eval-golden-\xff.json".to_vec();
        let raw_path = OsString::from_vec(raw_bytes.clone());
        let args = vec![OsString::from("--dataset"), raw_path.clone()];

        let command = parse_cli_args(args).expect("a non-UTF-8 dataset path is accepted");
        let CliCommand::Run { dataset_path, .. } = command else {
            panic!("expected a Run command");
        };
        let dataset_os = dataset_path.expect("--dataset value is retained");
        assert_eq!(dataset_os, raw_path, "OsString is preserved verbatim");

        let path = std::path::PathBuf::from(dataset_os);
        assert_eq!(path.into_os_string().into_vec(), raw_bytes);
    }

    /// R6 P2-3: a non-UTF-8 unknown flag is a clean usage error (exit `2`)
    /// instead of panicking inside `std::env::args`.
    #[cfg(unix)]
    #[test]
    fn r6_p2_3_non_utf8_unknown_flag_returns_usage_error() {
        use std::os::unix::ffi::OsStringExt;

        let bad_flag = OsString::from_vec(vec![b'-', b'-', 0xff, b'x']);
        let error =
            parse_cli_args(vec![bad_flag]).expect_err("a non-UTF-8 flag must be a usage error");
        assert_eq!(error, 2);
    }

    /// R6 P2-3: a non-UTF-8 `--min-accuracy` operand is a clean usage error
    /// (exit `2`) instead of panicking on the UTF-8 conversion.
    #[cfg(unix)]
    #[test]
    fn r6_p2_3_non_utf8_threshold_operand_returns_usage_error() {
        use std::os::unix::ffi::OsStringExt;

        let bad_value = OsString::from_vec(vec![b'1', 0xff]);
        let args = vec![OsString::from("--min-accuracy"), bad_value];
        let error =
            parse_cli_args(args).expect_err("a non-UTF-8 threshold operand must be a usage error");
        assert_eq!(error, 2);
    }

    /// R6 P2-3: ordinary parsing still wires every threshold and the JSON
    /// flag through the extracted parser (regression for the refactor).
    #[test]
    fn parse_cli_args_wires_known_flags() {
        let args = vec![
            OsString::from("--json"),
            OsString::from("--min-accuracy"),
            OsString::from("0.5"),
            OsString::from("--min-f1"),
            OsString::from("0.25"),
            OsString::from("--dataset"),
            OsString::from("golden.json"),
        ];
        let command = parse_cli_args(args).expect("known flags parse");
        let CliCommand::Run {
            dataset_path,
            json_output,
            thresholds,
        } = command
        else {
            panic!("expected Run");
        };
        assert!(json_output);
        assert_eq!(dataset_path, Some(OsString::from("golden.json")));
        assert!((thresholds.min_accuracy - 0.5).abs() < f64::EPSILON);
        assert!((thresholds.min_f1 - 0.25).abs() < f64::EPSILON);
        // Unset floors keep the strict `Default` of 1.0.
        assert!((thresholds.min_precision - 1.0).abs() < f64::EPSILON);
        assert!((thresholds.min_recall - 1.0).abs() < f64::EPSILON);
        assert_eq!(thresholds.max_contract_failures, 0);

        let help = parse_cli_args(vec![OsString::from("--help")]).expect("help parses");
        assert!(matches!(help, CliCommand::Help));

        let unknown = parse_cli_args(vec![OsString::from("--bogus")]);
        assert_eq!(unknown.err(), Some(2));
    }
}
