//! CLI entrypoint for `spawn-sim` (cross-loop causal-invariant chaos simulator).
//!
//! Modes:
//! - default: sweep `--seeds` clean seeds at `--steps` steps each and require
//!   zero invariant violations;
//! - `--verify-bug-detection`: additionally search seeds for each of the six
//!   injected §14 bugs and require the *expected* invariant mapping;
//! - `--shrink`: when a bug is detected, binary-search the minimal reproducing
//!   `max_steps` and report it.
//!
//! Exit codes: `0` all sweeps/checks passed; `1` an invariant violation or a
//! missed/mismapped bug; `2` usage or serialization error.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::process::ExitCode;

use serde::Serialize;
use spawn_sim::{
    BugCase, FaultConfig, InjectedBug, InvariantId, InvariantViolation, SimConfig, SimReport,
    Simulation, TraceStep, bug_cases, shrink_to_minimal_steps,
};

/// Parsed command-line options.
#[derive(Debug, Clone, Copy)]
struct CliOptions {
    /// Number of seeds to sweep (and to search per bug case).
    seeds: usize,
    /// Step bound per clean run.
    steps: usize,
    /// First seed value.
    start_seed: u64,
    /// Emit machine-readable JSON instead of the human summary.
    json: bool,
    /// Run the six bug-detection cases with their expected invariant mapping.
    verify_bug_detection: bool,
    /// Shrink each detected counterexample to its minimal step bound.
    shrink: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            seeds: 100,
            steps: 300,
            start_seed: 1,
            json: false,
            verify_bug_detection: false,
            shrink: false,
        }
    }
}

/// Result of one bug-detection search.
#[derive(Debug, Serialize)]
struct BugCheckResult {
    /// Injected bug variant.
    bug: InjectedBug,
    /// Whether any seed produced a violation.
    detected: bool,
    /// Whether the fired invariant equals the required mapping.
    mapping_ok: bool,
    /// Required invariant for this bug.
    expected_invariant: Option<InvariantId>,
    /// Seed that first triggered the bug.
    seed: Option<u64>,
    /// Invariant actually raised.
    invariant: Option<InvariantId>,
    /// Step at which the violation was observed.
    step: Option<usize>,
    /// Minimal reproducing step bound when `--shrink` was set.
    min_steps: Option<usize>,
}

/// A clean-sweep failure with its tail trace.
#[derive(Debug, Serialize)]
struct FailureDetail {
    /// Seed that violated an invariant.
    seed: u64,
    /// The violation.
    violation: InvariantViolation,
    /// Last trace steps before the failure.
    tail_trace: Vec<TraceStep>,
}

/// Full CLI summary (human or JSON rendered).
#[derive(Debug, Serialize)]
struct SimCliSummary {
    /// Overall pass flag.
    passed: bool,
    /// First seed used.
    start_seed: u64,
    /// Requested seed count.
    seeds_requested: usize,
    /// Seeds actually completed.
    seeds_completed: usize,
    /// Step bound per seed.
    steps_per_seed: usize,
    /// Total events recorded.
    events_recorded: usize,
    /// Total landings.
    landings_completed: usize,
    /// Total Stop retries.
    stop_retries: usize,
    /// Total Start retries.
    start_retries: usize,
    /// Total Input retries.
    input_retries: usize,
    /// Total crash recoveries.
    crash_recoveries: usize,
    /// Total successful Start outcomes.
    start_succeeded: usize,
    /// Total successful Input outcomes.
    input_succeeded: usize,
    /// Total explicit idle inferences.
    idle_inferences: usize,
    /// Total injected fault events.
    faults_injected: usize,
    /// First clean-sweep failure, if any.
    failure: Option<FailureDetail>,
    /// Per-bug verification results.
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

    // Compute the inclusive seed window with checked arithmetic so an
    // overflowing `--start-seed + --seeds - 1` is a usage error (exit 2)
    // instead of silently wrapping into a duplicate `u64::MAX` seed.
    let end_seed = match inclusive_end_seed(opts.start_seed, opts.seeds) {
        Ok(end_seed) => end_seed,
        Err(err) => {
            eprintln!("spawn-sim: {err}");
            return ExitCode::from(2);
        }
    };

    let mut summary = run_clean_sweep(opts, end_seed);
    if summary.passed && opts.verify_bug_detection {
        summary.bug_checks = verify_all_bug_injections(opts, end_seed);
        if summary
            .bug_checks
            .iter()
            .any(|check| !check.detected || !check.mapping_ok)
        {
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

/// Parse CLI arguments. `Ok(None)` means `--help` was printed.
fn parse_args(args: &[String]) -> Result<Option<CliOptions>, String> {
    let mut opts = CliOptions::default();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--help" | "-h" => {
                println!(
                    "Usage: spawn-sim [--seeds <N>] [--steps <N>] [--start-seed <S>] \
                     [--json] [--verify-bug-detection] [--shrink]\n\
                     \n\
                     "
                );
                println!(
                    "  --seeds <N>               clean-sweep seed count (default 100); \
                     also the per-bug search width"
                );
                println!(
                    "  --steps <N>               step bound per run (default 300; \
                     bug searches use at least 400)"
                );
                println!("  --start-seed <S>          first seed (default 1)");
                println!("  --json                    emit the summary as pretty JSON");
                println!(
                    "  --verify-bug-detection    sweep all six §14 bug injections and \
                     assert the expected invariant mapping"
                );
                println!(
                    "  --shrink                  binary-search the minimal reproducing \
                     step bound for each detected bug"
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
            "--shrink" => {
                opts.shrink = true;
                idx += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(Some(opts))
}

/// Parse a `--flag <value>` pair into `T`.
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

/// Compute the inclusive final seed of a sweep window containing exactly
/// `seeds` seeds: `start_seed ..= end_seed` where
/// `end_seed = start_seed.checked_add(seeds - 1)`.
///
/// `seeds >= 1` is already enforced by [`parse_args`]; the check is repeated
/// here so the invariant holds for any caller. On overflow the caller reports
/// a usage error and exits with code `2` rather than iterating a wrapped,
/// duplicate seed window.
fn inclusive_end_seed(start_seed: u64, seeds: usize) -> Result<u64, String> {
    if seeds == 0 {
        return Err("--seeds must be >= 1".to_string());
    }
    let span = (seeds - 1) as u64;
    start_seed
        .checked_add(span)
        .ok_or_else(|| "seed range overflows u64".to_string())
}

/// Run the clean (no-bug) seed sweep and aggregate counters.
fn run_clean_sweep(opts: CliOptions, end_seed: u64) -> SimCliSummary {
    let mut summary = SimCliSummary {
        passed: true,
        start_seed: opts.start_seed,
        seeds_requested: opts.seeds,
        seeds_completed: 0,
        steps_per_seed: opts.steps,
        events_recorded: 0,
        landings_completed: 0,
        stop_retries: 0,
        start_retries: 0,
        input_retries: 0,
        crash_recoveries: 0,
        start_succeeded: 0,
        input_succeeded: 0,
        idle_inferences: 0,
        faults_injected: 0,
        failure: None,
        bug_checks: Vec::new(),
    };

    for seed in opts.start_seed..=end_seed {
        let report = Simulation::run(&SimConfig {
            seed,
            max_steps: opts.steps,
            faults: FaultConfig::default(),
            bug_injection: None,
        });
        summary.seeds_completed += 1;
        accumulate_report(&mut summary, &report);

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

/// Add one run's counters to the CLI summary.
fn accumulate_report(summary: &mut SimCliSummary, report: &SimReport) {
    summary.events_recorded += report.events_recorded;
    summary.landings_completed += report.landings_completed;
    summary.stop_retries += report.stop_retries;
    summary.start_retries += report.start_retries;
    summary.input_retries += report.input_retries;
    summary.crash_recoveries += report.crash_recoveries;
    summary.start_succeeded += report.start_succeeded;
    summary.input_succeeded += report.input_succeeded;
    summary.idle_inferences += report.idle_inferences;
    summary.faults_injected += report.faults_injected;
}

/// Run every canonical bug case over the seed window.
fn verify_all_bug_injections(opts: CliOptions, end_seed: u64) -> Vec<BugCheckResult> {
    let bug_steps = opts.steps.max(400);
    bug_cases()
        .into_iter()
        .map(|case| detect_single_bug(&case, opts.start_seed, end_seed, bug_steps, opts.shrink))
        .collect()
}

/// Search seeds for one bug case and verify the expected invariant mapping.
fn detect_single_bug(
    case: &BugCase,
    start_seed: u64,
    end_seed: u64,
    steps: usize,
    shrink: bool,
) -> BugCheckResult {
    for seed in start_seed..=end_seed {
        let config = SimConfig {
            seed,
            max_steps: steps,
            faults: case.faults.clone(),
            bug_injection: Some(case.bug),
        };
        let report = Simulation::run(&config);
        if let Some(violation) = report.violation {
            let mapping_ok = violation.invariant == case.expected_invariant;
            let min_steps = if shrink {
                shrink_to_minimal_steps(&config).map(|shrunk| shrunk.config.max_steps)
            } else {
                None
            };
            return BugCheckResult {
                bug: case.bug,
                detected: true,
                mapping_ok,
                expected_invariant: Some(case.expected_invariant),
                seed: Some(seed),
                invariant: Some(violation.invariant),
                step: Some(violation.step),
                min_steps,
            };
        }
    }
    BugCheckResult {
        bug: case.bug,
        detected: false,
        mapping_ok: false,
        expected_invariant: Some(case.expected_invariant),
        seed: None,
        invariant: None,
        step: None,
        min_steps: None,
    }
}

/// Render the human-readable summary to stdout/stderr.
fn print_human_summary(summary: &SimCliSummary) {
    println!(
        "spawn-sim: seeds={}/{} steps={} landings={} start_ok={} input_ok={} \
         stop_retries={} start_retries={} input_retries={} crash_recoveries={} \
         idle_inferences={} faults={} events={}",
        summary.seeds_completed,
        summary.seeds_requested,
        summary.steps_per_seed,
        summary.landings_completed,
        summary.start_succeeded,
        summary.input_succeeded,
        summary.stop_retries,
        summary.start_retries,
        summary.input_retries,
        summary.crash_recoveries,
        summary.idle_inferences,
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
        if check.detected && check.mapping_ok {
            println!(
                "bug-check PASS {:?} -> {:?} (expected {:?}) seed={:?} step={:?} min_steps={}",
                check.bug,
                check.invariant,
                check.expected_invariant,
                check.seed,
                check.step,
                check
                    .min_steps
                    .map_or_else(|| "-".to_string(), |n| n.to_string())
            );
        } else if check.detected {
            eprintln!(
                "bug-check MAPPING-FAIL {:?}: raised {:?}, expected {:?} (seed={:?})",
                check.bug, check.invariant, check.expected_invariant, check.seed
            );
        } else {
            eprintln!("bug-check FAIL {:?} escaped detection", check.bug);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::inclusive_end_seed;

    #[test]
    fn seed_range_end_is_inclusive_and_exact_width() {
        assert_eq!(inclusive_end_seed(1, 100), Ok(100));
        assert_eq!(inclusive_end_seed(1, 1), Ok(1));
        assert_eq!(
            inclusive_end_seed(u64::MAX, 1),
            Ok(u64::MAX),
            "a single u64::MAX seed is valid"
        );
    }

    #[test]
    fn seed_range_overflow_is_a_clean_error() {
        let err = inclusive_end_seed(u64::MAX, 2).expect_err("MAX + 1 must overflow");
        assert_eq!(err, "seed range overflows u64");
        assert_eq!(
            inclusive_end_seed(0, 0),
            Err("--seeds must be >= 1".to_string())
        );
    }
}
