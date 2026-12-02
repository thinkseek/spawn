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
    ///
    /// The bytes are read raw and decoded as UTF-8 explicitly: a malformed
    /// UTF-8 fixture is a candidate dataset fault
    /// ([`EvalError::InvalidDataset`], exit `1`) rather than an
    /// [`EvalError::Io`] (`InvalidData` from `read_to_string`) which the CLI
    /// would map to a harness fault (exit `2`).
    pub fn load(path: &Path) -> Result<Self, EvalError> {
        let bytes = fs::read(path)?;
        let content = String::from_utf8(bytes).map_err(|err| {
            EvalError::InvalidDataset(format!("golden dataset is not valid UTF-8: {err}"))
        })?;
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{EvalError, GoldenDataset};

    /// Process-wide sequence so parallel test threads never share a scratch
    /// file name.
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Write `bytes` to a unique scratch file under the system temp dir, run
    /// `check` against its path, and remove the file even if `check` panics.
    fn with_temp_bytes(bytes: &[u8], check: impl FnOnce(&Path)) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path: PathBuf = std::env::temp_dir().join(format!(
            "spawn-eval-r5-p2-1-{}-{nanos}-{seq}.json",
            std::process::id()
        ));
        fs::write(&path, bytes).expect("write scratch dataset file");
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(&path)));
        let _ = fs::remove_file(&path);
        outcome.expect("scratch dataset test closure panicked");
    }

    /// R5 P2-1: a dataset containing invalid UTF-8 (`[0xff, 0xfe]`) must
    /// report [`EvalError::InvalidDataset`] (a candidate fixture fault mapped
    /// to CLI exit `1`), never [`EvalError::Io`] (a harness fault -> exit
    /// `2`).
    #[test]
    fn r5_p2_1_invalid_utf8_dataset_is_invalid_dataset() {
        with_temp_bytes(&[0xff, 0xfe], |path| {
            let error = GoldenDataset::load(path)
                .expect_err("invalid UTF-8 bytes must fail dataset loading");
            match error {
                EvalError::InvalidDataset(message) => {
                    assert!(
                        message.contains("not valid UTF-8"),
                        "error must explain the UTF-8 decoding failure, got: {message}"
                    );
                }
                other => panic!("expected EvalError::InvalidDataset, got {other:?}"),
            }
        });
    }

    /// A genuinely missing dataset path stays an [`EvalError::Io`] so the CLI
    /// keeps mapping launch/I/O faults to exit `2`.
    #[test]
    fn r5_p2_1_missing_dataset_remains_io_error() {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let missing = std::env::temp_dir().join(format!(
            "spawn-eval-r5-p2-1-missing-{}-{seq}.json",
            std::process::id()
        ));
        let error = GoldenDataset::load(&missing).expect_err("a missing file must fail to load");
        assert!(
            matches!(error, EvalError::Io(_)),
            "missing dataset must remain EvalError::Io, got {error:?}"
        );
    }
}
