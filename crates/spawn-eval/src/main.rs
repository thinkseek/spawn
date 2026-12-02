//! CLI entry point for running Spawn's offline Observer & Jev golden evaluation suite.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::PathBuf;
use std::process::ExitCode;

use spawn_eval::{EvalThresholds, evaluate_dataset_path};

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
                let Ok(val) = raw.parse::<f64>() else {
                    eprintln!("spawn-eval: invalid --min-accuracy '{raw}'");
                    return ExitCode::from(2);
                };
                thresholds.min_accuracy = val;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: spawn-eval [--dataset <path>] [--json] [--min-accuracy <0.0..1.0>]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("spawn-eval: unknown argument '{other}'");
                return ExitCode::from(2);
            }
        }
    }

    let path = dataset_path.unwrap_or_else(default_dataset_path);
    let report = match evaluate_dataset_path(&path) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("spawn-eval: {err}");
            return ExitCode::from(2);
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
        ExitCode::from(1)
    }
}
