//! Regression tests for the handoff-schema false refusal.
//!
//! The Log redactor (`redact`) keeps its maximum-recall behavior, including the
//! `stray-key-row` heuristic on long mixed-case rows. Structured handoff/contract
//! gates use `redact_record`, which spares long *pure-alphabetic* word-like
//! identifiers (Swift/companion test method names) while still catching encoded
//! rows that carry digits or base64 punctuation and every high-precision token
//! shape.

use spawn_core::redact::{redact, redact_record, redact_record_traced, redact_traced};

/// A 65-character pure-alphabetic camelCase selector from the Objective-45
/// handoff that was refused as "credential-shaped text".
const COMPANION_PREFIX: &str = "companionApplyLiveProgressSupportsBothPrefixesAndUpdatesTurnPhase";
/// A 71-character selector from the same document.
const COMPANION_STREAM: &str =
    "companionTurnStreamPhaseStreamingDeltaConfirmationAndInterruptLifecycle";
/// The long identifier pinned by the historical Log-policy matrix.
const MATRIX_IDENTIFIER: &str = "handleTerminalScreenDeltaRedactionForSplitPrivateKeyBodyRows";

#[test]
fn log_policy_still_flags_long_word_like_rows() {
    // The aggressive log policy is intentionally unchanged: the pinned matrix
    // identifier and the incident selectors are both treated as stray key rows.
    for name in [MATRIX_IDENTIFIER, COMPANION_PREFIX, COMPANION_STREAM] {
        let (out, hits) = redact_traced(name);
        assert_ne!(out, name, "Log policy must redact {name}");
        assert!(
            hits.iter().any(|hit| hit.rule == "stray-key-row"),
            "expected stray-key-row for {name}, got {hits:?}"
        );
    }
    assert_ne!(redact(MATRIX_IDENTIFIER), MATRIX_IDENTIFIER);
}

#[test]
fn record_policy_spares_pure_alphabetic_selector_names() {
    for name in [COMPANION_PREFIX, COMPANION_STREAM, MATRIX_IDENTIFIER] {
        let (out, hits) = redact_record_traced(name);
        assert_eq!(out, name, "Record policy must spare {name}");
        assert!(hits.is_empty(), "unexpected hits for {name}: {hits:?}");
        assert_eq!(redact_record(name), name);
    }
}

#[test]
fn record_policy_still_catches_encoded_stray_rows_with_digits() {
    // Same shape as a selector but carrying a digit: an encoded key fragment,
    // not a word. Must still be refused under the structured policy.
    let encoded = format!("{COMPANION_PREFIX}7");
    assert!(encoded.len() >= 60);
    let (out, hits) = redact_record_traced(&encoded);
    assert_ne!(out, encoded);
    assert!(
        hits.iter().any(|hit| hit.rule == "stray-key-row"),
        "expected stray-key-row for digit-bearing row, got {hits:?}"
    );

    // Base64 punctuation is another signal the Record policy keeps.
    let punctuated = "aB3xK9mQ2wE8rT5yU1iO7pA0sD4fG6hJ9lZ2xC5vB8nM1qW4eR7tY0uI9+o/";
    assert!(punctuated.len() >= 60);
    let (out, hits) = redact_record_traced(punctuated);
    assert_ne!(out, punctuated);
    assert!(
        hits.iter().any(|hit| hit.rule == "stray-key-row"),
        "expected stray-key-row for punctuation-bearing row, got {hits:?}"
    );
}

#[test]
fn benign_verification_hex_is_clean_under_both_policies() {
    for note in [
        "release.ll=26fae89176e8",
        "release.ll=26fae89176e8 matches the rebuilt binary",
        "ll=26fae89176e8",
    ] {
        assert_eq!(redact(note), note, "Log policy flagged benign note: {note}");
        assert_eq!(
            redact_record(note),
            note,
            "Record policy flagged benign note: {note}"
        );
    }
}

#[test]
fn incident_named_verification_strings_are_not_credentials() {
    // Every substring the Objective-45 handoff review suspected, traced against
    // both policies: none is a credential shape. The long companion selectors
    // above were the actual stray-key-row trigger; these shorter verification
    // notes must stay green as well.
    for note in [
        "release.ll=26fae89176e8",
        "TMPDIR=/tmp",
        "amap_key_is_used_for_request_but_never_in_result_or_wal",
        "amap_error_status_never_leaks_key",
        "test amap_key_is_used_for_request_but_never_in_result_or_wal passes",
        "amap_error_status_never_leaks_key never leaks the key",
        "spawn and spawn-gate are not on PATH",
        "Set TMPDIR=/tmp and run the iOS PaStore checks",
    ] {
        let (log_out, log_hits) = redact_traced(note);
        let (record_out, record_hits) = redact_record_traced(note);
        assert_eq!(log_out, note, "Log policy flagged {note}: {log_hits:?}");
        assert_eq!(
            record_out, note,
            "Record policy flagged {note}: {record_hits:?}"
        );
    }
}

#[test]
fn record_policy_attributes_each_genuine_token_rule() {
    let cases: &[(&str, &str)] = &[
        // Split the synthetic PAT so no raw github-pat literal occurs in
        // source; concat! reconstructs the exact fixture sentence.
        (
            concat!("rotate ghp_", "0123456789abcdefABCDEF0123 now"),
            "prefixed-key",
        ),
        ("export PGPASSWORD=hunter2 done", "secret-assignment"),
        (
            "curl -H 'Authorization: Bearer eyJhbGciOi.J9x-y_z' https://api",
            "bearer-token",
        ),
        ("postgres://u:secretpw@db:5432/app", "url-userinfo"),
        (
            r#"{"api_key": "0123456789abcdef0123456789abcdef"}"#,
            "json-secret-key",
        ),
        ("--password hunter2 backup", "credential-flag"),
    ];
    for (text, rule) in cases {
        let (out, hits) = redact_record_traced(text);
        assert_ne!(out, *text, "expected redaction for {text}");
        assert!(
            hits.iter().any(|hit| hit.rule == *rule),
            "expected rule {rule} for {text}; got {:?}",
            hits.iter().map(|h| h.rule).collect::<Vec<_>>()
        );
        // Traces never carry the redacted span out through the masked output.
        assert!(out.contains("[redacted]"));
    }
}
