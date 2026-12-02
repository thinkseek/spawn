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
    ///
    /// R7 P2-3: the ENTIRE outer fixture is first walked by the shared
    /// streaming duplicate-key probe (`crate::runner::check_no_duplicate_json_keys`)
    /// so repeated keys in unknown/ignored fields are rejected as
    /// [`EvalError::Json`] (the CLI maps this to exit `1`, a candidate
    /// verdict) instead of being silently collapsed by `serde_json`'s
    /// last-value-wins map. This covers a repeated unknown top-level key, a
    /// duplicate inside a nested unknown object, a duplicate within
    /// `cases[i]`, and a key written with `\uXXXX` escapes that collides with
    /// its literal spelling (keys are Unicode-decoded before comparison).
    /// Ordinary syntax errors from the same parse also surface as
    /// [`EvalError::Json`]. Only after the unique-key walk succeeds is the
    /// typed [`GoldenDataset`] deserialized and semantically validated.
    pub fn from_json_str(json: &str) -> Result<Self, EvalError> {
        crate::runner::check_no_duplicate_json_keys(json)?;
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
            // R11 P2-4: `expected.ambiguity` is tier-defining. Every Tier-2
            // (`jev`) case replays an ambiguous `rules()` verdict and must
            // pin the exact `Ambiguity` kind; every Tier-1 (`rules`) case
            // settles through the Certain arm, which observes `None`, so it
            // must not set an ambiguity expectation. `runner::check_expectations`
            // compares the field unconditionally (like `wait_reason`); this
            // validation closes the dataset-shape hole where an omitted
            // Tier-2 expectation silently skipped the ambiguity assertion.
            match case.tier {
                CaseTier::Jev if case.expected.ambiguity.is_none() => {
                    return Err(EvalError::InvalidDataset(format!(
                        "tier-2 case '{}' is missing expected.ambiguity",
                        case.id
                    )));
                }
                CaseTier::Rules if case.expected.ambiguity.is_some() => {
                    return Err(EvalError::InvalidDataset(format!(
                        "tier-1 rules case '{}' must not set expected.ambiguity",
                        case.id
                    )));
                }
                _ => {}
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

    /// R7 P2-3 (finding 1): a repeated UNKNOWN top-level key in the outer
    /// dataset fixture must be rejected as [`EvalError::Json`] (CLI exit 1),
    /// even though the typed `GoldenDataset` struct ignores unknown fields and
    /// `serde_json` would otherwise keep only the last value. The streaming
    /// probe names the duplicate-key violation and the decoded key.
    #[test]
    fn r7_p2_3_outer_duplicate_unknown_top_level_key_rejected() {
        let json = r#"{"version":1,"cases":[],"extra":1,"extra":2}"#;
        let error = GoldenDataset::from_json_str(json)
            .expect_err("a duplicate unknown top-level key must be rejected");
        match error {
            EvalError::Json(err) => {
                let message = err.to_string();
                assert!(
                    message.contains("duplicate JSON key"),
                    "error must name the duplicate-key violation, got: {message}"
                );
                assert!(
                    message.contains("extra"),
                    "error must name the duplicated key 'extra', got: {message}"
                );
            }
            other => panic!("expected EvalError::Json, got {other:?}"),
        }
    }

    /// R7 P2-3 (finding 2): duplicate keys inside a nested UNKNOWN object, a
    /// `\uXXXX`-escaped key colliding with its literal spelling, and a
    /// duplicate key inside `cases[i]` are all rejected at the outer-fixture
    /// layer as [`EvalError::Json`].
    #[test]
    fn r7_p2_3_outer_duplicate_nested_unknown_key_rejected() {
        // Duplicate key inside an unknown nested object `meta`.
        let nested_unknown = r#"{"version":1,"meta":{"note":"a","note":"b"}}"#;
        let error = GoldenDataset::from_json_str(nested_unknown)
            .expect_err("a duplicate key in a nested unknown object must be rejected");
        let message = match error {
            EvalError::Json(err) => err.to_string(),
            other => panic!("expected EvalError::Json for nested duplicate, got {other:?}"),
        };
        assert!(
            message.contains("duplicate JSON key"),
            "nested duplicate must report the violation, got: {message}"
        );
        assert!(
            message.contains("meta.note") && message.contains("note"),
            "nested duplicate must name path 'meta.note', got: {message}"
        );

        // `"extra"` decodes to `"extra"` (`r` == 'r'); the literal
        // `"extra"` key repeats the same decoded key.
        let escaped_collision = "{\"version\":1,\"ext\\u0072a\":1,\"extra\":2}";
        let error = GoldenDataset::from_json_str(escaped_collision)
            .expect_err("an escaped/literal duplicate key collision must be rejected");
        let message = match error {
            EvalError::Json(err) => err.to_string(),
            other => panic!("expected EvalError::Json for escaped collision, got {other:?}"),
        };
        assert!(
            message.contains("duplicate JSON key"),
            "escaped collision must report the violation, got: {message}"
        );
        assert!(
            message.contains("extra"),
            "the escaped key must decode to 'extra', got: {message}"
        );

        // A repeated key inside a real `cases[i]` object is covered too.
        let case_duplicate = r#"{"version":1,"cases":[{"id":"a","id":"b"}]}"#;
        let error = GoldenDataset::from_json_str(case_duplicate)
            .expect_err("a duplicate key inside cases[i] must be rejected");
        let message = match error {
            EvalError::Json(err) => err.to_string(),
            other => panic!("expected EvalError::Json for a cases duplicate, got {other:?}"),
        };
        assert!(
            message.contains("duplicate JSON key"),
            "cases duplicate must report the violation, got: {message}"
        );
        assert!(
            message.contains("cases[0].id") && message.contains("id"),
            "cases duplicate must name path 'cases[0].id', got: {message}"
        );
    }

    /// R7 P2-3 (positive control): a SINGLE unique unknown top-level field is
    /// still ignored by the typed deserializer and the dataset parses. The
    /// production curated fixture `evals/observer/golden_cases.json` also
    /// passes the new outer unique-key walk unchanged.
    #[test]
    fn r7_p2_3_valid_dataset_with_single_unknown_field_still_parses() {
        let golden_path = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evals/observer/golden_cases.json"
        ));
        let raw = fs::read_to_string(&golden_path).expect("read the real golden fixture");
        let mut value: serde_json::Value =
            serde_json::from_str(&raw).expect("the real golden fixture is valid JSON");
        value
            .as_object_mut()
            .expect("the golden root is a JSON object")
            .insert(
                "r7_p2_3_unknown_top_level".to_string(),
                serde_json::json!(1),
            );
        let with_unknown = serde_json::to_string(&value).expect("re-serialize the mutated fixture");
        let dataset = GoldenDataset::from_json_str(&with_unknown)
            .expect("a single unique unknown field must not break dataset parsing");
        assert_eq!(dataset.version, 1);
        assert!(!dataset.cases.is_empty());

        // The unmodified production fixture must still load through the new
        // outer duplicate-key enforcement (it has unique keys at every level).
        let real = GoldenDataset::load(&golden_path).expect("the real golden dataset loads");
        assert_eq!(real.cases.len(), dataset.cases.len());
    }

    /// R11 P2-4 (dataset side): a Tier-2 (`jev`) case that omits
    /// `expected.ambiguity` must be rejected at validation as
    /// [`EvalError::InvalidDataset`] (CLI exit 1, a candidate fixture fault),
    /// even though it carries a `jev_reply` and every other required field.
    #[test]
    fn r11_p2_4_tier2_missing_expected_ambiguity_rejected() {
        let json = r#"{
          "version": 1,
          "cases": [
            {
              "id": "r11_p2_4_jev_missing_ambiguity",
              "description": "Tier-2 case with no expected.ambiguity",
              "tier": "jev",
              "input": { "execution_active": true, "open_tools": 0 },
              "jev_reply": "{}",
              "expected": { "state": "WORKING", "needs_you": false }
            }
          ]
        }"#;
        let error = GoldenDataset::from_json_str(json)
            .expect_err("a Tier-2 case without expected.ambiguity must be rejected");
        match error {
            EvalError::InvalidDataset(message) => {
                assert!(
                    message.contains("tier-2 case 'r11_p2_4_jev_missing_ambiguity'"),
                    "error must name the tier-2 case id, got: {message}"
                );
                assert!(
                    message.contains("missing expected.ambiguity"),
                    "error must explain the missing ambiguity expectation, got: {message}"
                );
            }
            other => panic!("expected EvalError::InvalidDataset, got {other:?}"),
        }

        // An explicit JSON null is the same as omitted (`Option` + default).
        let explicit_null = json.replace(
            "\"expected\": { \"state\": \"WORKING\", \"needs_you\": false }",
            "\"expected\": { \"state\": \"WORKING\", \"ambiguity\": null, \"needs_you\": false }",
        );
        let error = GoldenDataset::from_json_str(&explicit_null)
            .expect_err("an explicit null expected.ambiguity on a Tier-2 case must be rejected");
        assert!(
            matches!(error, EvalError::InvalidDataset(ref message) if message.contains("missing expected.ambiguity")),
            "explicit null ambiguity must hit the same invariant, got {error:?}"
        );
    }

    /// R11 P2-4 (dataset side): a Tier-1 (`rules`) case that sets
    /// `expected.ambiguity` must be rejected, because the deterministic Rules
    /// arm always observes `None` ambiguity. A Rules case that omits the
    /// field (or sets it to null) still parses.
    #[test]
    fn r11_p2_4_tier1_rules_setting_expected_ambiguity_rejected() {
        let json = r#"{
          "version": 1,
          "cases": [
            {
              "id": "r11_p2_4_rules_with_ambiguity",
              "description": "Tier-1 rules case wrongly carrying an ambiguity expectation",
              "tier": "rules",
              "input": {
                "execution_active": true,
                "open_tools": 1,
                "permission_pending": true
              },
              "expected": {
                "state": "BLOCKED",
                "ambiguity": "turn_stopped_idle",
                "wait_reason": "WAITING_FOR_USER_PERMISSION",
                "needs_you": true,
                "attention_reason": "permission"
              }
            }
          ]
        }"#;
        let error = GoldenDataset::from_json_str(json)
            .expect_err("a Tier-1 rules case with expected.ambiguity must be rejected");
        match error {
            EvalError::InvalidDataset(message) => {
                assert!(
                    message.contains("tier-1 rules case 'r11_p2_4_rules_with_ambiguity'"),
                    "error must name the tier-1 case id, got: {message}"
                );
                assert!(
                    message.contains("must not set expected.ambiguity"),
                    "error must explain the tier mismatch, got: {message}"
                );
            }
            other => panic!("expected EvalError::InvalidDataset, got {other:?}"),
        }

        // Positive control: the same Rules case without the ambiguity field
        // is a valid dataset (the production fixture's 14 Rules cases rely
        // on exactly this shape).
        let valid_rules = r#"{
          "version": 1,
          "cases": [
            {
              "id": "r11_p2_4_rules_without_ambiguity",
              "description": "Tier-1 rules case with no ambiguity expectation",
              "tier": "rules",
              "input": {
                "execution_active": true,
                "open_tools": 1,
                "permission_pending": true
              },
              "expected": {
                "state": "BLOCKED",
                "wait_reason": "WAITING_FOR_USER_PERMISSION",
                "needs_you": true,
                "attention_reason": "permission"
              }
            }
          ]
        }"#;
        let dataset = GoldenDataset::from_json_str(valid_rules)
            .expect("a Tier-1 rules case omitting expected.ambiguity must parse");
        assert_eq!(dataset.cases.len(), 1);
        assert_eq!(dataset.cases[0].expected.ambiguity, None);

        // Positive control for the Tier-2 side: a Jev case pinning a valid
        // ambiguity kind passes validation.
        let valid_jev = r#"{
          "version": 1,
          "cases": [
            {
              "id": "r11_p2_4_jev_with_ambiguity",
              "description": "Tier-2 case pinning its ambiguity",
              "tier": "jev",
              "input": { "execution_active": true, "open_tools": 0 },
              "jev_reply": "{}",
              "expected": { "state": "WORKING", "ambiguity": "quiet_live", "needs_you": false }
            }
          ]
        }"#;
        let dataset = GoldenDataset::from_json_str(valid_jev)
            .expect("a Tier-2 case with expected.ambiguity must parse");
        assert_eq!(
            dataset.cases[0].expected.ambiguity,
            Some(spawn_core::observation::Ambiguity::QuietLive)
        );
    }
}
