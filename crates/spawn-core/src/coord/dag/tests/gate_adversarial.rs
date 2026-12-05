//! Adversarial admission of [`GateEvidence`].
//!
//! Each gate kind has one passing shape. A counter that breaks that shape
//! rejects, and a stated reason never rescues it. A missing or blank reason
//! is replaced by a fixed diagnostic sentence, so a rejection is never empty.
//! Both closed sums refuse a field they do not name and round-trip otherwise.

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::coord::Sha256;
use crate::coord::dag::{GateEvidence, GateVerdict, evaluate_gate_evidence};

/// The sentence a rejection carries when the gate stated nothing.
const NO_REASON: &str = "gate gave no diagnostic reason";

fn digest(byte: u8) -> Sha256 {
    Sha256::of(&[byte])
}

fn fmt_gate(
    clippy_warnings: u32,
    tests_passed: u32,
    tests_failed: u32,
    byte: u8,
    reason: Option<&str>,
) -> GateEvidence {
    GateEvidence::FmtClippyTest {
        clippy_warnings,
        tests_passed,
        tests_failed,
        diagnostic_digest: digest(byte),
        reason: reason.map(str::to_string),
    }
}

fn boundary_gate(violations: u32, byte: u8, reason: Option<&str>) -> GateEvidence {
    GateEvidence::BoundaryGuard {
        violations,
        diagnostic_digest: digest(byte),
        reason: reason.map(str::to_string),
    }
}

fn vector_gate(passed: u32, total: u32, byte: u8, reason: Option<&str>) -> GateEvidence {
    GateEvidence::BlindVectorSuite {
        passed,
        total,
        diagnostic_digest: digest(byte),
        reason: reason.map(str::to_string),
    }
}

fn assert_passed(evidence: &GateEvidence, byte: u8) {
    match evaluate_gate_evidence(evidence) {
        GateVerdict::Passed { diagnostic_digest } => {
            assert_eq!(diagnostic_digest, digest(byte));
            assert_eq!(diagnostic_digest, *evidence.diagnostic_digest());
        }
        GateVerdict::Rejected { reason, .. } => {
            panic!("evidence that must pass was refused: {reason}");
        }
    }
}

fn assert_rejected(evidence: &GateEvidence, byte: u8, reason: &str) {
    match evaluate_gate_evidence(evidence) {
        GateVerdict::Rejected {
            diagnostic_digest,
            reason: got,
        } => {
            assert_eq!(diagnostic_digest, digest(byte));
            assert_eq!(diagnostic_digest, *evidence.diagnostic_digest());
            assert_eq!(got, reason);
            assert!(!got.trim().is_empty());
        }
        GateVerdict::Passed { .. } => panic!("evidence that must fail was admitted: {evidence:?}"),
    }
}

/// `value` re-parsed as `T`, which must fail.
fn refuses<T: DeserializeOwned>(value: &Value) {
    let text = serde_json::to_string(value).expect("re-serialize");
    assert!(
        serde_json::from_str::<T>(&text).is_err(),
        "{text} was accepted"
    );
}

/// `value` round-trips as `T`, then refuses one field it does not name.
fn round_trips_and_refuses_unknown<T>(value: &T)
where
    T: serde::Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let encoded = serde_json::to_value(value).expect("serialize");
    let back: T = serde_json::from_value(encoded.clone()).expect("round trip");
    assert_eq!(&back, value);
    let mut extra = encoded;
    extra
        .as_object_mut()
        .expect("a document")
        .insert("unexpected".to_string(), json!(true));
    refuses::<T>(&extra);
}

#[test]
fn fmt_clippy_test_passes_only_when_clean_and_nonempty() {
    assert_passed(&fmt_gate(0, 1, 0, 1, None), 1);
    assert_passed(&fmt_gate(0, 40, 0, 2, Some("ignored on a pass")), 2);
    assert_passed(&fmt_gate(0, u32::MAX, 0, 3, None), 3);
}

#[test]
fn fmt_clippy_test_rejects_any_clippy_warning() {
    for warnings in [1, 2, u32::MAX] {
        assert_rejected(&fmt_gate(warnings, 12, 0, 4, None), 4, NO_REASON);
        assert_rejected(
            &fmt_gate(warnings, 12, 0, 5, Some("clippy warned")),
            5,
            "clippy warned",
        );
    }
}

#[test]
fn fmt_clippy_test_rejects_any_failed_test() {
    for failed in [1, 7, u32::MAX] {
        assert_rejected(&fmt_gate(0, 40, failed, 6, None), 6, NO_REASON);
        assert_rejected(
            &fmt_gate(0, 40, failed, 7, Some("two tests failed")),
            7,
            "two tests failed",
        );
    }
}

#[test]
fn fmt_clippy_test_rejects_zero_passing_tests() {
    // Clean counters are not a pass: a run that passed nothing is empty.
    assert_rejected(&fmt_gate(0, 0, 0, 8, None), 8, NO_REASON);
    assert_rejected(
        &fmt_gate(0, 0, 0, 9, Some("suite produced no tests")),
        9,
        "suite produced no tests",
    );
}

#[test]
fn fmt_clippy_test_one_failing_counter_spoils_the_others() {
    assert_rejected(&fmt_gate(1, 0, 1, 10, None), 10, NO_REASON);
    assert_rejected(
        &fmt_gate(1, u32::MAX, 0, 11, Some("warnings remain")),
        11,
        "warnings remain",
    );
    assert_rejected(&fmt_gate(0, 0, u32::MAX, 12, None), 12, NO_REASON);
}

#[test]
fn boundary_guard_passes_with_zero_violations() {
    assert_passed(&boundary_gate(0, 13, None), 13);
    assert_passed(&boundary_gate(0, 14, Some("clean")), 14);
}

#[test]
fn boundary_guard_rejects_any_violation() {
    for violations in [1, 3, u32::MAX] {
        assert_rejected(&boundary_gate(violations, 15, None), 15, NO_REASON);
        assert_rejected(
            &boundary_gate(violations, 16, Some("layer crossed")),
            16,
            "layer crossed",
        );
    }
}

#[test]
fn blind_vector_suite_passes_when_every_vector_of_a_nonempty_run_passes() {
    assert_passed(&vector_gate(1, 1, 17, None), 17);
    assert_passed(&vector_gate(8, 8, 18, None), 18);
    assert_passed(&vector_gate(u32::MAX, u32::MAX, 19, Some("all passed")), 19);
}

#[test]
fn blind_vector_suite_rejects_a_short_run_an_empty_one_and_an_overcount() {
    assert_rejected(&vector_gate(2, 5, 20, None), 20, NO_REASON);
    assert_rejected(
        &vector_gate(3, 4, 21, Some("one vector missed")),
        21,
        "one vector missed",
    );
    assert_rejected(&vector_gate(0, 0, 22, None), 22, NO_REASON);
    assert_rejected(
        &vector_gate(0, 0, 23, Some("no vectors ran")),
        23,
        "no vectors ran",
    );
    // More passes than vectors is not a pass: the counts must be equal.
    assert_rejected(&vector_gate(4, 3, 24, None), 24, NO_REASON);
    assert_rejected(&vector_gate(1, 0, 25, None), 25, NO_REASON);
}

#[test]
fn a_missing_or_blank_reason_falls_back_to_the_diagnostic_sentence() {
    let blanks = ["", " ", "   ", "\t", "\n", " \t\n "];
    for blank in blanks {
        assert_rejected(&fmt_gate(1, 1, 0, 26, Some(blank)), 26, NO_REASON);
        assert_rejected(&boundary_gate(2, 27, Some(blank)), 27, NO_REASON);
        assert_rejected(&vector_gate(0, 1, 28, Some(blank)), 28, NO_REASON);
    }
    assert_rejected(&fmt_gate(0, 1, 1, 29, None), 29, NO_REASON);
    assert_rejected(&boundary_gate(1, 30, None), 30, NO_REASON);
    assert_rejected(&vector_gate(0, 0, 31, None), 31, NO_REASON);
}

#[test]
fn a_stated_reason_is_trimmed_and_never_rescues_a_failure() {
    assert_rejected(
        &fmt_gate(3, 1, 0, 32, Some("  clippy left three  ")),
        32,
        "clippy left three",
    );
    assert_rejected(
        &boundary_gate(1, 33, Some("\tlayer crossed\n")),
        33,
        "layer crossed",
    );
    assert_rejected(
        &vector_gate(1, 2, 34, Some("  one short  ")),
        34,
        "one short",
    );
    // The same text on a passing gate changes nothing: the counts decide.
    assert_passed(&fmt_gate(0, 1, 0, 35, Some("  clippy left three  ")), 35);
}

#[test]
fn gate_evidence_round_trips_and_refuses_an_unknown_field() {
    let cases = [
        fmt_gate(0, 1, 0, 36, None),
        fmt_gate(2, 4, 1, 37, Some("clippy warned")),
        boundary_gate(0, 38, None),
        boundary_gate(3, 39, Some("layer crossed")),
        vector_gate(4, 4, 40, None),
        vector_gate(3, 4, 41, Some("one vector missed")),
    ];
    for evidence in &cases {
        round_trips_and_refuses_unknown(evidence);
        let encoded = serde_json::to_value(evidence).expect("serialize");
        let kind = encoded["kind"].as_str().expect("a tag");
        let mut swapped = encoded.clone();
        swapped["kind"] = json!("not_a_gate");
        refuses::<GateEvidence>(&swapped);
        let foreign = match kind {
            "fmt_clippy_test" => "violations",
            "boundary_guard" => "clippy_warnings",
            "blind_vector_suite" => "tests_failed",
            other => panic!("unknown gate kind {other}"),
        };
        let mut extra_variant = encoded;
        extra_variant
            .as_object_mut()
            .expect("a document")
            .insert(foreign.to_string(), json!(1));
        refuses::<GateEvidence>(&extra_variant);
    }
}

#[test]
fn gate_verdict_round_trips_and_refuses_an_unknown_field() {
    let passed = GateVerdict::Passed {
        diagnostic_digest: digest(42),
    };
    let rejected = GateVerdict::Rejected {
        diagnostic_digest: digest(43),
        reason: "layer crossed".to_string(),
    };
    round_trips_and_refuses_unknown(&passed);
    round_trips_and_refuses_unknown(&rejected);

    let mut passed_json = serde_json::to_value(passed).expect("serialize");
    passed_json["reason"] = json!("a pass holds no reason");
    refuses::<GateVerdict>(&passed_json);

    let mut rejected_json = serde_json::to_value(rejected).expect("serialize");
    let object = rejected_json.as_object_mut().expect("a document");
    object.remove("reason");
    refuses::<GateVerdict>(&rejected_json);
    rejected_json["verdict"] = json!("not_a_verdict");
    refuses::<GateVerdict>(&rejected_json);
}

#[test]
fn a_rejection_keeps_the_digest_of_the_gate_that_failed() {
    let first = fmt_gate(1, 9, 0, 44, Some("first"));
    let second = boundary_gate(1, 45, None);
    assert_rejected(&first, 44, "first");
    assert_rejected(&second, 45, NO_REASON);
    assert_ne!(first.diagnostic_digest(), second.diagnostic_digest());
    assert!(!first.passed());
    assert!(!second.passed());
    assert!(fmt_gate(0, 9, 0, 46, None).passed());
    assert!(boundary_gate(0, 47, None).passed());
    assert!(vector_gate(2, 2, 48, None).passed());
}
