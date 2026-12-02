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
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EvalThresholds {
    /// Minimum required semantic-state accuracy in `[0.0, 1.0]`.
    pub min_accuracy: f64,
    /// Minimum required `needs_you` precision in `[0.0, 1.0]`.
    pub min_needs_you_precision: f64,
    /// Minimum required `needs_you` recall in `[0.0, 1.0]`.
    pub min_needs_you_recall: f64,
    /// Maximum tolerated `spawn-jev` wire-contract failures.
    pub max_contract_failures: usize,
}

impl Default for EvalThresholds {
    fn default() -> Self {
        Self {
            min_accuracy: 1.0,
            min_needs_you_precision: 1.0,
            min_needs_you_recall: 1.0,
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
    /// Per-case outcomes in dataset order.
    pub outcomes: Vec<CaseOutcome>,
}

impl EvalReport {
    /// Check whether this report satisfies every threshold in `thresholds`.
    pub fn meets_thresholds(&self, thresholds: &EvalThresholds) -> bool {
        self.accuracy >= thresholds.min_accuracy
            && self.needs_you.precision() >= thresholds.min_needs_you_precision
            && self.needs_you.recall() >= thresholds.min_needs_you_recall
            && self.contract.failures.len() <= thresholds.max_contract_failures
            && self.passed_cases == self.total_cases
    }

    /// Format a compact human-readable report including the 5x5 confusion matrix.
    pub fn render_summary(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "spawn-eval: {}/{} passed | accuracy={:.1}% | needs_you P={:.1}% R={:.1}% F1={:.1}% | contract={}/{} ok",
            self.passed_cases,
            self.total_cases,
            self.accuracy * 100.0,
            self.needs_you.precision() * 100.0,
            self.needs_you.recall() * 100.0,
            self.needs_you.f1() * 100.0,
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
