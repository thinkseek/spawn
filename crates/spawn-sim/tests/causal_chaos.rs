//! End-to-end causal-chaos suite for `spawn-sim`.
//!
//! Covers the upgraded P0/P1 contract:
//! - a clean 200-seed × 300-step sweep with zero invariant violations and
//!   real lifecycle activity (Start/Input/Stop, landings, crash recovery);
//! - every one of the six `InjectedBug` variants is caught over a seed search
//!   and raises exactly its required `InvariantId` (the corrected mapping);
//! - the shrinking helper reduces every failing case to a minimal prefix that
//!   still reproduces the same invariant, and the bound minus one is clean;
//! - identical configs produce byte-identical JSON reports (deterministic
//!   replay) and reports survive a JSON round-trip;
//! - clock skew never changes the clean-sweep verdict;
//! - the shipped CLI smoke (JSON mode + help) works through `CARGO_BIN_EXE`.

#![allow(missing_docs)]

use std::process::Command;

use spawn_sim::{
    FaultConfig, InjectedBug, InvariantId, SimConfig, Simulation, bug_cases,
    shrink_to_minimal_steps,
};

fn clean_config(seed: u64, steps: usize) -> SimConfig {
    SimConfig {
        seed,
        max_steps: steps,
        faults: FaultConfig::default(),
        bug_injection: None,
    }
}

#[test]
fn clean_baseline_200_seeds_zero_violations_and_real_activity() {
    let mut total_landings = 0usize;
    let mut total_stop_retries = 0usize;
    let mut total_start_retries = 0usize;
    let mut total_input_retries = 0usize;
    let mut total_crash_recoveries = 0usize;
    let mut total_start_succeeded = 0usize;
    let mut total_input_succeeded = 0usize;
    let mut total_idle_inferences = 0usize;
    let mut total_events = 0usize;

    for seed in 1..=200u64 {
        let report = Simulation::run(&clean_config(seed, 300));
        assert!(
            report.violation.is_none(),
            "clean seed {seed} violated {:?} at step {}: {}",
            report.violation.as_ref().map(|v| v.invariant),
            report.violation.as_ref().map_or(0, |v| v.step),
            report
                .violation
                .as_ref()
                .map_or_else(String::new, |v| v.detail.clone())
        );
        total_landings += report.landings_completed;
        total_stop_retries += report.stop_retries;
        total_start_retries += report.start_retries;
        total_input_retries += report.input_retries;
        total_crash_recoveries += report.crash_recoveries;
        total_start_succeeded += report.start_succeeded;
        total_input_succeeded += report.input_succeeded;
        total_idle_inferences += report.idle_inferences;
        total_events += report.events_recorded;
    }

    assert!(total_events > 0, "expected an active event log");
    assert!(
        total_landings > 0,
        "expected real task landings across 200 seeds"
    );
    assert!(total_stop_retries > 0, "expected failed Stop retries");
    assert!(total_start_retries > 0, "expected failed Start retries");
    assert!(total_input_retries > 0, "expected failed Input retries");
    assert!(total_crash_recoveries > 0, "expected CAS crash recoveries");
    assert!(
        total_start_succeeded > 0,
        "expected successful Start lifecycles"
    );
    assert!(
        total_input_succeeded > 0,
        "expected successful Input lifecycles"
    );
    assert!(
        total_idle_inferences > 0,
        "expected covered idle inferences"
    );
}

#[test]
fn bug_case_table_has_exactly_the_six_required_mappings() {
    let cases = bug_cases();
    assert_eq!(cases.len(), 6, "six injected bug variants");

    let expected = [
        (
            InjectedBug::CountFailedStopAsDone,
            InvariantId::IntentIsNotOutcome,
        ),
        (
            InjectedBug::GateWithoutCheckpointSeq,
            InvariantId::NoCrossLoopOrderingAssumption,
        ),
        (
            InjectedBug::TreatMissingObservationAsIdle,
            InvariantId::AbsenceIsNotState,
        ),
        (
            InjectedBug::SkipCasMainCheck,
            InvariantId::LatestStateIsNotEvidence,
        ),
        (
            InjectedBug::DropLandedRecovery,
            InvariantId::LatestStateIsNotEvidence,
        ),
        (
            InjectedBug::WaitOnRetiredAutoMerge,
            InvariantId::NoDeadProducerWait,
        ),
    ];
    for (case, (bug, invariant)) in cases.iter().zip(expected) {
        assert_eq!(case.bug, bug);
        assert_eq!(case.expected_invariant, invariant);
    }
}

#[test]
fn every_injected_bug_is_caught_with_exact_expected_invariant() {
    for case in bug_cases() {
        let mut found = None;
        for seed in 1..=64u64 {
            let report = Simulation::run(&SimConfig {
                seed,
                max_steps: 500,
                faults: case.faults.clone(),
                bug_injection: Some(case.bug),
            });
            if let Some(violation) = report.violation {
                found = Some((seed, violation, report.trace.len()));
                break;
            }
        }
        let (seed, violation, trace_len) = found
            .unwrap_or_else(|| panic!("bug {:?} was never caught across seeds 1..=64", case.bug));
        assert_eq!(
            violation.invariant,
            case.expected_invariant,
            "bug {:?} at seed {seed} raised {:?} (step {}) but required {:?}: {}",
            case.bug,
            violation.invariant,
            violation.step,
            case.expected_invariant,
            violation.detail
        );
        assert!(
            trace_len > 0,
            "expected a non-empty trace for {:?}",
            case.bug
        );
    }
}

#[test]
fn shrink_helper_minimizes_every_bug_counterexample() {
    for case in bug_cases() {
        // Find a reproducing seed with the same search the CLI uses.
        let mut failing_seed = None;
        for seed in 1..=32u64 {
            let report = Simulation::run(&SimConfig {
                seed,
                max_steps: 500,
                faults: case.faults.clone(),
                bug_injection: Some(case.bug),
            });
            if let Some(violation) = report.violation
                && violation.invariant == case.expected_invariant
            {
                failing_seed = Some(seed);
                break;
            }
        }
        let seed = failing_seed.unwrap_or_else(|| panic!("no failing seed for {:?}", case.bug));

        let config = SimConfig {
            seed,
            max_steps: 500,
            faults: case.faults.clone(),
            bug_injection: Some(case.bug),
        };
        let shrunk = shrink_to_minimal_steps(&config)
            .unwrap_or_else(|| panic!("shrink returned None for failing {:?}", case.bug));

        assert_eq!(
            shrunk.report.violation.as_ref().map(|v| v.invariant),
            Some(case.expected_invariant),
            "shrunk run for {:?} lost the mapping",
            case.bug
        );
        assert!(shrunk.config.max_steps >= 1);
        assert_eq!(
            shrunk.report.trace.len(),
            shrunk.config.max_steps,
            "minimal run trace length must equal the step bound for {:?}",
            case.bug
        );

        // The bound one smaller must be clean: the threshold is the first
        // violation step plus one.
        if shrunk.config.max_steps > 1 {
            let mut shorter = shrunk.config.clone();
            shorter.max_steps -= 1;
            let report = Simulation::run(&shorter);
            assert!(
                report.violation.is_none(),
                "max_steps={} still fails for {:?}; minimal bound was {}",
                shorter.max_steps,
                case.bug,
                shrunk.config.max_steps
            );
        }

        // The shrunk run is itself deterministic.
        let replay = Simulation::run(&shrunk.config);
        assert_eq!(
            replay, shrunk.report,
            "shrunk replay differs for {:?}",
            case.bug
        );
    }
}

#[test]
fn shrink_returns_none_for_clean_config() {
    assert!(shrink_to_minimal_steps(&clean_config(7, 120)).is_none());
}

#[test]
fn identical_configs_produce_byte_identical_json_reports() {
    let clean = clean_config(42, 120);
    let r1 = Simulation::run(&clean);
    let r2 = Simulation::run(&clean);
    assert_eq!(r1, r2);
    let j1 = serde_json::to_string(&r1).expect("serialize report");
    let j2 = serde_json::to_string(&r2).expect("serialize report");
    assert_eq!(j1, j2, "clean replay JSON must be byte-identical");

    let buggy = SimConfig {
        seed: 7,
        max_steps: 80,
        faults: FaultConfig::default(),
        bug_injection: Some(InjectedBug::WaitOnRetiredAutoMerge),
    };
    let b1 = Simulation::run(&buggy);
    let b2 = Simulation::run(&buggy);
    assert_eq!(b1, b2);
    let bj1 = serde_json::to_string(&b1).expect("serialize bug report");
    let bj2 = serde_json::to_string(&b2).expect("serialize bug report");
    assert_eq!(bj1, bj2, "bug replay JSON must be byte-identical");
    assert!(b1.violation.is_some(), "seed 7 wait bug should fail fast");
}

#[test]
fn report_json_roundtrip_preserves_violation_and_trace() {
    let config = SimConfig {
        seed: 11,
        max_steps: 200,
        faults: FaultConfig {
            failed_command_pct: 100,
            ..FaultConfig::default()
        },
        bug_injection: Some(InjectedBug::CountFailedStopAsDone),
    };
    let report = Simulation::run(&config);
    assert!(report.violation.is_some(), "expected the stop bug to fire");
    let json = serde_json::to_string(&report).expect("serialize");
    let parsed: spawn_sim::SimReport = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(parsed, report);
}

#[test]
fn large_wall_clock_skew_does_not_perturb_clean_verdict() {
    for skew in [0_i64, 5_000, -5_000, 1_000_000, -1_000_000] {
        let config = SimConfig {
            seed: 99,
            max_steps: 200,
            faults: FaultConfig {
                max_clock_skew_ms: skew,
                ..FaultConfig::default()
            },
            bug_injection: None,
        };
        let report = Simulation::run(&config);
        assert!(
            report.violation.is_none(),
            "skew {skew} caused {:?} at step {}: {}",
            report.violation.as_ref().map(|v| v.invariant),
            report.violation.as_ref().map_or(0, |v| v.step),
            report
                .violation
                .as_ref()
                .map_or_else(String::new, |v| v.detail.clone())
        );
    }
}

#[test]
fn cli_json_clean_sweep_smoke() {
    let exe = env!("CARGO_BIN_EXE_spawn-sim");
    let output = Command::new(exe)
        .args(["--seeds", "2", "--steps", "50", "--json"])
        .output()
        .expect("run spawn-sim binary");
    assert!(
        output.status.success(),
        "cli json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout is pretty JSON");
    assert_eq!(value["passed"], true);
    assert_eq!(value["seeds_completed"], 2);
    assert_eq!(value["seeds_requested"], 2);
}

#[test]
fn cli_help_lists_shrink_and_bug_verification() {
    let exe = env!("CARGO_BIN_EXE_spawn-sim");
    let output = Command::new(exe)
        .arg("--help")
        .output()
        .expect("run spawn-sim --help");
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("--verify-bug-detection"));
    assert!(help.contains("--shrink"));
}

#[test]
fn cli_unknown_argument_exits_2() {
    let exe = env!("CARGO_BIN_EXE_spawn-sim");
    let output = Command::new(exe)
        .args(["--bogus"])
        .output()
        .expect("run spawn-sim");
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn cli_seed_range_overflow_exits_2_with_diagnostic() {
    let exe = env!("CARGO_BIN_EXE_spawn-sim");
    // start_seed = u64::MAX and seeds = 2 would compute end = MAX + 1,
    // which must be a clean usage error (exit 2) before any sweep runs,
    // rather than silently wrapping to a duplicate u64::MAX seed.
    let output = Command::new(exe)
        .args([
            "--start-seed",
            "18446744073709551615",
            "--seeds",
            "2",
            "--steps",
            "1",
        ])
        .output()
        .expect("run spawn-sim binary");
    assert_eq!(
        output.status.code(),
        Some(2),
        "overflow seed range must exit 2; stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("spawn-sim: seed range overflows u64"),
        "expected overflow diagnostic on stderr, got: {stderr}"
    );
    // The error is a usage failure: no summary is printed to stdout.
    assert!(
        output.stdout.is_empty(),
        "overflow must fail before producing a summary, got stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn cli_single_max_seed_is_valid_range() {
    let exe = env!("CARGO_BIN_EXE_spawn-sim");
    // seeds=1 with start=u64::MAX computes end=start (no overflow) and the
    // single-seed smoke run completes successfully at --steps 1.
    let output = Command::new(exe)
        .args([
            "--start-seed",
            "18446744073709551615",
            "--seeds",
            "1",
            "--steps",
            "1",
            "--json",
        ])
        .output()
        .expect("run spawn-sim binary");
    assert!(
        output.status.success(),
        "single u64::MAX seed should be valid: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout is pretty JSON");
    assert_eq!(value["passed"], true);
    assert_eq!(value["seeds_completed"], 1);
    assert_eq!(
        value["start_seed"].as_u64(),
        Some(18_446_744_073_709_551_615u64)
    );
}
