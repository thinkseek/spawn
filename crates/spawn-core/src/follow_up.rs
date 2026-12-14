//! One-shot follow-up records for the Wake-on-Record roadmap
//! (issue #416, epic #426), in the canonical ADT-first contract.
//!
//! A follow-up is a durable record naming a session and a future time: it
//! moves `waiting` -> `due` -> `told`, or closes early as `cancelled`. This
//! module is the conflict-free pure domain slice (`F1`): it models the wire
//! contract with validated newtypes and closed sums so that illegal states
//! (dual terminal markers, non-positive ids, blank keys/notes, an
//! unredacted or forgeable validated request) are unrepresentable.
//!
//! Pure domain only: zero IO, zero clocks, zero `async` and no dependencies
//! beyond `std`, `serde`, `thiserror`, the shared primitives
//! [`crate::id::CommandId`], [`crate::id::SessionId`] and
//! [`crate::time::Timestamp`], and [`crate::redact::redact`]. The caller
//! supplies every instant and the current open count, so every rule here is
//! deterministic and testable.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::id::{CommandId, SessionId};
use crate::redact::redact;
use crate::time::Timestamp;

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

/// Why a follow-up lead time is outside the allowed window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TimeError {
    /// The lead time is shorter than [`MIN_DELAY_MS`] (60 seconds).
    #[error("follow-up is too soon: the lead time must be at least 60000 ms (60 seconds)")]
    TooSoon,
    /// The lead time is longer than [`MAX_DELAY_MS`] (90 days).
    #[error(
        "follow-up is too far in the future: the lead time may not exceed 7776000000 ms (90 days)"
    )]
    TooFar,
}

/// When a follow-up becomes due. The representation is externally tagged so
/// the wire shapes are exactly `{"in": <ms>}` (a delay from the evaluation
/// instant) and `{"at": <epoch-ms>}` (an absolute due time); a map carrying
/// both tags, neither tag, or an unknown tag fails deserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum When {
    /// A delay in milliseconds measured from the caller's `now`.
    #[serde(rename = "in")]
    In(i64),
    /// An absolute due time in epoch milliseconds.
    #[serde(rename = "at")]
    At(Timestamp),
}

impl When {
    /// Resolve the variant to an absolute due instant.
    ///
    /// `In(delay)` accepts `delay` within [`MIN_DELAY_MS`]..=[`MAX_DELAY_MS`]
    /// and adds it to `now` with saturating arithmetic, so a near-`i64::MAX`
    /// instant never wraps. `At(due)` derives the lead as
    /// `due.0.saturating_sub(now.0)` and applies the same bounds; the
    /// absolute `due` instant itself is returned unchanged when accepted.
    ///
    /// # Errors
    ///
    /// Returns [`TimeError::TooSoon`] when the lead is below
    /// [`MIN_DELAY_MS`] and [`TimeError::TooFar`] when it exceeds
    /// [`MAX_DELAY_MS`].
    pub fn resolve(self, now: Timestamp) -> Result<Timestamp, TimeError> {
        match self {
            Self::In(delay_ms) => {
                if delay_ms < MIN_DELAY_MS {
                    return Err(TimeError::TooSoon);
                }
                if delay_ms > MAX_DELAY_MS {
                    return Err(TimeError::TooFar);
                }
                Ok(Timestamp(now.0.saturating_add(delay_ms)))
            }
            Self::At(due_at) => {
                let delay = due_at.0.saturating_sub(now.0);
                if delay < MIN_DELAY_MS {
                    return Err(TimeError::TooSoon);
                }
                if delay > MAX_DELAY_MS {
                    return Err(TimeError::TooFar);
                }
                Ok(due_at)
            }
        }
    }

    /// Resolve the variant to its absolute due instant without applying the
    /// lead window.
    ///
    /// This is the identity projection used by the exact-replay bypass
    /// ([`Request::validate_with_open_replay`]): a replay of an already
    /// stored `At` row must compare against the row's original due instant
    /// even when that lead has aged below [`MIN_DELAY_MS`]. `In(delay)` uses
    /// saturating addition exactly like [`When::resolve`]; an `At` instant
    /// is returned unchanged.
    #[must_use]
    pub const fn candidate_due(self, now: Timestamp) -> Timestamp {
        match self {
            Self::In(delay_ms) => Timestamp(now.0.saturating_add(delay_ms)),
            Self::At(due_at) => due_at,
        }
    }
}

/// A raw follow-up id that is not a positive `i64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("follow-up id must be positive, got {0}")]
pub struct InvalidFollowUpId(pub i64);

/// The stable, store-assigned id of one follow-up record.
///
/// The inner value is private: construction and deserialization both go
/// through [`FollowUpId::new`] / `TryFrom<i64>`, which refuse zero and
/// negative ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
pub struct FollowUpId(i64);

impl FollowUpId {
    /// Validate and wrap a raw id; only strictly positive values are accepted.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidFollowUpId`] carrying the rejected raw value when
    /// `raw <= 0`.
    pub fn new(raw: i64) -> Result<Self, InvalidFollowUpId> {
        if raw <= 0 {
            Err(InvalidFollowUpId(raw))
        } else {
            Ok(Self(raw))
        }
    }

    /// The raw positive id.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    /// The deterministic escalation tag for this id: `follow-up-<id>`.
    ///
    /// This is the 1:1 counterpart of `dispatch::Escalation.id`; the tag
    /// names only the id, while session and note live on the record itself.
    #[must_use]
    pub fn escalation_id(self) -> String {
        format!("follow-up-{}", self.0)
    }
}

impl TryFrom<i64> for FollowUpId {
    type Error = InvalidFollowUpId;

    fn try_from(raw: i64) -> Result<Self, Self::Error> {
        Self::new(raw)
    }
}

impl From<FollowUpId> for i64 {
    fn from(value: FollowUpId) -> Self {
        value.0
    }
}

impl fmt::Display for FollowUpId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.to_string())
    }
}

/// Why a follow-up idempotency key is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum KeyError {
    /// The key is empty or contains only whitespace.
    #[error("follow-up key must not be empty or whitespace-only")]
    Empty,
    /// The key contains a Unicode control character.
    #[error("follow-up key must not contain control characters")]
    ControlChar,
    /// The key exceeds [`MAX_KEY_BYTES`] UTF-8 bytes.
    #[error("follow-up key exceeds the 240-byte limit")]
    TooLong,
}

/// A caller-chosen idempotency key, unique within the session.
///
/// The inner string is private and every construction path validates the
/// same contract: non-blank after trimming, at most [`MAX_KEY_BYTES`] bytes,
/// and free of Unicode control characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FollowUpKey(String);

impl FollowUpKey {
    /// Validate and wrap a raw key.
    ///
    /// Checks run in the #416 contract order shared with
    /// [`FollowUpNote::new`]: blank (including whitespace-only) first, then
    /// Unicode control characters, then the UTF-8 byte cap.
    ///
    /// # Errors
    ///
    /// Returns the first violated [`KeyError`].
    pub fn new(raw: impl Into<String>) -> Result<Self, KeyError> {
        let raw = raw.into();
        if raw.trim().is_empty() {
            return Err(KeyError::Empty);
        }
        if raw.chars().any(char::is_control) {
            return Err(KeyError::ControlChar);
        }
        if raw.len() > MAX_KEY_BYTES {
            return Err(KeyError::TooLong);
        }
        Ok(Self(raw))
    }

    /// Borrow the validated wire value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for FollowUpKey {
    type Error = KeyError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::new(raw)
    }
}

impl From<FollowUpKey> for String {
    fn from(value: FollowUpKey) -> Self {
        value.0
    }
}

impl fmt::Display for FollowUpKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Why a follow-up note is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NoteError {
    /// The note is empty or contains only whitespace.
    #[error("follow-up note must not be empty or whitespace-only")]
    Empty,
    /// The note contains a line break (`\n` or `\r`); notes are single-line.
    #[error("follow-up note must be a single line without line breaks")]
    Multiline,
    /// The note contains a Unicode control character other than a line break.
    #[error("follow-up note must not contain control characters")]
    ControlChar,
    /// The note exceeds [`MAX_NOTE_BYTES`] UTF-8 bytes, before or after
    /// credential redaction.
    #[error("follow-up note exceeds the 1024-byte limit")]
    TooLong,
}

/// The one-line, credential-redacted human note of a follow-up.
///
/// The inner string is private: construction validates shape and bounds on
/// the raw text, runs [`redact`], and fail-closed re-checks the redacted
/// text (redaction can expand a note packed with short credential shapes).
/// The stored value is always the redacted form.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FollowUpNote(String);

impl FollowUpNote {
    /// Validate, redact and wrap a raw note.
    ///
    /// The raw checks run in order: blank, line breaks, control characters,
    /// then the raw byte cap. Redaction is then driven to a fixed point: the
    /// redactor's staged patterns can re-interpret marker-adjacent text (for
    /// example `--password=,&` redacts to `--password=[redacted]&` on the
    /// first pass and to `--password=[redacted]` on the second), so iterating
    /// guarantees the stored form is stable under another `redact` and thus
    /// survives byte-for-byte JSON replay in the #417 control log. Finally
    /// the fixed-point property and the stored byte cap are checked
    /// fail-closed.
    ///
    /// # Errors
    ///
    /// Returns the first violated [`NoteError`], including
    /// [`NoteError::TooLong`] when redaction expands the note past
    /// [`MAX_NOTE_BYTES`] or the bounded fixed-point iteration does not
    /// converge.
    pub fn new(raw: impl Into<String>) -> Result<Self, NoteError> {
        let raw = raw.into();
        if raw.trim().is_empty() {
            return Err(NoteError::Empty);
        }
        if raw.contains(['\n', '\r']) {
            return Err(NoteError::Multiline);
        }
        if raw.chars().any(char::is_control) {
            return Err(NoteError::ControlChar);
        }
        if raw.len() > MAX_NOTE_BYTES {
            return Err(NoteError::TooLong);
        }
        let mut redacted = redact(&raw);
        for _ in 0..8 {
            let next = redact(&redacted);
            if next == redacted {
                break;
            }
            redacted = next;
        }
        if redact(&redacted) != redacted || redacted.len() > MAX_NOTE_BYTES {
            return Err(NoteError::TooLong);
        }
        Ok(Self(redacted))
    }

    /// Borrow the redacted, validated note text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for FollowUpNote {
    type Error = NoteError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::new(raw)
    }
}

impl From<FollowUpNote> for String {
    fn from(value: FollowUpNote) -> Self {
        value.0
    }
}

impl fmt::Display for FollowUpNote {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A stored note that cannot be recovered into a [`FollowUpNote`].
///
/// This is the domain-level failure of the single shared stored-note
/// recovery ([`decode_stored_note`], issue #435): the PostgreSQL ledger
/// reads map it to [`crate::port::StoreError::Corrupt`], and the strict
/// control-record deserializer maps it to a serde error. A value that
/// violates the table invariants (blank, a control character, or more than
/// [`MAX_NOTE_BYTES`] raw bytes) is genuinely corrupt stored data and is
/// never silently reshaped into a different note.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct StoredNoteError(pub String);

/// Truncate `text` to at most `max_bytes` UTF-8 bytes, cutting back to the
/// nearest char boundary so the result is always valid UTF-8. A char is at
/// most four bytes, so the walk-back is bounded.
fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Run [`redact`] to a fixed point (at most eight passes). A note packed
/// with glued credential shapes (for example `--password=,&,&,...`) can have
/// one shape peeled per pass; the loop stops as soon as a pass changes
/// nothing, so the recovered note is fully masked before the byte cap is
/// reapplied.
fn fixed_point_redact(raw: &str) -> String {
    let mut masked = redact(raw);
    for _ in 0..8 {
        let next = redact(&masked);
        if next == masked {
            break;
        }
        masked = next;
    }
    masked
}

/// Decode a stored note through the validated [`FollowUpNote`] newtype.
///
/// This is the one recovery path shared by every read of a stored note: the
/// PostgreSQL open/list row decoders and the strict
/// [`crate::control::follow_up_records::FollowUpSetRecord`] deserialization
/// (via [`deserialize_stored_note`]).
///
/// Rows written through the owner store already carry the redacted, bounded
/// note and take the fast path byte-for-byte. A restricted SQL login
/// (`spawn_supervisor`) holds direct EXECUTE on `spawn_follow_up_set` and
/// can store a raw note that satisfies the table CHECKs (≤ 1024 bytes, no
/// controls, non-blank) but expands past [`MAX_NOTE_BYTES`] when redacted —
/// the 1013-byte `--password=a ` bomb is the traced case. Such a row must
/// not turn every ledger scan or control-log fold into a hard failure and
/// must never leak the raw secret: on a post-redaction [`NoteError::TooLong`]
/// the raw value is re-checked against the table invariants, pushed through
/// the bounded fixed-point redaction and truncated to the cap before the
/// newtype is rebuilt (with a tighter 64-byte headroom cut if the first
/// re-redaction still expands over the cap). Any other [`NoteError`], or a
/// raw value that violates the table invariants, is genuinely corrupt stored
/// data and returns [`StoredNoteError`].
pub fn decode_stored_note(raw: &str) -> Result<FollowUpNote, StoredNoteError> {
    match FollowUpNote::new(raw) {
        Ok(note) => Ok(note),
        Err(NoteError::TooLong) => {
            if raw.trim().is_empty()
                || raw.len() > MAX_NOTE_BYTES
                || raw.chars().any(char::is_control)
            {
                return Err(StoredNoteError(
                    "stored follow-up note violates table invariants".to_owned(),
                ));
            }
            let masked = fixed_point_redact(raw);
            if let Ok(note) = FollowUpNote::new(truncate_utf8(&masked, MAX_NOTE_BYTES)) {
                return Ok(note);
            }
            if let Ok(note) = FollowUpNote::new(truncate_utf8(&masked, MAX_NOTE_BYTES - 64)) {
                return Ok(note);
            }
            // The constant marker is provably valid (non-blank, no controls,
            // ten bytes, redaction-stable); this arm is a last-resort guard
            // so one pathological row cannot fail a whole ledger scan.
            FollowUpNote::new("[redacted]").map_err(|error| {
                StoredNoteError(format!("constant follow-up marker invalid: {error}"))
            })
        }
        Err(error) => Err(StoredNoteError(error.to_string())),
    }
}

/// Serde bridge for stored/control-log note fields: deserialize the raw
/// JSON string and run it through the shared [`decode_stored_note`]
/// recovery instead of the strict request-time constructor, so a direct
/// restricted-SQL write with a redaction-expanding note recovers on the
/// control-log face exactly as it does on the table-read face (issue #435).
pub fn deserialize_stored_note<'de, D>(deserializer: D) -> Result<FollowUpNote, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    decode_stored_note(&raw).map_err(serde::de::Error::custom)
}

/// Why a follow-up create request is refused before any record is written.
///
/// The set is orthogonal: the session cap is a session-level rule, while
/// key, note and time failures carry their closed error sums via `#[from]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum Refusal {
    /// The session already has [`MAX_OPEN_PER_SESSION`] open follow-ups.
    #[error("session already has the maximum of 32 open follow-ups")]
    TooManyOpen,
    /// The idempotency key failed validation.
    #[error(transparent)]
    Key(#[from] KeyError),
    /// The note failed validation or the redaction fail-closed check.
    #[error(transparent)]
    Note(#[from] NoteError),
    /// The lead time falls outside [`MIN_DELAY_MS`]..=[`MAX_DELAY_MS`].
    #[error(transparent)]
    Time(#[from] TimeError),
}

/// The wire request to create one follow-up. Unknown fields are rejected so
/// the contract stays closed as later slices add fields deliberately.
///
/// `Debug` is implemented manually (see the [`fmt::Debug`] impl below) so
/// that `format!("{request:?}")` never echoes a raw credential in `note`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// When the follow-up becomes due: `{"in": <delay-ms>}` or
    /// `{"at": <due-epoch-ms>}`.
    pub when: When,
    /// The one-line human note; credentials are redacted by validation.
    pub note: String,
    /// The caller-chosen idempotency key, unique within the session.
    pub key: String,
}

// The derived `Debug` would print `note` verbatim, leaking any credential
// the caller put in the request into logs and panic messages. Render the
// note through the same redactor the constructor uses; `when` and `key`
// carry no secret material by contract.
impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_note = redact(&self.note);
        formatter
            .debug_struct("Request")
            .field("when", &self.when)
            .field("note", &redacted_note)
            .field("key", &self.key)
            .finish()
    }
}

/// A [`Request`] that passed every structural bound and the redaction
/// fail-closed re-check, with the due time resolved to an absolute instant.
///
/// The fields are private and only [`Request::validate`] can construct this
/// type; it derives [`Serialize`] only (no [`Deserialize`]), so a validated
/// request cannot be forged from untrusted JSON bypassing validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidatedRequest {
    key: FollowUpKey,
    due_at: Timestamp,
    note: FollowUpNote,
}

impl Request {
    /// Validate the request against the caller-supplied clock and open count.
    ///
    /// Checks run in contract order: the per-session open cap first, then the
    /// key newtype, then the note newtype (including redaction), and finally
    /// time resolution. The first failure is returned as its [`Refusal`].
    ///
    /// # Errors
    ///
    /// Returns the first [`Refusal`] the request violates; see [`Refusal`]
    /// and the nested error sums for the complete closed set.
    pub fn validate(&self, now: Timestamp, open_count: usize) -> Result<ValidatedRequest, Refusal> {
        if open_count >= MAX_OPEN_PER_SESSION {
            return Err(Refusal::TooManyOpen);
        }
        let key = FollowUpKey::new(self.key.clone())?;
        let note = FollowUpNote::new(self.note.clone())?;
        let due_at = self.when.resolve(now)?;
        Ok(ValidatedRequest { key, due_at, note })
    }

    /// Validate as [`Request::validate`], then rescue an exact open-row
    /// replay against the supplied open snapshot.
    ///
    /// The owner CLI retries a previously accepted `set` command verbatim
    /// (same `--session`, `--key`, `--at` and `--note`). By the time the
    /// retry runs, the fixed absolute due may have aged past the 60 s
    /// pre-validation window ([`Refusal::Time`] `TooSoon`), or the session
    /// may already hold 32 open rows ([`Refusal::TooManyOpen`]). The SQL
    /// definer's idempotency SELECT runs before its lead-window and cap
    /// checks and returns the existing id for an identical open/told row,
    /// so the CLI must reach the store with a [`ValidatedRequest`] for the
    /// exact identity rather than refusing locally.
    ///
    /// The rescue is strictly identity-based: the key and note are rebuilt
    /// through the same validating newtypes (the note through the same
    /// redaction fixed point the stored row carries), the due is the
    /// unbounded [`When::candidate_due`] projection, and an open row of the
    /// same session must match all three. Any non-matching request — a
    /// different due, key or note, a malformed component, or a terminal
    /// row absent from the open snapshot — returns the original refusal, so
    /// every non-replay request stays fail-closed.
    ///
    /// # Errors
    ///
    /// Returns the ordinary [`Refusal`] when validation fails and no exact
    /// open replay matches.
    pub fn validate_with_open_replay(
        &self,
        now: Timestamp,
        open_count: usize,
        session: &SessionId,
        open: &[OpenFollowUp],
    ) -> Result<ValidatedRequest, Refusal> {
        match self.validate(now, open_count) {
            Ok(validated) => Ok(validated),
            Err(refusal @ (Refusal::TooManyOpen | Refusal::Time(_))) => {
                self.replay_match(now, session, open).ok_or(refusal)
            }
            Err(other) => Err(other),
        }
    }

    /// Build the validated components without the cap/time guards and look
    /// for the exact matching open row. Returns the constructible
    /// [`ValidatedRequest`] only on a full identity match.
    fn replay_match(
        &self,
        now: Timestamp,
        session: &SessionId,
        open: &[OpenFollowUp],
    ) -> Option<ValidatedRequest> {
        let key = FollowUpKey::new(self.key.clone()).ok()?;
        let note = FollowUpNote::new(self.note.clone()).ok()?;
        let due_at = self.when.candidate_due(now);
        let exact = open.iter().any(|row| {
            row.session_id() == session
                && row.key() == key.as_str()
                && row.due_at() == due_at
                && row.note() == &note
        });
        exact.then_some(ValidatedRequest { key, due_at, note })
    }
}

impl ValidatedRequest {
    /// The validated idempotency key.
    #[must_use]
    pub fn key(&self) -> &FollowUpKey {
        &self.key
    }

    /// The resolved due instant.
    #[must_use]
    pub const fn due_at(&self) -> Timestamp {
        self.due_at
    }

    /// The redacted, validated note safe to persist and display.
    #[must_use]
    pub fn note(&self) -> &FollowUpNote {
        &self.note
    }
}

/// The terminal-or-open resolution of a follow-up record.
///
/// This closed sum replaces a Cartesian `Option<told_at> ×
/// Option<cancelled_at>` pair: a record is either still [`Resolution::Open`],
/// has been told exactly once (with the tell instant and the delivering
/// command id), or was cancelled (with the cancellation instant). A
/// dual-terminal state is therefore unrepresentable.
///
/// The wire representation is internally tagged with `status` and snake_case
/// variant names: `{"status":"open"}`,
/// `{"status":"told","at":<ms>,"command_id":<u64>}` and
/// `{"status":"cancelled","at":<ms>}`. Unknown fields are rejected on every
/// variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Resolution {
    /// The follow-up is still open; its due instant governs [`State::Due`].
    ///
    /// Declared as an empty struct variant (`Open {}`) rather than a unit
    /// variant so that serde's internally-tagged path routes the `open`
    /// content through struct deserialization, where the enum-level
    /// `deny_unknown_fields` (propagated as the container attrs) rejects
    /// extra keys such as `{"status":"open","extra":1}`. A unit variant is
    /// visited by `InternallyTaggedUnitVisitor`, which ignores the residual
    /// content and cannot deny fields (serde 1.0.229 has no variant-level
    /// `deny_unknown_fields` attribute). The wire shape is unchanged:
    /// `{"status":"open"}`.
    Open {},
    /// The dispatcher told the owner about this follow-up once.
    Told {
        /// The instant the tell was delivered.
        at: Timestamp,
        /// The store-assigned command that delivered the tell.
        command_id: CommandId,
    },
    /// The follow-up was cancelled before it was told.
    Cancelled {
        /// The instant the cancellation was recorded.
        at: Timestamp,
    },
}

/// Lifecycle state of one follow-up record. The wire names are the
/// snake-case forms `waiting`, `due`, `told` and `cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The due time has not yet been reached and the record is open.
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

    /// The canonical snake-case wire/storage value of this state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Due => "due",
            Self::Told => "told",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A string that is not one of the four follow-up states.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown follow-up state: {0:?}")]
pub struct UnknownState(pub String);

impl FromStr for State {
    type Err = UnknownState;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|state| state.as_str() == value)
            .ok_or_else(|| UnknownState(value.to_string()))
    }
}

/// Classify a follow-up from its due instant, its closed resolution and the
/// evaluation instant.
///
/// Terminal resolutions win: [`Resolution::Told`] maps to [`State::Told`]
/// and [`Resolution::Cancelled`] maps to [`State::Cancelled`]. For an
/// [`Resolution::Open`] record, `now >= due_at` is [`State::Due`] (the
/// boundary instant counts as due), otherwise [`State::Waiting`].
pub const fn state(due_at: Timestamp, resolution: Resolution, now: Timestamp) -> State {
    match resolution {
        Resolution::Told { .. } => State::Told,
        Resolution::Cancelled { .. } => State::Cancelled,
        Resolution::Open {} => {
            if now.0 >= due_at.0 {
                State::Due
            } else {
                State::Waiting
            }
        }
    }
}

/// One open follow-up row as the dispatcher reads it from the fold.
///
/// The id, session and note fields are validated newtypes; the `key` field is
/// deliberately an **opaque verbatim `String`** on this read face. The
/// table CHECK and the `spawn_follow_up_set` definer reject control
/// characters with the SQL regex `key ~ '[[:cntrl:]]'`, whose character
/// class is locale dependent: in a `C`-locale database it is byte-wise and
/// admits the UTF-8 encoding of non-ASCII C1 controls such as `U+0080`
/// (`0xC2 0x80`, neither byte a C0/DEL control). A row carrying such a key is
/// therefore SQL-valid even though [`FollowUpKey::new`] rejects it via
/// `char::is_control`. Wrapping the decoded key in [`FollowUpKey`] here would
/// let ONE such row make `open_follow_ups()` fail and abort the open-ledger
/// scan for every unrelated session (dispatch, the CLI `set` count/replay
/// read and the resident collector). Write inputs stay strict: every new
/// request passes [`FollowUpKey::new`] through [`Request::validate`]; the
/// replay match compares the validated candidate key against this verbatim
/// stored string (issue #458 R2 P1-2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenFollowUp {
    id: FollowUpId,
    session_id: SessionId,
    key: String,
    due_at: Timestamp,
    note: FollowUpNote,
}

impl OpenFollowUp {
    /// Construct an open follow-up row from decoded components.
    ///
    /// `key` is the column value verbatim; the read face does not re-run
    /// [`FollowUpKey`] validation (see the type docs).
    #[must_use]
    pub const fn new(
        id: FollowUpId,
        session_id: SessionId,
        key: String,
        due_at: Timestamp,
        note: FollowUpNote,
    ) -> Self {
        Self {
            id,
            session_id,
            key,
            due_at,
            note,
        }
    }

    /// The stable record id used in escalation tags and ledger references.
    #[must_use]
    pub const fn id(&self) -> FollowUpId {
        self.id
    }

    /// The session this follow-up names.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// The caller-chosen idempotency key exactly as stored in the column.
    ///
    /// This is the opaque read-face value, not a validated [`FollowUpKey`];
    /// callers that build a candidate key validate it separately and compare
    /// the two strings.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The resolved due instant.
    #[must_use]
    pub const fn due_at(&self) -> Timestamp {
        self.due_at
    }

    /// The redacted, single-line note shown in digests and lists.
    #[must_use]
    pub fn note(&self) -> &FollowUpNote {
        &self.note
    }
}

/// Return the open follow-ups that are due at or before `now`
/// (`due_at <= now`), deterministically sorted by `(due_at, id)`.
///
/// The returned references borrow the input slice; the caller owns the rows.
pub fn due(open: &[OpenFollowUp], now: Timestamp) -> Vec<&OpenFollowUp> {
    let mut due: Vec<&OpenFollowUp> = open.iter().filter(|item| item.due_at() <= now).collect();
    due.sort_by_key(|item| (item.due_at(), item.id()));
    due
}

/// Return the earliest `due_at` strictly greater than `now`, or `None` when
/// every open follow-up is already due or past. Due and past items never
/// appear in the next-due answer.
#[must_use]
pub fn next_due(open: &[OpenFollowUp], now: Timestamp) -> Option<Timestamp> {
    open.iter()
        .filter(|item| item.due_at() > now)
        .map(OpenFollowUp::due_at)
        .min()
}
