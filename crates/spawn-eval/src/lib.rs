//! Offline golden replay evaluation harness for Spawn's Observer and Jev judge.
//!
//! `spawn-eval` replays curated session snapshots through [`spawn_core::observe`]
//! and [`spawn_jev`] without network access, measuring state accuracy, 5x5
//! confusion matrices, `needs_you` attention precision/recall, and Jev prompt
//! wire-contract conformance.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod dataset;
pub mod metrics;
pub mod runner;

pub use dataset::{CaseTier, EvalError, ExpectedVerdict, GoldenCase, GoldenDataset};
pub use metrics::{
    BinaryMetrics, CaseOutcome, CaseStatus, ConfusionMatrix, ContractSummary, EvalReport,
    EvalThresholds,
};
pub use runner::{evaluate_case, evaluate_dataset, evaluate_dataset_path};
