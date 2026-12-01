#![allow(missing_docs)]

use spawn_sim::{FaultConfig, InjectedBug, InvariantId, SimConfig, Simulation};

#[test]
fn chaos_simulation_200_seeds_zero_invariant_violations() {
    let mut total_landings = 0usize;
    let mut total_stop_retries = 0usize;
    let mut total_crash_recoveries = 0usize;

    for seed in 1..=200u64 {
        let report = Simulation::run(&SimConfig {
            seed,
            max_steps: 300,
            faults: FaultConfig::default(),
            bug_injection: None,
        });
        assert!(
            report.violation.is_none(),
            "seed {seed} violated {:?} at step {}: {:?}",
            report.violation.as_ref().map(|v| v.invariant),
            report.violation.as_ref().map_or(0, |v| v.step),
            report.violation
        );
        total_landings += report.landings_completed;
        total_stop_retries += report.stop_retries;
        total_crash_recoveries += report.crash_recoveries;
    }

    assert!(
        total_landings > 0,
        "expected real landings across 200 seeds"
    );
    assert!(
        total_stop_retries > 0,
        "expected failed stop retries across 200 seeds"
    );
    assert!(
        total_crash_recoveries > 0,
        "expected CAS crash recoveries across 200 seeds"
    );
}

#[test]
fn simulator_catches_every_section_14_invariant_bug() {
    let cases = [
        (
            InjectedBug::CountFailedStopAsDone,
            InvariantId::IntentIsNotOutcome,
            FaultConfig {
                failed_command_pct: 100,
                ..FaultConfig::default()
            },
        ),
        (
            InjectedBug::GateWithoutCheckpointSeq,
            InvariantId::LatestStateIsNotEvidence,
            FaultConfig {
                pre_checkpoint_report_pct: 100,
                ..FaultConfig::default()
            },
        ),
        (
            InjectedBug::TreatMissingObservationAsIdle,
            InvariantId::AbsenceIsNotState,
            FaultConfig::default(),
        ),
        (
            InjectedBug::SkipCasMainCheck,
            InvariantId::NoCrossLoopOrderingAssumption,
            FaultConfig {
                pre_checkpoint_report_pct: 0,
                concurrent_owner_push_pct: 90,
                ..FaultConfig::default()
            },
        ),
        (
            InjectedBug::DropLandedRecovery,
            InvariantId::NoCrossLoopOrderingAssumption,
            FaultConfig {
                pre_checkpoint_report_pct: 0,
                crash_after_cas_pct: 100,
                concurrent_owner_push_pct: 0,
                ..FaultConfig::default()
            },
        ),
        (
            InjectedBug::WaitOnRetiredAutoMerge,
            InvariantId::NoDeadProducerWait,
            FaultConfig::default(),
        ),
    ];

    for (bug, expected_inv, faults) in cases {
        let mut found = None;
        for seed in 1..=25u64 {
            let report = Simulation::run(&SimConfig {
                seed,
                max_steps: 400,
                faults: faults.clone(),
                bug_injection: Some(bug),
            });
            if let Some(v) = report.violation {
                found = Some((v, report.trace));
                break;
            }
        }
        let (violation, trace) = found.unwrap_or_else(|| panic!("bug {bug:?} was never caught"));
        assert_eq!(
            violation.invariant, expected_inv,
            "bug {bug:?} triggered wrong invariant: {violation:?}"
        );
        assert!(
            !trace.is_empty(),
            "expected non-empty counterexample trace for {bug:?}"
        );
    }
}
