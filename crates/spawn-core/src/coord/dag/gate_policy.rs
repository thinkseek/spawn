//! Admission of one gate's evidence.
//!
//! [`evaluate_gate_evidence`] reads the verdict a [`GateEvidence`] already
//! carries and returns a closed [`GateVerdict`]: passed, with the diagnostic
//! digest, or rejected, with that digest and a reason. It holds nothing, reads
//! nothing and writes nothing. The counts that decide a pass stay inside
//! `GateEvidence::passed`; this module only copies the digest and keeps the
//! reason non-empty.

use serde::{Deserialize, Serialize};

use super::super::digest::Sha256;
use super::types::GateEvidence;

/// What a gate's evidence admits.
///
/// Two states, nothing else: the gate passed, or it was rejected. Both carry
/// the digest of the diagnostic the gate printed, and a rejection also carries
/// why. There is no separate pass flag, so a passed verdict cannot also hold a
/// failure reason and a rejected one cannot omit one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
pub enum GateVerdict {
    /// The gate's own counts say it passed.
    Passed {
        /// Digest of the diagnostic the gate printed.
        diagnostic_digest: Sha256,
    },
    /// The gate's own counts say it failed.
    Rejected {
        /// Digest of the diagnostic the gate printed.
        diagnostic_digest: Sha256,
        /// Why it failed. Never empty: a gate that gave no reason gets a
        /// fixed diagnostic sentence instead.
        reason: String,
    },
}

/// Admit `evidence`: [`GateVerdict::Passed`] when its own counts pass, and
/// [`GateVerdict::Rejected`] otherwise.
///
/// The digest is the one `evidence` already carries. The reason is the one it
/// stated, unless that is absent or only whitespace, in which case the
/// rejection says the gate gave no diagnostic reason.
pub fn evaluate_gate_evidence(evidence: &GateEvidence) -> GateVerdict {
    let diagnostic_digest = *evidence.diagnostic_digest();
    if evidence.passed() {
        return GateVerdict::Passed { diagnostic_digest };
    }
    GateVerdict::Rejected {
        diagnostic_digest,
        reason: rejection_reason(evidence.reason()),
    }
}

/// The reason a rejection carries: `stated` when it says something, otherwise
/// a fixed sentence so a rejection is never blank.
fn rejection_reason(stated: Option<&str>) -> String {
    match stated.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => text.to_string(),
        None => "gate gave no diagnostic reason".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::GateEvidence;
    use super::{GateVerdict, evaluate_gate_evidence};
    use crate::coord::digest::Sha256;

    fn digest(label: &[u8]) -> Sha256 {
        Sha256::of(label)
    }

    fn assert_passed(evidence: &GateEvidence, label: &[u8]) {
        let verdict = evaluate_gate_evidence(evidence);
        let GateVerdict::Passed { diagnostic_digest } = verdict else {
            panic!("expected a pass, got {verdict:?}");
        };
        assert_eq!(diagnostic_digest, digest(label));
    }

    fn assert_rejected(evidence: &GateEvidence, label: &[u8], reason: &str) {
        let verdict = evaluate_gate_evidence(evidence);
        let GateVerdict::Rejected {
            diagnostic_digest,
            reason: got,
        } = verdict
        else {
            panic!("expected a rejection, got {verdict:?}");
        };
        assert_eq!(diagnostic_digest, digest(label));
        assert_eq!(got, reason);
    }

    #[test]
    fn fmt_clippy_test_passes_when_clean_and_nonempty() {
        assert_passed(
            &GateEvidence::FmtClippyTest {
                clippy_warnings: 0,
                tests_passed: 1,
                tests_failed: 0,
                diagnostic_digest: digest(b"fmt"),
                reason: None,
            },
            b"fmt",
        );
    }

    #[test]
    fn fmt_clippy_test_rejects_a_warning() {
        assert_rejected(
            &GateEvidence::FmtClippyTest {
                clippy_warnings: 1,
                tests_passed: 1,
                tests_failed: 0,
                diagnostic_digest: digest(b"fmt"),
                reason: Some("clippy warned".to_string()),
            },
            b"fmt",
            "clippy warned",
        );
    }

    #[test]
    fn fmt_clippy_test_rejects_a_failure_with_no_reason() {
        assert_rejected(
            &GateEvidence::FmtClippyTest {
                clippy_warnings: 0,
                tests_passed: 1,
                tests_failed: 2,
                diagnostic_digest: digest(b"fmt"),
                reason: None,
            },
            b"fmt",
            "gate gave no diagnostic reason",
        );
    }

    #[test]
    fn fmt_clippy_test_rejects_an_empty_run_with_blank_reason() {
        assert_rejected(
            &GateEvidence::FmtClippyTest {
                clippy_warnings: 0,
                tests_passed: 0,
                tests_failed: 0,
                diagnostic_digest: digest(b"fmt"),
                reason: Some("   ".to_string()),
            },
            b"fmt",
            "gate gave no diagnostic reason",
        );
    }

    #[test]
    fn boundary_guard_passes_with_zero_violations() {
        assert_passed(
            &GateEvidence::BoundaryGuard {
                violations: 0,
                diagnostic_digest: digest(b"boundary"),
                reason: None,
            },
            b"boundary",
        );
    }

    #[test]
    fn boundary_guard_rejects_violations() {
        assert_rejected(
            &GateEvidence::BoundaryGuard {
                violations: 3,
                diagnostic_digest: digest(b"boundary"),
                reason: Some("layer crossed".to_string()),
            },
            b"boundary",
            "layer crossed",
        );
    }

    #[test]
    fn blind_vector_suite_passes_when_every_vector_passes() {
        assert_passed(
            &GateEvidence::BlindVectorSuite {
                passed: 4,
                total: 4,
                diagnostic_digest: digest(b"vectors"),
                reason: None,
            },
            b"vectors",
        );
    }

    #[test]
    fn blind_vector_suite_rejects_an_empty_suite() {
        assert_rejected(
            &GateEvidence::BlindVectorSuite {
                passed: 0,
                total: 0,
                diagnostic_digest: digest(b"vectors"),
                reason: None,
            },
            b"vectors",
            "gate gave no diagnostic reason",
        );
    }

    #[test]
    fn blind_vector_suite_rejects_a_missed_vector() {
        assert_rejected(
            &GateEvidence::BlindVectorSuite {
                passed: 3,
                total: 4,
                diagnostic_digest: digest(b"vectors"),
                reason: Some("one vector missed".to_string()),
            },
            b"vectors",
            "one vector missed",
        );
    }
}
