//! Golden evaluation dataset types and JSON loader.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use spawn_core::observation::{Ambiguity, SemanticState, WaitReason};
use spawn_core::observe::JudgeInput;
use thiserror::Error;

/// Errors returned while loading or validating an evaluation dataset.
#[derive(Debug, Error)]
pub enum EvalError {
    /// Reading the dataset file failed.
    #[error("failed to read golden dataset: {0}")]
    Io(#[from] std::io::Error),
    /// Parsing the dataset JSON failed.
    #[error("failed to parse golden dataset JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The dataset schema version is unsupported or invalid.
    #[error("invalid golden dataset: {0}")]
    InvalidDataset(String),
}

/// Classification tier exercised by a golden case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseTier {
    /// Tier 1: deterministic `rules(&input)` settles the state directly.
    Rules,
    /// Tier 2: `rules(&input)` marks the case ambiguous and Jev reply replay decides.
    Jev,
}

/// Expected Observer outcome for one golden case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedVerdict {
    /// Expected final semantic state after rules/narrowing/perpetual folding.
    pub state: SemanticState,
    /// Expected ambiguity when `tier == CaseTier::Jev` (`None` for deterministic rules).
    #[serde(default)]
    pub ambiguity: Option<Ambiguity>,
    /// Expected structured wait reason when produced.
    #[serde(default)]
    pub wait_reason: Option<WaitReason>,
    /// Whether the observation should raise attention / `needs_you`.
    pub needs_you: bool,
    /// Expected single-word attention reason when `needs_you` is true.
    #[serde(default)]
    pub attention_reason: Option<String>,
}

/// One curated offline replay scenario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoldenCase {
    /// Stable identifier for regression reporting.
    pub id: String,
    /// Human explanation of what invariant or edge case this scenario tests.
    pub description: String,
    /// Whether deterministic rules or Tier-2 Jev replay applies.
    pub tier: CaseTier,
    /// Snapshot facts passed to `rules()` and `spawn_jev::build_request()`.
    pub input: JudgeInput,
    /// Raw System One JSON response body for Tier-2 replay cases.
    #[serde(default)]
    pub jev_reply: Option<String>,
    /// Optional assistant reply tail checked for trailing `HUMAN:` overrides.
    #[serde(default)]
    pub human_reply: Option<String>,
    /// Ground-truth expectation.
    pub expected: ExpectedVerdict,
}

/// Versioned collection of golden Observer/Jev replay cases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoldenDataset {
    /// Schema version (must be `1`).
    pub version: u32,
    /// Ordered list of golden cases.
    pub cases: Vec<GoldenCase>,
}

impl GoldenDataset {
    /// Parse and validate a golden dataset from JSON text.
    pub fn from_json_str(json: &str) -> Result<Self, EvalError> {
        let dataset: Self = serde_json::from_str(json)?;
        dataset.validate()?;
        Ok(dataset)
    }

    /// Load and validate a golden dataset from disk.
    pub fn load(path: &Path) -> Result<Self, EvalError> {
        let content = fs::read_to_string(path)?;
        Self::from_json_str(&content)
    }

    fn validate(&self) -> Result<(), EvalError> {
        if self.version != 1 {
            return Err(EvalError::InvalidDataset(format!(
                "unsupported dataset version {}",
                self.version
            )));
        }
        if self.cases.is_empty() {
            return Err(EvalError::InvalidDataset(
                "dataset contains no cases".to_string(),
            ));
        }
        for case in &self.cases {
            if case.id.trim().is_empty() {
                return Err(EvalError::InvalidDataset(
                    "case id must not be empty".to_string(),
                ));
            }
            if case.tier == CaseTier::Jev && case.jev_reply.is_none() {
                return Err(EvalError::InvalidDataset(format!(
                    "tier-2 case '{}' is missing jev_reply",
                    case.id
                )));
            }
        }
        Ok(())
    }
}
