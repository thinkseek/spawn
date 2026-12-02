//! Deterministic counterexample shrinking.
//!
//! A failing seed run is reproduced with progressively smaller `max_steps`
//! bounds. Because every [`Simulation::run`] fresh-seeds its PRNG and the
//! per-step RNG stream does not depend on the step bound, the prefix of a
//! shorter run is byte-identical to the same prefix of the longer run. The
//! smallest bound that still raises the same [`crate::invariants::InvariantId`]
//! is therefore the minimal deterministic counterexample (the violation step
//! plus one).

use crate::invariants::InvariantId;
use crate::runner::{SimConfig, SimReport, Simulation};

/// A shrunk counterexample: the smallest step bound that still reproduces the
/// same invariant failure for the same seed, faults, and bug injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShrunkCounterexample {
    /// Minimal configuration (`max_steps` reduced to the reproducing bound).
    pub config: SimConfig,
    /// Report from the minimal run.
    pub report: SimReport,
    /// Number of simulation runs probed during the binary search.
    pub probes: usize,
}

/// Run `config`; if it violates an invariant, binary-search the smallest
/// `max_steps` in `1..=config.max_steps` that still yields a violation of the
/// same [`InvariantId`]. Returns `None` for a clean (passing) configuration.
#[must_use]
pub fn shrink_to_minimal_steps(config: &SimConfig) -> Option<ShrunkCounterexample> {
    let first = Simulation::run(config);
    let target = first.violation.as_ref()?.invariant;

    let mut low = 1usize;
    let mut high = config.max_steps.max(1);
    let mut probes = 1;

    // Predicate P(m): a run bounded to m steps raises the target invariant.
    // P(config.max_steps) is true by construction; P is monotone because the
    // first violation in the full run sits at a fixed step k and every shorter
    // prefix is identical.
    while low < high {
        let mid = low + (high - low) / 2;
        let mut candidate = config.clone();
        candidate.max_steps = mid;
        let report = Simulation::run(&candidate);
        probes += 1;
        if report
            .violation
            .as_ref()
            .is_some_and(|violation| violation.invariant == target)
        {
            high = mid;
        } else {
            low = mid + 1;
        }
    }

    let mut minimal = config.clone();
    minimal.max_steps = low;
    let report = Simulation::run(&minimal);
    probes += 1;
    Some(ShrunkCounterexample {
        config: minimal,
        report,
        probes,
    })
}

/// Find a seed in `1..=seed_count` (with the given `max_steps`) that triggers
/// `expected`, returning the seed and the run report. Convenience for tests
/// and the CLI shrink path.
#[must_use]
pub fn find_failing_seed(
    base: &SimConfig,
    seed_count: u64,
    expected: InvariantId,
) -> Option<(u64, SimReport)> {
    for offset in 0..seed_count {
        let seed = base.seed.saturating_add(offset);
        let mut config = base.clone();
        config.seed = seed;
        let report = Simulation::run(&config);
        if report
            .violation
            .as_ref()
            .is_some_and(|violation| violation.invariant == expected)
        {
            return Some((seed, report));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{InjectedBug, bug_cases};

    #[test]
    fn shrink_reduces_wait_bug_to_minimal_prefix() {
        let case = bug_cases()
            .into_iter()
            .find(|c| c.bug == InjectedBug::WaitOnRetiredAutoMerge)
            .expect("wait case");
        let config = SimConfig {
            seed: 1,
            max_steps: 64,
            faults: case.faults.clone(),
            bug_injection: Some(case.bug),
        };
        let shrunk = shrink_to_minimal_steps(&config).expect("seed 1 must fail");
        assert_eq!(
            shrunk.report.violation.as_ref().map(|v| v.invariant),
            Some(case.expected_invariant)
        );
        assert_eq!(
            shrunk.report.steps_executed, shrunk.config.max_steps,
            "violation must occur on the last executed step of the minimal bound"
        );
        if shrunk.config.max_steps > 1 {
            let mut shorter = shrunk.config.clone();
            shorter.max_steps -= 1;
            let report = Simulation::run(&shorter);
            assert!(
                report.violation.is_none(),
                "bound {} should be the minimal reproducing prefix",
                shorter.max_steps
            );
        }
    }
}
