//! Evaluation metrics, confusion matrix, and summary rendering.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use spawn_core::observation::{Ambiguity, SemanticState, WaitReason};

/// Pass/fail status of one case evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseStatus {
    /// All state, attention, wait reason, and Jev contract assertions succeeded.
    Passed,
    /// One or more assertions failed (see `errors`).
    Failed,
}

/// Evaluation result for a single golden case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseOutcome {
    /// Case identifier.
    pub id: String,
    /// Expected semantic state.
    pub expected_state: SemanticState,
    /// Predicted semantic state.
    pub predicted_state: SemanticState,
    /// Expected ambiguity (`None` for deterministic rules).
    pub expected_ambiguity: Option<Ambiguity>,
    /// Observed ambiguity (`None` when rules settled the state).
    pub observed_ambiguity: Option<Ambiguity>,
    /// Predicted wait reason, when applicable.
    pub observed_wait_reason: Option<WaitReason>,
    /// Expected `needs_you` attention flag.
    pub expected_needs_you: bool,
    /// Predicted `needs_you` attention flag.
    pub predicted_needs_you: bool,
    /// Predicted attention reason (`None` when calm).
    pub observed_attention_reason: Option<String>,
    /// Whether `spawn-jev` wire contract validation succeeded for this case.
    pub contract_ok: bool,
    /// Contract or expectation mismatch messages for this case.
    pub errors: Vec<String>,
    /// Wire-contract and Tier-2 shape failure messages for this case.
    ///
    /// This is the budgeted subset of [`CaseOutcome::errors`]: request/reply
    /// wire-contract violations and the Tier-2 verdict-shape mismatch
    /// (`(CaseTier::Jev, RulesVerdict::Certain)`). Expectation mismatches
    /// (state, ambiguity, wait reason, `needs_you`, attention reason) are
    /// recorded only in [`CaseOutcome::errors`] and never consume
    /// [`EvalThresholds::max_contract_failures`]. `#[serde(default)]` keeps
    /// older JSON reports deserializable.
    #[serde(default)]
    pub contract_errors: Vec<String>,
    /// Count of non-state structural mismatches observed on this case:
    /// ambiguity, wait reason, the `needs_you` attention flag, attention
    /// reason, and deterministic/tier verdict-shape mismatches.
    ///
    /// Semantic-state classification errors are deliberately excluded: they
    /// are measured by the confusion-matrix accuracy metric instead.
    pub structural_failures: usize,
    /// Overall pass/fail outcome.
    pub status: CaseStatus,
}

impl CaseOutcome {
    /// Whether every assertion for this case passed.
    pub fn is_passed(&self) -> bool {
        self.status == CaseStatus::Passed
    }
}

/// 5x5 confusion matrix ordered by [`SemanticState::ALL`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfusionMatrix {
    /// Counts indexed by `[expected_idx][predicted_idx]`.
    pub counts: [[usize; 5]; 5],
}

impl ConfusionMatrix {
    /// Record one `(expected, predicted)` pair.
    pub fn record(&mut self, expected: SemanticState, predicted: SemanticState) {
        let row = state_index(expected);
        let col = state_index(predicted);
        self.counts[row][col] += 1;
    }

    /// Cell count for `(expected, predicted)`.
    pub fn count(&self, expected: SemanticState, predicted: SemanticState) -> usize {
        self.counts[state_index(expected)][state_index(predicted)]
    }

    /// Total predictions recorded in the matrix.
    pub fn total(&self) -> usize {
        self.counts.iter().flat_map(|row| row.iter()).copied().sum()
    }

    /// Fraction of predictions matching expected state.
    pub fn accuracy(&self) -> f64 {
        let total = self.total();
        if total == 0 {
            return 1.0;
        }
        let correct: usize = (0..5).map(|idx| self.counts[idx][idx]).sum();
        u32::try_from(correct).map_or(0.0, f64::from) / u32::try_from(total).map_or(1.0, f64::from)
    }

    /// Render the 5x5 confusion matrix as a fixed-width ASCII table.
    pub fn format_table(&self) -> String {
        let labels = ["WORK", "WAIT", "BLCK", "DONE", "UNKN"];
        let mut out = String::from("exp\\pred    WORK  WAIT  BLCK  DONE  UNKN\n");
        for (row_idx, state) in SemanticState::ALL.iter().enumerate() {
            let _ = write!(out, "{:<10}", state.key());
            for col_idx in 0..5 {
                let _ = write!(out, "{:>6}", self.counts[row_idx][col_idx]);
            }
            out.push('\n');
        }
        let _ = labels;
        out
    }
}

/// Precision/recall metrics for the binary `needs_you` attention flag.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryMetrics {
    /// True positives (`expected = true`, `predicted = true`).
    pub tp: usize,
    /// False positives (`expected = false`, `predicted = true`).
    pub fp: usize,
    /// True negatives (`expected = false`, `predicted = false`).
    pub tn: usize,
    /// False negatives (`expected = true`, `predicted = false`).
    pub fn_count: usize,
}

impl BinaryMetrics {
    /// Record one boolean expectation/prediction pair.
    pub fn record(&mut self, expected: bool, predicted: bool) {
        match (expected, predicted) {
            (true, true) => self.tp += 1,
            (false, true) => self.fp += 1,
            (false, false) => self.tn += 1,
            (true, false) => self.fn_count += 1,
        }
    }

    /// Precision: `tp / (tp + fp)`, or `1.0` when no positives were predicted.
    pub fn precision(&self) -> f64 {
        let denom = self.tp + self.fp;
        if denom == 0 {
            1.0
        } else {
            to_ratio(self.tp, denom)
        }
    }

    /// Recall: `tp / (tp + fn)`, or `1.0` when no positives exist.
    pub fn recall(&self) -> f64 {
        let denom = self.tp + self.fn_count;
        if denom == 0 {
            1.0
        } else {
            to_ratio(self.tp, denom)
        }
    }

    /// Harmonic mean of precision and recall.
    pub fn f1(&self) -> f64 {
        let p = self.precision();
        let r = self.recall();
        if p + r == 0.0 {
            0.0
        } else {
            2.0 * p * r / (p + r)
        }
    }
}

/// Wire contract validation counts across all Tier-2 cases.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractSummary {
    /// Number of cases subjected to Jev request/response contract checks.
    pub total: usize,
    /// Number that passed every wire check.
    pub passed: usize,
    /// Failure descriptions for any contract violations.
    pub failures: Vec<String>,
}

/// Pass/fail thresholds enforced by regression gates.
///
/// The four aggregate metric thresholds are evaluated independently: a run
/// may pass `--min-accuracy 0.90` with one state mismatch as long as accuracy
/// and the `needs_you` precision/recall/F1 floors hold. Structural
/// expectation mismatches ([`EvalReport::structural_failures`]) are an
/// unconditional hard gate: any positive count fails
/// [`EvalReport::meets_thresholds`] no matter how low the `--min-*` floors
/// are. Wire-contract failures stay a hard gate via
/// [`Self::max_contract_failures`] (default `0`; the CLI never exposes a
/// budget, so the shipped gate requires zero).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EvalThresholds {
    /// Minimum required semantic-state accuracy in `[0.0, 1.0]`.
    pub min_accuracy: f64,
    /// Minimum required `needs_you` precision in `[0.0, 1.0]`.
    pub min_precision: f64,
    /// Minimum required `needs_you` recall in `[0.0, 1.0]`.
    pub min_recall: f64,
    /// Minimum required `needs_you` F1 in `[0.0, 1.0]`.
    pub min_f1: f64,
    /// Maximum tolerated `spawn-jev` wire-contract failures.
    pub max_contract_failures: usize,
}

impl Default for EvalThresholds {
    /// Strict defaults: every aggregate metric must be perfect and no
    /// contract failure is tolerated. The scenario gate passes only
    /// `--min-accuracy 1.0` explicitly, so the P/R/F1 floors stay `1.0`.
    fn default() -> Self {
        Self {
            min_accuracy: 1.0,
            min_precision: 1.0,
            min_recall: 1.0,
            min_f1: 1.0,
            max_contract_failures: 0,
        }
    }
}

/// Aggregate evaluation report across a [`super::GoldenDataset`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalReport {
    /// Total cases evaluated.
    pub total_cases: usize,
    /// Cases whose expected state, ambiguity, `needs_you`, and contract checks all passed.
    pub passed_cases: usize,
    /// Semantic-state classification accuracy.
    pub accuracy: f64,
    /// 5x5 confusion matrix across [`SemanticState::ALL`].
    pub confusion: ConfusionMatrix,
    /// Precision/recall breakdown for `needs_you`.
    pub needs_you: BinaryMetrics,
    /// Jev prompt/response wire contract check results.
    pub contract: ContractSummary,
    /// Total number of non-state structural expectation mismatches across
    /// all cases (ambiguity, wait reason, the `needs_you` attention flag,
    /// attention reason, and tier/verdict-shape mismatches).
    ///
    /// This count is independent of the four aggregate classification
    /// metrics and is always a hard gate in
    /// [`EvalReport::meets_thresholds`]: a perfect accuracy/P/R/F1 run with
    /// one drifted wait reason still fails the CLI.
    pub structural_failures: usize,
    /// Per-case outcomes in dataset order.
    pub outcomes: Vec<CaseOutcome>,
}

impl EvalReport {
    /// Check whether this report satisfies every threshold in `thresholds`.
    ///
    /// Each metric floor is an independent conjunct: one state mismatch no
    /// longer vetoes the whole run when the caller set a lower accuracy
    /// floor. Two structural gates can never be relaxed by the `--min-*`
    /// flags: [`Self::structural_failures`] must be zero unconditionally, and
    /// the wire-contract failure count must stay within
    /// [`EvalThresholds::max_contract_failures`] (zero for the CLI defaults).
    pub fn meets_thresholds(&self, thresholds: &EvalThresholds) -> bool {
        self.accuracy >= thresholds.min_accuracy
            && self.needs_you.precision() >= thresholds.min_precision
            && self.needs_you.recall() >= thresholds.min_recall
            && self.needs_you.f1() >= thresholds.min_f1
            && self.structural_failures == 0
            && self.contract.failures.len() <= thresholds.max_contract_failures
    }

    /// Format a compact human-readable report including the 5x5 confusion matrix.
    pub fn render_summary(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "spawn-eval: {}/{} passed | accuracy={:.1}% | needs_you P={:.1}% R={:.1}% F1={:.1}% | structural_failures={} | contract={}/{} ok",
            self.passed_cases,
            self.total_cases,
            self.accuracy * 100.0,
            self.needs_you.precision() * 100.0,
            self.needs_you.recall() * 100.0,
            self.needs_you.f1() * 100.0,
            self.structural_failures,
            self.contract.passed,
            self.contract.total,
        );
        out.push('\n');
        out.push_str(&self.confusion.format_table());
        for outcome in self.outcomes.iter().filter(|item| !item.is_passed()) {
            let _ = writeln!(
                out,
                "FAIL {}: expected {:?} (needs_you={}), got {:?} (needs_you={}): {}",
                outcome.id,
                outcome.expected_state,
                outcome.expected_needs_you,
                outcome.predicted_state,
                outcome.predicted_needs_you,
                outcome.errors.join("; ")
            );
        }
        out
    }
}

fn state_index(state: SemanticState) -> usize {
    SemanticState::ALL
        .iter()
        .position(|candidate| *candidate == state)
        .unwrap_or(4)
}

fn to_ratio(numerator: usize, denominator: usize) -> f64 {
    let num = u32::try_from(numerator).unwrap_or(u32::MAX);
    let den = u32::try_from(denominator).unwrap_or(u32::MAX).max(1);
    f64::from(num) / f64::from(den)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic 35-case run with exactly one state mismatch: 34 diagonal
    /// records plus one `expected=WORKING, predicted=WAITING` cell. The
    /// `needs_you` metrics are empty, whose zero-denominator convention is
    /// P=R=F1=1.0, and there are no contract failures.
    fn report_with_one_state_mismatch() -> EvalReport {
        let mut confusion = ConfusionMatrix::default();
        for _ in 0..7 {
            confusion.record(SemanticState::Working, SemanticState::Working);
        }
        for _ in 0..7 {
            confusion.record(SemanticState::Waiting, SemanticState::Waiting);
        }
        for _ in 0..7 {
            confusion.record(SemanticState::Blocked, SemanticState::Blocked);
        }
        for _ in 0..7 {
            confusion.record(SemanticState::Completed, SemanticState::Completed);
        }
        for _ in 0..6 {
            confusion.record(SemanticState::Unknown, SemanticState::Unknown);
        }
        confusion.record(SemanticState::Working, SemanticState::Waiting);
        assert_eq!(confusion.total(), 35);
        assert!((confusion.accuracy() - 34.0 / 35.0).abs() < 1e-12);
        EvalReport {
            total_cases: 35,
            passed_cases: 34,
            accuracy: confusion.accuracy(),
            confusion,
            needs_you: BinaryMetrics::default(),
            contract: ContractSummary::default(),
            structural_failures: 0,
            outcomes: Vec::new(),
        }
    }

    /// P2-3: the mandated synthetic 34/35 run passes `--min-accuracy 0.90`
    /// (34/35 ≈ 0.971 ≥ 0.90) but fails the default `--min-accuracy 1.0`.
    #[test]
    fn p2_3_synthetic_34_of_35_passes_accuracy_0_90_and_fails_1_0() {
        let report = report_with_one_state_mismatch();

        let lenient = EvalThresholds {
            min_accuracy: 0.90,
            ..EvalThresholds::default()
        };
        assert!(
            report.meets_thresholds(&lenient),
            "34/35 = {:.4} must clear min_accuracy 0.90 with perfect other metrics",
            report.accuracy
        );

        let strict = EvalThresholds::default();
        assert!(
            !report.meets_thresholds(&strict),
            "34/35 must not clear min_accuracy 1.0"
        );
    }

    /// P2-3: precision, recall and F1 floors are independent conjuncts and
    /// each can reject a run on its own aggregate metric.
    #[test]
    fn p2_3_precision_recall_f1_thresholds_are_independent() {
        let mut confusion = ConfusionMatrix::default();
        for state in SemanticState::ALL {
            confusion.record(state, state);
        }
        // tp=1, fp=1, fn=1, tn=1 -> P=R=F1=0.5 exactly (binary fraction).
        let mut needs_you = BinaryMetrics::default();
        needs_you.record(true, true);
        needs_you.record(false, true);
        needs_you.record(true, false);
        needs_you.record(false, false);
        // Exact binary fractions for these counts; compare with an epsilon so
        // the strict float-comparison lint stays quiet.
        assert!((needs_you.precision() - 0.5).abs() < f64::EPSILON);
        assert!((needs_you.recall() - 0.5).abs() < f64::EPSILON);
        assert!((needs_you.f1() - 0.5).abs() < f64::EPSILON);

        let report = EvalReport {
            total_cases: 5,
            passed_cases: 5,
            accuracy: confusion.accuracy(),
            confusion,
            needs_you,
            contract: ContractSummary::default(),
            structural_failures: 0,
            outcomes: Vec::new(),
        };

        let at_half = EvalThresholds {
            min_accuracy: 1.0,
            min_precision: 0.5,
            min_recall: 0.5,
            min_f1: 0.5,
            max_contract_failures: 0,
        };
        assert!(report.meets_thresholds(&at_half));

        let f1_too_high = EvalThresholds {
            min_f1: 0.51,
            ..at_half
        };
        assert!(!report.meets_thresholds(&f1_too_high));

        let precision_too_high = EvalThresholds {
            min_precision: 0.51,
            ..at_half
        };
        assert!(!report.meets_thresholds(&precision_too_high));

        let recall_too_high = EvalThresholds {
            min_recall: 0.51,
            ..at_half
        };
        assert!(!report.meets_thresholds(&recall_too_high));

        // A lower accuracy floor does not rescue a failing precision floor.
        let low_accuracy_but_precision_gate = EvalThresholds {
            min_accuracy: 0.0,
            min_precision: 0.51,
            ..at_half
        };
        assert!(!report.meets_thresholds(&low_accuracy_but_precision_gate));
    }

    /// P2-3: non-metric wire-contract failures stay a hard gate even when all
    /// four aggregate metrics are perfect; the budget is configurable.
    #[test]
    fn p2_3_contract_failures_remain_a_hard_structural_gate() {
        let mut confusion = ConfusionMatrix::default();
        for state in SemanticState::ALL {
            confusion.record(state, state);
        }
        let report = EvalReport {
            total_cases: 5,
            passed_cases: 4,
            accuracy: 1.0,
            confusion,
            needs_you: BinaryMetrics::default(),
            contract: ContractSummary {
                total: 5,
                passed: 4,
                failures: vec!["tier2_x: criteria order mismatch".to_string()],
            },
            structural_failures: 0,
            outcomes: Vec::new(),
        };

        assert!(!report.meets_thresholds(&EvalThresholds::default()));
        let one_allowed = EvalThresholds {
            max_contract_failures: 1,
            ..EvalThresholds::default()
        };
        assert!(report.meets_thresholds(&one_allowed));
    }

    /// R2 P2-1: a positive `structural_failures` count is an unconditional
    /// hard gate even when all four aggregate metrics are exactly `1.0` and
    /// there are no contract failures; relaxing every `--min-*` floor to
    /// zero cannot rescue it.
    #[test]
    fn r2_structural_failures_are_unconditional_hard_gate() {
        let mut confusion = ConfusionMatrix::default();
        for state in SemanticState::ALL {
            confusion.record(state, state);
        }
        let mut needs_you = BinaryMetrics::default();
        needs_you.record(true, true);

        let report = EvalReport {
            total_cases: 5,
            passed_cases: 4,
            accuracy: 1.0,
            confusion,
            needs_you,
            contract: ContractSummary::default(),
            structural_failures: 1,
            outcomes: Vec::new(),
        };
        assert!((report.accuracy - 1.0).abs() < f64::EPSILON);
        assert!((report.needs_you.precision() - 1.0).abs() < f64::EPSILON);
        assert!((report.needs_you.recall() - 1.0).abs() < f64::EPSILON);
        assert!((report.needs_you.f1() - 1.0).abs() < f64::EPSILON);

        assert!(!report.meets_thresholds(&EvalThresholds::default()));
        let all_floors_zero = EvalThresholds {
            min_accuracy: 0.0,
            min_precision: 0.0,
            min_recall: 0.0,
            min_f1: 0.0,
            max_contract_failures: 0,
        };
        assert!(!report.meets_thresholds(&all_floors_zero));

        // With the structural count cleared, the perfect report passes the
        // strict defaults.
        let mut clean = report.clone();
        clean.structural_failures = 0;
        assert!(clean.meets_thresholds(&EvalThresholds::default()));
    }
}
