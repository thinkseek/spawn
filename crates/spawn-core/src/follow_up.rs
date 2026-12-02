//! One-shot follow-up records for the Wake-on-Record roadmap
//! (issue #416, epic #426).
//!
//! A follow-up is a durable record that names a session and a future time:
//! it moves `waiting` -> `due` -> `told`, or closes early as `cancelled`.
//! This module is the conflict-free pure domain slice (`F1`): it models the
//! wire contract, validates and redacts a create request, classifies record
//! state from timestamps, and partitions the open index into due and future
//! items.
//!
//! Pure domain only: zero IO, zero clocks, zero `async` and no dependencies
//! beyond `std`, `serde`, `thiserror` and [`crate::redact::redact`]. The
//! caller supplies every instant (`now_ms`) and the current open count, so
//! every rule here is deterministic and testable.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::redact::redact;

/// Minimum allowed lead time for a follow-up: 60 seconds in milliseconds.
pub const MIN_DELAY_MS: i64 = 60_000;

/// Maximum allowed lead time for a follow-up: 90 days in milliseconds
/// (`90 * 24 * 60 * 60 * 1_000 = 7_776_000_000`).
pub const MAX_DELAY_MS: i64 = 90 * 24 * 60 * 60 * 1_000;

/// Maximum UTF-8 byte length of a follow-up note, both before and after
/// credential redaction.
pub const MAX_NOTE_BYTES: usize = 1_024;

/// Maximum UTF-8 byte length of a caller-chosen idempotency key.
pub const MAX_KEY_BYTES: usize = 240;

/// Maximum number of open (not yet told or cancelled) follow-ups per session.
pub const MAX_OPEN_PER_SESSION: usize = 32;

/// When a follow-up becomes due. The representation is externally tagged so
/// the wire shapes are exactly `{"in": <ms>}` (a delay from the evaluation
/// instant) and `{"at": <epoch-ms>}` (an absolute due time); a map carrying
/// both tags, neither tag, or an unknown tag fails deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum When {
    /// A delay in milliseconds measured from the caller's `now_ms`.
    #[serde(rename = "in")]
    In(i64),
    /// An absolute due time in epoch milliseconds.
    #[serde(rename = "at")]
    At(i64),
}

impl When {
    /// Resolve the variant to an absolute due time in epoch milliseconds.
    ///
    /// `In(delay)` accepts `delay` within [`MIN_DELAY_MS`..=`MAX_DELAY_MS`]
    /// and adds it to `now_ms` with saturating arithmetic, so a near-`i64::MAX`
    /// instant never wraps. `At(due)` derives the lead as
    /// `due_ms.saturating_sub(now_ms)` and applies the same bounds; the
    /// absolute `due_ms` itself is returned unchanged when accepted.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal::TooSoon`] when the lead is below [`MIN_DELAY_MS`]
    /// and [`Refusal::TooFar`] when it exceeds [`MAX_DELAY_MS`].
    pub fn resolve(&self, now_ms: i64) -> Result<i64, Refusal> {
        match *self {
            Self::In(delay_ms) => {
                if delay_ms < MIN_DELAY_MS {
                    return Err(Refusal::TooSoon);
                }
                if delay_ms > MAX_DELAY_MS {
                    return Err(Refusal::TooFar);
                }
                Ok(now_ms.saturating_add(delay_ms))
            }
            Self::At(due_ms) => {
                let delay = due_ms.saturating_sub(now_ms);
                if delay < MIN_DELAY_MS {
                    return Err(Refusal::TooSoon);
                }
                if delay > MAX_DELAY_MS {
                    return Err(Refusal::TooFar);
                }
                Ok(due_ms)
            }
        }
    }
}

/// Why a follow-up create request is refused before any record is written.
/// The set is closed: every rejection maps to exactly one of these variants
/// so the ledger and CLI can branch on a stable, copyable reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum Refusal {
    /// The requested lead time is shorter than [`MIN_DELAY_MS`] (60 seconds).
    #[error("follow-up is too soon: the lead time must be at least 60000 ms (60 seconds)")]
    TooSoon,
    /// The requested lead time is longer than [`MAX_DELAY_MS`] (90 days).
    #[error(
        "follow-up is too far in the future: the lead time may not exceed 7776000000 ms (90 days)"
    )]
    TooFar,
    /// The note is empty or contains only whitespace.
    #[error("follow-up note must not be empty")]
    EmptyNote,
    /// The note contains a line break (`\n` or `\r`); notes are single-line.
    #[error("follow-up note must be a single line without line breaks")]
    MultilineNote,
    /// The note contains a Unicode control character.
    #[error("follow-up note must not contain control characters")]
    NoteControlChar,
    /// The note exceeds [`MAX_NOTE_BYTES`] UTF-8 bytes, including after
    /// credential redaction.
    #[error("follow-up note exceeds the 1024-byte limit")]
    NoteTooLong,
    /// The idempotency key is empty.
    #[error("follow-up key must not be empty")]
    EmptyKey,
    /// The key contains a Unicode control character.
    #[error("follow-up key must not contain control characters")]
    KeyControlChar,
    /// The key exceeds [`MAX_KEY_BYTES`] UTF-8 bytes.
    #[error("follow-up key exceeds the 240-byte limit")]
    KeyTooLong,
    /// The session already has [`MAX_OPEN_PER_SESSION`] open follow-ups.
    #[error("session already has the maximum of 32 open follow-ups")]
    TooManyOpen,
}

/// The wire request to create one follow-up. Unknown fields are rejected so
/// the contract stays closed as later slices add fields deliberately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// When the follow-up becomes due: `{"in": <delay-ms>}` or
    /// `{"at": <due-epoch-ms>}`.
    pub when: When,
    /// The one-line human note; credentials are redacted before the validated
    /// form is returned.
    pub note: String,
    /// The caller-chosen idempotency key, unique within the session.
    pub key: String,
}

/// A [`Request`] that passed every structural bound and the redaction
/// fail-closed re-check, with the due time resolved to an absolute instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedRequest {
    /// The validated idempotency key, carried through unchanged.
    pub key: String,
    /// The resolved due time in epoch milliseconds.
    pub due_ms: i64,
    /// The note after [`redact`] and the post-redaction length/emptiness
    /// checks; safe to persist and display.
    pub note: String,
}

impl Request {
    /// Validate the request against the caller-supplied clock and open count.
    ///
    /// Checks run in contract order: the per-session open cap first, then key
    /// shape and bounds, then raw note shape and bounds, then redaction with
    /// a fail-closed re-check of the redacted note, and finally time
    /// resolution. The first failure is returned as its [`Refusal`].
    ///
    /// # Errors
    ///
    /// Returns the first [`Refusal`] the request violates; see [`Refusal`]
    /// for the complete closed set.
    pub fn validate(&self, now_ms: i64, open_count: usize) -> Result<ValidatedRequest, Refusal> {
        if open_count >= MAX_OPEN_PER_SESSION {
            return Err(Refusal::TooManyOpen);
        }
        if self.key.is_empty() {
            return Err(Refusal::EmptyKey);
        }
        if self.key.len() > MAX_KEY_BYTES {
            return Err(Refusal::KeyTooLong);
        }
        if self.key.chars().any(char::is_control) {
            return Err(Refusal::KeyControlChar);
        }
        if self.note.trim().is_empty() {
            return Err(Refusal::EmptyNote);
        }
        if self.note.contains(['\n', '\r']) {
            return Err(Refusal::MultilineNote);
        }
        if self.note.chars().any(char::is_control) {
            return Err(Refusal::NoteControlChar);
        }
        if self.note.len() > MAX_NOTE_BYTES {
            return Err(Refusal::NoteTooLong);
        }
        let note = redact(&self.note);
        // Redaction replaces credential spans with a fixed marker; a note
        // packed with many short credential shapes can still grow, so the
        // bounds are re-checked on the text that would actually be stored.
        if note.len() > MAX_NOTE_BYTES {
            return Err(Refusal::NoteTooLong);
        }
        if note.trim().is_empty() {
            return Err(Refusal::EmptyNote);
        }
        let due_ms = self.when.resolve(now_ms)?;
        Ok(ValidatedRequest {
            key: self.key.clone(),
            due_ms,
            note,
        })
    }
}

/// Lifecycle state of one follow-up record. The wire names are the
/// snake-case forms `waiting`, `due`, `told` and `cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The due time has not yet been reached.
    Waiting,
    /// The due time has been reached and the follow-up is still open.
    Due,
    /// The dispatcher has told the owner about this follow-up once.
    Told,
    /// The follow-up was cancelled before it was told.
    Cancelled,
}

impl State {
    /// All four states in canonical lifecycle order.
    pub const ALL: [Self; 4] = [Self::Waiting, Self::Due, Self::Told, Self::Cancelled];
}

/// Classify a follow-up from its timestamps and the evaluation instant.
///
/// Terminal markers win: a present `told_at_ms` means [`State::Told`],
/// otherwise a present `cancelled_at_ms` means [`State::Cancelled`]. For a
/// live record, `now_ms >= due_ms` is [`State::Due`] (the boundary instant
/// counts as due), otherwise [`State::Waiting`].
pub const fn state(
    due_ms: i64,
    told_at_ms: Option<i64>,
    cancelled_at_ms: Option<i64>,
    now_ms: i64,
) -> State {
    if told_at_ms.is_some() {
        State::Told
    } else if cancelled_at_ms.is_some() {
        State::Cancelled
    } else if now_ms >= due_ms {
        State::Due
    } else {
        State::Waiting
    }
}

/// One open follow-up row as the dispatcher reads it from the fold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFollowUp {
    /// The stable record id used in tags and ledger references.
    pub id: i64,
    /// The resolved due time in epoch milliseconds.
    pub due_ms: i64,
    /// The redacted, single-line note shown in digests and lists.
    pub note: String,
}

/// Return the open follow-ups that are due at or before `now_ms`
/// (`due_ms <= now_ms`), deterministically sorted by `(due_ms, id)`.
///
/// The returned references borrow the input slice; the caller owns the rows.
pub fn due(open: &[OpenFollowUp], now_ms: i64) -> Vec<&OpenFollowUp> {
    let mut due: Vec<&OpenFollowUp> = open.iter().filter(|item| item.due_ms <= now_ms).collect();
    due.sort_by_key(|item| (item.due_ms, item.id));
    due
}

/// Return the earliest `due_ms` strictly greater than `now_ms`, or `None` when
/// every open follow-up is already due or past. Due and past items never
/// appear in the next-due answer.
pub fn next_due(open: &[OpenFollowUp], now_ms: i64) -> Option<i64> {
    open.iter()
        .filter(|item| item.due_ms > now_ms)
        .map(|item| item.due_ms)
        .min()
}

/// The deterministic digest/tag name for a follow-up record:
/// `follow-up-<id>`. The tag names only the id; session and note live on the
/// record itself.
pub fn tag(id: i64) -> String {
    format!("follow-up-{id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::{REDACTED, redact};

    const NOW: i64 = 0;

    const _: () = assert!(
        MIN_DELAY_MS == 60_000
            && MAX_DELAY_MS == 7_776_000_000
            && MAX_NOTE_BYTES == 1_024
            && MAX_KEY_BYTES == 240
            && MAX_OPEN_PER_SESSION == 32
    );

    fn request(note: &str, key: &str, when: When) -> Request {
        Request {
            when,
            note: note.to_string(),
            key: key.to_string(),
        }
    }

    #[test]
    fn request_parses_in_or_at_and_refuses_both_neither_and_unknown_fields() {
        let in_wire = r#"{"in":60000}"#;
        let when: When = serde_json::from_str(in_wire).expect("`in` tag parses");
        assert_eq!(when, When::In(MIN_DELAY_MS));
        assert_eq!(serde_json::to_string(&when).expect("encode"), in_wire);

        let at_wire = r#"{"at":1700000000000}"#;
        let when: When = serde_json::from_str(at_wire).expect("`at` tag parses");
        assert_eq!(when, When::At(1_700_000_000_000));
        assert_eq!(serde_json::to_string(&when).expect("encode"), at_wire);

        // Both tags in one object, neither tag (`{}`), and an unknown variant
        // key are all rejected by the closed externally tagged representation.
        assert!(serde_json::from_str::<When>(r#"{"in":60000,"at":1700000000000}"#).is_err());
        assert!(serde_json::from_str::<When>(r"{}").is_err());
        assert!(serde_json::from_str::<When>(r#"{"after":60000}"#).is_err());
        // The newtype content must be an integer, not a string.
        assert!(serde_json::from_str::<When>(r#"{"in":"60000"}"#).is_err());

        let wire = r#"{"when":{"in":60000},"note":"remind me","key":"session-1:abc"}"#;
        let parsed: Request = serde_json::from_str(wire).expect("full request parses");
        let validated = parsed.validate(NOW, 0).expect("request validates");
        assert_eq!(validated.key, "session-1:abc");
        assert_eq!(validated.due_ms, MIN_DELAY_MS);
        assert_eq!(validated.note, "remind me");
        assert_eq!(
            serde_json::to_string(&validated).expect("validated encodes"),
            r#"{"key":"session-1:abc","due_ms":60000,"note":"remind me"}"#
        );

        // `deny_unknown_fields` keeps the Request contract closed.
        assert!(
            serde_json::from_str::<Request>(
                r#"{"when":{"in":60000},"note":"x","key":"k","extra":1}"#
            )
            .is_err()
        );
        // A missing required field is rejected.
        assert!(serde_json::from_str::<Request>(r#"{"when":{"in":60000},"note":"x"}"#).is_err());
    }

    #[test]
    fn bounds_refuse_too_soon_too_far_empty_multiline_and_oversized_notes() {
        // Time bounds on `In`, both sides of each boundary.
        let in_cases: [(When, Result<i64, Refusal>); 4] = [
            (When::In(MIN_DELAY_MS - 1), Err(Refusal::TooSoon)),
            (When::In(MIN_DELAY_MS), Ok(MIN_DELAY_MS)),
            (When::In(MAX_DELAY_MS), Ok(MAX_DELAY_MS)),
            (When::In(MAX_DELAY_MS + 1), Err(Refusal::TooFar)),
        ];
        for (when, expected) in in_cases {
            let got = request("plain note", "key", when)
                .validate(NOW, 0)
                .map(|v| v.due_ms);
            assert_eq!(got, expected, "In({when:?}) at now={NOW}");
        }

        // The same boundaries on `At` with now = 0 (lead == due).
        let at_cases: [(When, Result<i64, Refusal>); 4] = [
            (When::At(MIN_DELAY_MS - 1), Err(Refusal::TooSoon)),
            (When::At(MIN_DELAY_MS), Ok(MIN_DELAY_MS)),
            (When::At(MAX_DELAY_MS), Ok(MAX_DELAY_MS)),
            (When::At(MAX_DELAY_MS + 1), Err(Refusal::TooFar)),
        ];
        for (when, expected) in at_cases {
            let got = request("plain note", "key", when)
                .validate(NOW, 0)
                .map(|v| v.due_ms);
            assert_eq!(got, expected, "At({when:?}) at now={NOW}");
        }

        // Open-count cap: 31 is allowed, 32 is refused, and the cap precedes
        // every content check.
        let valid = request("plain note", "key", When::In(MIN_DELAY_MS));
        assert!(valid.validate(NOW, MAX_OPEN_PER_SESSION - 1).is_ok());
        assert_eq!(
            valid.validate(NOW, MAX_OPEN_PER_SESSION),
            Err(Refusal::TooManyOpen)
        );
        let malformed = request("", "", When::In(MIN_DELAY_MS));
        assert_eq!(
            malformed.validate(NOW, MAX_OPEN_PER_SESSION),
            Err(Refusal::TooManyOpen)
        );

        // Key bounds and shape, both sides of MAX_KEY_BYTES.
        let key_at_limit = "k".repeat(MAX_KEY_BYTES);
        assert!(
            request("note", &key_at_limit, When::In(MIN_DELAY_MS))
                .validate(NOW, 0)
                .is_ok()
        );
        let key_over = "k".repeat(MAX_KEY_BYTES + 1);
        assert_eq!(
            request("note", &key_over, When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::KeyTooLong)
        );
        assert_eq!(
            request("note", "", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::EmptyKey)
        );
        assert_eq!(
            request("note", "a\tb", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::KeyControlChar)
        );
        // A newline is itself a control char for keys (there is no multiline
        // key variant).
        assert_eq!(
            request("note", "a\nb", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::KeyControlChar)
        );
        // The pure contract does not trim keys: a whitespace-only key is
        // non-empty, within bounds and control-free, so it is accepted.
        assert!(
            request("note", "   ", When::In(MIN_DELAY_MS))
                .validate(NOW, 0)
                .is_ok()
        );

        // Note bounds and shape, both sides of MAX_NOTE_BYTES.
        let note_at_limit = "n".repeat(MAX_NOTE_BYTES);
        assert!(
            request(&note_at_limit, "key", When::In(MIN_DELAY_MS))
                .validate(NOW, 0)
                .is_ok()
        );
        let note_over = "n".repeat(MAX_NOTE_BYTES + 1);
        assert_eq!(
            request(&note_over, "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::NoteTooLong)
        );
        assert_eq!(
            request("", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::EmptyNote)
        );
        assert_eq!(
            request("   \t  ", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::EmptyNote)
        );
        assert_eq!(
            request("line one\nline two", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::MultilineNote)
        );
        assert_eq!(
            request("line one\r\nline two", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::MultilineNote)
        );
        assert_eq!(
            request("tab\there", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::NoteControlChar)
        );
        assert_eq!(
            request("nul\u{0000}here", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::NoteControlChar)
        );
    }

    #[test]
    fn due_time_saturates_and_never_wraps() {
        // A near-max instant plus a legal delay saturates at i64::MAX instead
        // of overflowing (debug builds would panic on plain wrapping add).
        let near_max = i64::MAX - 10_000;
        assert_eq!(When::In(MIN_DELAY_MS).resolve(near_max), Ok(i64::MAX));

        // The maximum legal delay resolves exactly at now = 0.
        assert_eq!(When::In(MAX_DELAY_MS).resolve(NOW), Ok(MAX_DELAY_MS));

        // `At(i64::MAX)` from a negative now makes the saturated lead huge:
        // TooFar, with no subtraction overflow.
        assert_eq!(When::At(i64::MAX).resolve(-10_000), Err(Refusal::TooFar));

        // `At(i64::MIN)` from a positive now saturates the lead at i64::MIN:
        // TooSoon rather than wrapping.
        assert_eq!(When::At(i64::MIN).resolve(10_000), Err(Refusal::TooSoon));

        // A normal absolute time with a 100 s lead is returned unchanged.
        assert_eq!(
            When::At(1_700_000_000_000).resolve(1_699_900_000_000),
            Ok(1_700_000_000_000)
        );
    }

    #[test]
    fn due_and_next_due_partition_open_follow_ups() {
        let now = 1_000_000_i64;
        let open = vec![
            OpenFollowUp {
                id: 4,
                due_ms: 1_000_001,
                note: "future one".to_string(),
            },
            OpenFollowUp {
                id: 1,
                due_ms: 900_000,
                note: "past".to_string(),
            },
            OpenFollowUp {
                id: 6,
                due_ms: 1_000_001,
                note: "future two".to_string(),
            },
            OpenFollowUp {
                id: 2,
                due_ms: 1_000_000,
                note: "at the boundary".to_string(),
            },
            OpenFollowUp {
                id: 3,
                due_ms: 950_000,
                note: "past two".to_string(),
            },
            OpenFollowUp {
                id: 8,
                due_ms: 950_000,
                note: "same due, higher id".to_string(),
            },
            OpenFollowUp {
                id: 5,
                due_ms: 2_000_000,
                note: "later".to_string(),
            },
        ];

        // Past items and the `due_ms == now` boundary are due; order is
        // (due_ms, id), so the tied 950_000 rows order id 3 before id 8.
        let due_items = due(&open, now);
        let ids: Vec<i64> = due_items.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1, 3, 8, 2]);
        assert!(due_items.iter().all(|item| item.due_ms <= now));
        assert_eq!(due_items[0].note, "past");

        // Strictly future items stay out of `due`; `next_due` is the earliest
        // strictly future due_ms (the shared 1_000_001 of ids 4 and 6).
        assert_eq!(next_due(&open, now), Some(1_000_001));

        // Empty and fully-due indexes have no next due.
        let empty: [OpenFollowUp; 0] = [];
        assert!(due(&empty, now).is_empty());
        assert_eq!(next_due(&empty, now), None);
        let all_due = vec![OpenFollowUp {
            id: 9,
            due_ms: now,
            note: "boundary only".to_string(),
        }];
        assert_eq!(next_due(&all_due, now), None);
        assert_eq!(due(&all_due, now).len(), 1);
    }

    #[test]
    fn note_is_redacted() {
        let secret_note = "deploy with sk-ant-api03-AbCdEf0123456789xyz now";
        let validated = request(secret_note, "key", When::In(MIN_DELAY_MS))
            .validate(NOW, 0)
            .expect("redacted note still valid");
        assert_eq!(validated.note, format!("deploy with {REDACTED} now"));
        assert!(!validated.note.contains("AbCdEf0123456789"));
        assert_eq!(
            redact("plain text without secrets"),
            "plain text without secrets"
        );

        // A raw note just under the byte cap built from many short Bearer
        // tokens: each 8-byte token is replaced by the 10-byte marker, so
        // redaction GROWS the text past MAX_NOTE_BYTES. The raw check passes
        // (1023 bytes) but the fail-closed post-redaction check refuses.
        let unit = "Bearer 12345678";
        let expanding = vec![unit; 64].join(" ");
        assert_eq!(
            expanding.len(),
            1_023,
            "construction stays under the raw cap"
        );
        assert_eq!(
            redact(&expanding).len(),
            1_151,
            "redaction expands past the cap"
        );
        let refusal = request(&expanding, "key", When::In(MIN_DELAY_MS)).validate(NOW, 0);
        assert_eq!(refusal, Err(Refusal::NoteTooLong));
    }

    #[test]
    fn tag_names_only_the_id() {
        assert_eq!(tag(1), "follow-up-1");
        assert_eq!(tag(42), "follow-up-42");
        let max_id = i64::MAX;
        assert_eq!(tag(max_id), format!("follow-up-{max_id}"));
        // The tag is exactly the prefix plus the decimal id, nothing else.
        assert_eq!(tag(7).strip_prefix("follow-up-"), Some("7"));
    }

    #[test]
    fn state_is_one_of_four() {
        assert_eq!(
            State::ALL,
            [State::Waiting, State::Due, State::Told, State::Cancelled]
        );
        assert_eq!(State::ALL.len(), 4);

        // Closed snake-case wire names.
        for (state, wire) in [
            (State::Waiting, "waiting"),
            (State::Due, "due"),
            (State::Told, "told"),
            (State::Cancelled, "cancelled"),
        ] {
            assert_eq!(
                serde_json::to_string(&state).expect("state encodes"),
                format!("\"{wire}\"")
            );
        }

        // Precedence: told > cancelled > due (boundary inclusive) > waiting.
        assert_eq!(state(100, None, None, 99), State::Waiting);
        assert_eq!(state(100, None, None, 100), State::Due);
        assert_eq!(state(100, None, None, 1_000), State::Due);
        assert_eq!(state(100, Some(1), None, 500), State::Told);
        assert_eq!(state(100, None, Some(2), 500), State::Cancelled);
        // Both terminal markers present: told wins (it is the later action).
        assert_eq!(state(100, Some(1), Some(2), 500), State::Told);
        // A future due with a cancellation marker is cancelled, not waiting.
        assert_eq!(state(1_000, None, Some(2), 100), State::Cancelled);
    }
}
