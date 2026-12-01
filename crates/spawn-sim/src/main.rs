//! CLI entrypoint for `spawn-sim` (cross-loop causal-invariant chaos simulator).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::process::ExitCode;

use serde::Serialize;
use spawn_sim::{
    FaultConfig, InjectedBug, InvariantId, InvariantViolation, SimConfig, SimReport, Simulation,
    TraceStep,
};

#[derive(Debug, Clone, Copy)]
struct CliOptions {
    seeds: usize,
    steps: usize,
    start_seed: u64,
    json: bool,
    verify_bug_detection: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            seeds: 100,
            steps: 300,
            start_seed: 1,
            json: false,
            verify_bug_detection: false,
        }
    }
}

#[derive(Debug, Serialize)]
struct BugCheckResult {
    bug: InjectedBug,
    detected: bool,
    seed: Option<u64>,
    invariant: Option<InvariantId>,
    step: Option<usize>,
}

#[derive(Debug, Serialize)]
struct FailureDetail {
    seed: u64,
    violation: InvariantViolation,
    tail_trace: Vec<TraceStep>,
}

#[derive(Debug, Serialize)]
struct SimCliSummary {
    passed: bool,
    start_seed: u64,
    seeds_requested: usize,
    seeds_completed: usize,
    steps_per_seed: usize,
    events_recorded: usize,
    landings_completed: usize,
    stop_retries: usize,
    crash_recoveries: usize,
    faults_injected: usize,
    failure: Option<FailureDetail>,
    bug_checks: Vec<BugCheckResult>,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(Some(opts)) => opts,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("spawn-sim: {err}");
            return ExitCode::from(2);
        }
    };

    let mut summary = run_clean_sweep(opts);
    if summary.passed && opts.verify_bug_detection {
        summary.bug_checks = verify_all_bug_injections(opts);
        if summary.bug_checks.iter().any(|check| !check.detected) {
            summary.passed = false;
        }
    }

    if opts.json {
        match serde_json::to_string_pretty(&summary) {
            Ok(rendered) => println!("{rendered}"),
            Err(err) => {
                eprintln!("spawn-sim: JSON serialization failed: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        print_human_summary(&summary);
    }

    if summary.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn parse_args(args: &[String]) -> Result<Option<CliOptions>, String> {
    let mut opts = CliOptions::default();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--help" | "-h" => {
                println!(
                    "Usage: spawn-sim [--seeds <N>] [--steps <N>] [--start-seed <S>] [--json] [--verify-bug-detection]"
                );
                return Ok(None);
            }
            "--seeds" => {
                opts.seeds = parse_value(args, &mut idx, "--seeds")?;
                if opts.seeds == 0 {
                    return Err("--seeds must be >= 1".to_string());
                }
            }
            "--steps" => {
                opts.steps = parse_value(args, &mut idx, "--steps")?;
                if opts.steps == 0 {
                    return Err("--steps must be >= 1".to_string());
                }
            }
            "--start-seed" => {
                opts.start_seed = parse_value(args, &mut idx, "--start-seed")?;
            }
            "--json" => {
                opts.json = true;
                idx += 1;
            }
            "--verify-bug-detection" => {
                opts.verify_bug_detection = true;
                idx += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(Some(opts))
}

fn parse_value<T: std::str::FromStr>(
    args: &[String],
    idx: &mut usize,
    flag: &str,
) -> Result<T, String> {
    let Some(raw) = args.get(*idx + 1) else {
        return Err(format!("{flag} requires a value"));
    };
    let parsed = raw
        .parse::<T>()
        .map_err(|_| format!("invalid value for {flag}: `{raw}`"))?;
    *idx += 2;
    Ok(parsed)
}

fn run_clean_sweep(opts: CliOptions) -> SimCliSummary {
    let mut summary = SimCliSummary {
        passed: true,
        start_seed: opts.start_seed,
        seeds_requested: opts.seeds,
        seeds_completed: 0,
        steps_per_seed: opts.steps,
        events_recorded: 0,
        landings_completed: 0,
        stop_retries: 0,
        crash_recoveries: 0,
        faults_injected: 0,
        failure: None,
        bug_checks: Vec::new(),
    };

    for offset in 0..opts.seeds {
        let seed = opts.start_seed.saturating_add(offset as u64);
        let report = Simulation::run(&SimConfig {
            seed,
            max_steps: opts.steps,
            faults: FaultConfig::default(),
            bug_injection: None,
        });
        summary.seeds_completed += 1;
        summary.events_recorded += report.events_recorded;
        summary.landings_completed += report.landings_completed;
        summary.stop_retries += report.stop_retries;
        summary.crash_recoveries += report.crash_recoveries;
        summary.faults_injected += report.faults_injected;

        if let Some(violation) = report.violation {
            let tail_start = report.trace.len().saturating_sub(5);
            summary.passed = false;
            summary.failure = Some(FailureDetail {
                seed,
                violation,
                tail_trace: report.trace[tail_start..].to_vec(),
            });
            break;
        }
    }
    summary
}

fn verify_all_bug_injections(opts: CliOptions) -> Vec<BugCheckResult> {
    let cases = [
        (
            InjectedBug::CountFailedStopAsDone,
            FaultConfig {
                failed_command_pct: 100,
                ..FaultConfig::default()
            },
        ),
        (
            InjectedBug::GateWithoutCheckpointSeq,
            FaultConfig {
                pre_checkpoint_report_pct: 100,
                ..FaultConfig::default()
            },
        ),
        (
            InjectedBug::TreatMissingObservationAsIdle,
            FaultConfig::default(),
        ),
        (
            InjectedBug::SkipCasMainCheck,
            FaultConfig {
                pre_checkpoint_report_pct: 0,
                concurrent_owner_push_pct: 90,
                ..FaultConfig::default()
            },
        ),
        (
            InjectedBug::DropLandedRecovery,
            FaultConfig {
                pre_checkpoint_report_pct: 0,
                crash_after_cas_pct: 100,
                concurrent_owner_push_pct: 0,
                ..FaultConfig::default()
            },
        ),
        (InjectedBug::WaitOnRetiredAutoMerge, FaultConfig::default()),
    ];

    let bug_steps = opts.steps.max(400);
    cases
        .into_iter()
        .map(|(bug, faults)| {
            detect_single_bug(bug, &faults, opts.start_seed, opts.seeds, bug_steps)
        })
        .collect()
}

fn detect_single_bug(
    bug: InjectedBug,
    faults: &FaultConfig,
    start_seed: u64,
    max_seeds: usize,
    steps: usize,
) -> BugCheckResult {
    for offset in 0..max_seeds {
        let seed = start_seed.saturating_add(offset as u64);
        let report: SimReport = Simulation::run(&SimConfig {
            seed,
            max_steps: steps,
            faults: faults.clone(),
            bug_injection: Some(bug),
        });
        if let Some(violation) = report.violation {
            return BugCheckResult {
                bug,
                detected: true,
                seed: Some(seed),
                invariant: Some(violation.invariant),
                step: Some(violation.step),
            };
        }
    }
    BugCheckResult {
        bug,
        detected: false,
        seed: None,
        invariant: None,
        step: None,
    }
}

fn print_human_summary(summary: &SimCliSummary) {
    println!(
        "spawn-sim: seeds={}/{} steps={} landings={} stop_retries={} crash_recoveries={} faults={} events={}",
        summary.seeds_completed,
        summary.seeds_requested,
        summary.steps_per_seed,
        summary.landings_completed,
        summary.stop_retries,
        summary.crash_recoveries,
        summary.faults_injected,
        summary.events_recorded
    );
    if let Some(ref fail) = summary.failure {
        eprintln!(
            "FAIL seed={} invariant={:?} step={}: {}",
            fail.seed, fail.violation.invariant, fail.violation.step, fail.violation.detail
        );
        for step in &fail.tail_trace {
            eprintln!(
                "  trace step={} actor={:?}: {}",
                step.step, step.actor, step.summary
            );
        }
    }
    for check in &summary.bug_checks {
        if check.detected {
            println!(
                "bug-check PASS {:?} caught as {:?} at seed={:?} step={:?}",
                check.bug, check.invariant, check.seed, check.step
            );
        } else {
            eprintln!("bug-check FAIL {:?} escaped detection", check.bug);
        }
    }
}
