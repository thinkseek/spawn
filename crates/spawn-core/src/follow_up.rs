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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::{REDACTED, redact};
    use std::str::FromStr;

    const NOW: Timestamp = Timestamp(0);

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

    fn session_id() -> SessionId {
        SessionId::new("session_1").expect("valid session id")
    }

    fn row(id: i64, due_ms: i64, note: &str) -> OpenFollowUp {
        OpenFollowUp::new(
            FollowUpId::new(id).expect("positive follow-up id"),
            session_id(),
            format!("key-{id}"),
            Timestamp(due_ms),
            FollowUpNote::new(note).expect("valid plain note"),
        )
    }

    /// An open row with an explicit idempotency key, for replay-identity
    /// tests. The key is stored verbatim on the read face.
    fn row_with_key(id: i64, key: &str, due_ms: i64, note: &str) -> OpenFollowUp {
        OpenFollowUp::new(
            FollowUpId::new(id).expect("positive follow-up id"),
            session_id(),
            key.to_owned(),
            Timestamp(due_ms),
            FollowUpNote::new(note).expect("valid plain note"),
        )
    }

    #[test]
    fn request_parses_in_or_at_and_refuses_both_neither_and_unknown_fields() {
        let in_wire = r#"{"in":60000}"#;
        let when: When = serde_json::from_str(in_wire).expect("`in` tag parses");
        assert_eq!(when, When::In(MIN_DELAY_MS));
        assert_eq!(serde_json::to_string(&when).expect("encode"), in_wire);

        let at_wire = r#"{"at":1700000000000}"#;
        let when: When = serde_json::from_str(at_wire).expect("`at` tag parses");
        assert_eq!(when, When::At(Timestamp(1_700_000_000_000)));
        assert_eq!(serde_json::to_string(&when).expect("encode"), at_wire);

        // Both tags in one object, neither tag (`{}`), and an unknown variant
        // key are all rejected by the closed externally tagged representation.
        assert!(serde_json::from_str::<When>(r#"{"in":60000,"at":1700000000000}"#).is_err());
        assert!(serde_json::from_str::<When>(r"{}").is_err());
        assert!(serde_json::from_str::<When>(r#"{"after":60000}"#).is_err());
        // The newtype contents must be integers, not strings.
        assert!(serde_json::from_str::<When>(r#"{"in":"60000"}"#).is_err());
        assert!(serde_json::from_str::<When>(r#"{"at":"1700000000000"}"#).is_err());

        let wire = r#"{"when":{"in":60000},"note":"remind me","key":"session-1:abc"}"#;
        let parsed: Request = serde_json::from_str(wire).expect("full request parses");
        let validated = parsed.validate(NOW, 0).expect("request validates");
        assert_eq!(validated.key().as_str(), "session-1:abc");
        assert_eq!(validated.due_at(), Timestamp(MIN_DELAY_MS));
        assert_eq!(validated.note().as_str(), "remind me");
        assert_eq!(
            serde_json::to_string(&validated).expect("validated encodes"),
            r#"{"key":"session-1:abc","due_at":60000,"note":"remind me"}"#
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
    #[allow(clippy::too_many_lines)] // every boundary and refusal arm, case by case
    fn bounds_refuse_too_soon_too_far_empty_multiline_and_oversized_notes() {
        // Time bounds on `In`, both sides of each boundary.
        let in_cases: [(When, Result<Timestamp, Refusal>); 4] = [
            (
                When::In(MIN_DELAY_MS - 1),
                Err(Refusal::Time(TimeError::TooSoon)),
            ),
            (When::In(MIN_DELAY_MS), Ok(Timestamp(MIN_DELAY_MS))),
            (When::In(MAX_DELAY_MS), Ok(Timestamp(MAX_DELAY_MS))),
            (
                When::In(MAX_DELAY_MS + 1),
                Err(Refusal::Time(TimeError::TooFar)),
            ),
        ];
        for (when, expected) in in_cases {
            let got = request("plain note", "key", when)
                .validate(NOW, 0)
                .map(|v| v.due_at());
            assert_eq!(got, expected, "In({when:?}) at now={NOW:?}");
        }

        // The same boundaries on `At` with now = 0 (lead == due).
        let at_cases: [(When, Result<Timestamp, Refusal>); 4] = [
            (
                When::At(Timestamp(MIN_DELAY_MS - 1)),
                Err(Refusal::Time(TimeError::TooSoon)),
            ),
            (
                When::At(Timestamp(MIN_DELAY_MS)),
                Ok(Timestamp(MIN_DELAY_MS)),
            ),
            (
                When::At(Timestamp(MAX_DELAY_MS)),
                Ok(Timestamp(MAX_DELAY_MS)),
            ),
            (
                When::At(Timestamp(MAX_DELAY_MS + 1)),
                Err(Refusal::Time(TimeError::TooFar)),
            ),
        ];
        for (when, expected) in at_cases {
            let got = request("plain note", "key", when)
                .validate(NOW, 0)
                .map(|v| v.due_at());
            assert_eq!(got, expected, "At({when:?}) at now={NOW:?}");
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

        // FollowUpKey bounds and shape, both sides of MAX_KEY_BYTES. The
        // canonical contract trims for emptiness, so whitespace-only keys are
        // rejected (unlike the first draft's raw-key contract).
        let key_at_limit = "k".repeat(MAX_KEY_BYTES);
        assert!(FollowUpKey::new(key_at_limit.as_str()).is_ok());
        assert_eq!(
            FollowUpKey::new("k".repeat(MAX_KEY_BYTES + 1)),
            Err(KeyError::TooLong)
        );
        assert_eq!(FollowUpKey::new(""), Err(KeyError::Empty));
        assert_eq!(FollowUpKey::new("   "), Err(KeyError::Empty));
        assert_eq!(FollowUpKey::new("a\tb"), Err(KeyError::ControlChar));
        // A newline is itself a control character for keys (there is no
        // multiline key variant).
        assert_eq!(FollowUpKey::new("a\nb"), Err(KeyError::ControlChar));

        // The same failures surface through the orthogonal Refusal sum.
        assert_eq!(
            request("note", "", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::Key(KeyError::Empty))
        );
        assert_eq!(
            request("note", "   ", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::Key(KeyError::Empty))
        );
        assert_eq!(
            request("note", "a\tb", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::Key(KeyError::ControlChar))
        );
        assert_eq!(
            request(
                "note",
                &"k".repeat(MAX_KEY_BYTES + 1),
                When::In(MIN_DELAY_MS)
            )
            .validate(NOW, 0),
            Err(Refusal::Key(KeyError::TooLong))
        );

        // Key deserialization runs the same validated newtype constructor.
        let key_over_json = serde_json::to_string(&"k".repeat(MAX_KEY_BYTES + 1)).unwrap();
        assert!(serde_json::from_str::<FollowUpKey>(&key_over_json).is_err());
        assert!(serde_json::from_str::<FollowUpKey>(r#""   ""#).is_err());
        let key: FollowUpKey = serde_json::from_str(r#""session-1:abc""#).expect("key parses");
        assert_eq!(key.as_str(), "session-1:abc");
        assert_eq!(
            serde_json::to_string(&key).expect("key encodes"),
            r#""session-1:abc""#
        );

        // FollowUpNote bounds and shape, both sides of MAX_NOTE_BYTES.
        let note_at_limit = "n".repeat(MAX_NOTE_BYTES);
        assert!(FollowUpNote::new(note_at_limit.as_str()).is_ok());
        assert_eq!(
            FollowUpNote::new("n".repeat(MAX_NOTE_BYTES + 1)),
            Err(NoteError::TooLong)
        );
        assert_eq!(FollowUpNote::new(""), Err(NoteError::Empty));
        assert_eq!(FollowUpNote::new("   \t  "), Err(NoteError::Empty));
        assert_eq!(
            FollowUpNote::new("line one\nline two"),
            Err(NoteError::Multiline)
        );
        assert_eq!(
            FollowUpNote::new("line one\r\nline two"),
            Err(NoteError::Multiline)
        );
        assert_eq!(FollowUpNote::new("tab\there"), Err(NoteError::ControlChar));
        assert_eq!(
            FollowUpNote::new("nul\u{0000}here"),
            Err(NoteError::ControlChar)
        );

        // The same failures surface through the Refusal sum.
        assert_eq!(
            request("", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::Note(NoteError::Empty))
        );
        assert_eq!(
            request("line one\nline two", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::Note(NoteError::Multiline))
        );
        assert_eq!(
            request("tab\there", "key", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::Note(NoteError::ControlChar))
        );
        assert_eq!(
            request(
                &"n".repeat(MAX_NOTE_BYTES + 1),
                "key",
                When::In(MIN_DELAY_MS)
            )
            .validate(NOW, 0),
            Err(Refusal::Note(NoteError::TooLong))
        );

        // --- R3 mutation-killing cases -----------------------------------

        // Key cap is UTF-8 BYTES, not `char` count: 238 ASCII `k` plus one
        // `é` (2 bytes) is 240 bytes / 239 chars and is accepted; 239 `k`
        // plus `é` is 241 bytes / 240 chars and is TooLong. A char-count
        // cap (or an off-by-one byte bound) flips one of these.
        let key_prefix_238 = "k".repeat(MAX_KEY_BYTES - 2);
        let key_240_bytes = format!("{key_prefix_238}é");
        assert_eq!(key_240_bytes.len(), MAX_KEY_BYTES);
        assert_eq!(key_240_bytes.chars().count(), MAX_KEY_BYTES - 1);
        assert!(FollowUpKey::new(key_240_bytes).is_ok());
        let key_prefix_239 = "k".repeat(MAX_KEY_BYTES - 1);
        let key_241_bytes = format!("{key_prefix_239}é");
        assert_eq!(key_241_bytes.len(), MAX_KEY_BYTES + 1);
        assert_eq!(key_241_bytes.chars().count(), MAX_KEY_BYTES);
        assert_eq!(FollowUpKey::new(key_241_bytes), Err(KeyError::TooLong));

        // The RAW note byte cap fires before redaction even when redaction
        // would shrink the text: `"Bearer "` (7 bytes) plus 1510 `a` is
        // 1517 raw bytes, while the bearer stage reduces it to 17 bytes
        // (`"Bearer [redacted]"`). Moving the raw cap after redaction (or
        // dropping it) would wrongly accept this.
        let raw_over_cap_shrinks = format!("Bearer {}", "a".repeat(1_510));
        assert_eq!(raw_over_cap_shrinks.len(), 1_517);
        assert_eq!(redact(&raw_over_cap_shrinks).len(), 17);
        assert_eq!(
            FollowUpNote::new(raw_over_cap_shrinks),
            Err(NoteError::TooLong)
        );

        // The POST-redaction cap is also bytes, not chars: 428 `é`
        // (856 bytes) plus ten `" Bearer 12345678"` units (160 bytes) is
        // 1016 raw bytes (under the raw cap; 588 chars). Redaction replaces
        // each 8-digit token with the 10-byte marker, growing the stored
        // form to 1036 bytes while it holds only 608 chars (≤ 1024). A
        // char-count post-check would accept this overflow.
        let redaction_grows_past_byte_cap =
            format!("{}{}", "é".repeat(428), " Bearer 12345678".repeat(10));
        assert_eq!(redaction_grows_past_byte_cap.len(), 1_016);
        assert!(redaction_grows_past_byte_cap.len() <= MAX_NOTE_BYTES);
        let grown_past_cap = redact(&redaction_grows_past_byte_cap);
        assert_eq!(grown_past_cap.len(), 1_036);
        assert_eq!(grown_past_cap.chars().count(), 608);
        assert!(grown_past_cap.chars().count() <= MAX_NOTE_BYTES);
        assert_eq!(
            FollowUpNote::new(redaction_grows_past_byte_cap),
            Err(NoteError::TooLong)
        );

        // A lone CR is a line break and must hit Multiline (checked before
        // the generic control-character arm).
        assert_eq!(
            FollowUpNote::new("line one\rline two"),
            Err(NoteError::Multiline)
        );

        // The open cap uses `>=`: exactly MAX_OPEN_PER_SESSION + 1 and the
        // saturating extreme both refuse with TooManyOpen.
        assert_eq!(
            valid.validate(NOW, MAX_OPEN_PER_SESSION + 1),
            Err(Refusal::TooManyOpen)
        );
        assert_eq!(valid.validate(NOW, usize::MAX), Err(Refusal::TooManyOpen));

        // Cross-rule validate() precedence, pinned case by case.
        // Key + note both invalid -> the key error wins (key is checked
        // before note).
        assert_eq!(
            request("", "", When::In(MIN_DELAY_MS)).validate(NOW, 0),
            Err(Refusal::Key(KeyError::Empty))
        );
        // Note + time both invalid -> the note error wins (time is last).
        assert_eq!(
            request("", "key", When::In(1)).validate(NOW, 0),
            Err(Refusal::Note(NoteError::Empty))
        );
        // The cap precedes every content/time rule: at 32 open (and at
        // usize::MAX) a request with invalid key, note and time still
        // reports TooManyOpen.
        assert_eq!(
            request("", "", When::In(1)).validate(NOW, MAX_OPEN_PER_SESSION),
            Err(Refusal::TooManyOpen)
        );
        assert_eq!(
            request("", "", When::In(1)).validate(NOW, usize::MAX),
            Err(Refusal::TooManyOpen)
        );
        // Key control char + oversized (>240 bytes with a tab): the
        // contract order reports ControlChar before TooLong.
        let key_control_and_long = format!("{}\t{}", "k".repeat(200), "k".repeat(41));
        assert_eq!(key_control_and_long.len(), 242);
        assert_eq!(
            FollowUpKey::new(key_control_and_long),
            Err(KeyError::ControlChar)
        );
        // Note control char + oversized (>1024 bytes with a tab): likewise
        // ControlChar precedes the raw byte cap.
        let note_control_and_long = format!("{}\t{}", "n".repeat(1_100), "n");
        assert_eq!(note_control_and_long.len(), 1_102);
        assert_eq!(
            FollowUpNote::new(note_control_and_long),
            Err(NoteError::ControlChar)
        );
    }

    #[test]
    fn due_time_saturates_and_never_wraps() {
        // A near-max instant plus a legal delay saturates at i64::MAX instead
        // of overflowing (debug builds would panic on plain wrapping add).
        let near_max = Timestamp(i64::MAX - 10_000);
        assert_eq!(
            When::In(MIN_DELAY_MS).resolve(near_max),
            Ok(Timestamp(i64::MAX))
        );

        // The maximum legal delay resolves exactly at now = 0.
        assert_eq!(
            When::In(MAX_DELAY_MS).resolve(NOW),
            Ok(Timestamp(MAX_DELAY_MS))
        );

        // `At(i64::MAX)` from a negative now makes the saturated lead huge:
        // TooFar, with no subtraction overflow.
        assert_eq!(
            When::At(Timestamp(i64::MAX)).resolve(Timestamp(-10_000)),
            Err(TimeError::TooFar)
        );

        // `At(i64::MIN)` from a positive now saturates the lead at i64::MIN:
        // TooSoon rather than wrapping.
        assert_eq!(
            When::At(Timestamp(i64::MIN)).resolve(Timestamp(10_000)),
            Err(TimeError::TooSoon)
        );

        // A normal absolute time with a 100 s lead is returned unchanged.
        assert_eq!(
            When::At(Timestamp(1_700_000_000_000)).resolve(Timestamp(1_699_900_000_000)),
            Ok(Timestamp(1_700_000_000_000))
        );
    }

    #[test]
    fn due_and_next_due_partition_open_follow_ups() {
        let now = Timestamp(1_000_000);
        // R3 mutation-killing ordering fixture: rows are deliberately
        // inserted in the *wrong* order for every sort/min rule. The tied
        // 950_000 pair lists the higher id (8) before id 3, and the later
        // future instant (2_000_000, id 5) precedes the earliest future
        // instant (1_000_001, ids 4/6). A stable sort keyed only by
        // due_at, or a first-match future scan, would fail the assertions.
        let open = vec![
            row(8, 950_000, "same due, higher id"),
            row(3, 950_000, "past two"),
            row(1, 900_000, "past"),
            row(2, 1_000_000, "at the boundary"),
            row(5, 2_000_000, "later"),
            row(4, 1_000_001, "future one"),
            row(6, 1_000_001, "future two"),
        ];

        // Past items and the `due_at == now` boundary are due; order is
        // (due_at, id), so despite the insertion order the tied 950_000
        // rows order id 3 before id 8.
        let due_items = due(&open, now);
        let ids: Vec<i64> = due_items.iter().map(|item| item.id().as_i64()).collect();
        assert_eq!(ids, vec![1, 3, 8, 2]);
        assert!(due_items.iter().all(|item| item.due_at() <= now));
        assert_eq!(due_items[0].note().as_str(), "past");
        assert_eq!(due_items[0].session_id().as_str(), "session_1");

        // Strictly future items stay out of `due`; `next_due` is the
        // earliest strictly future due instant (the shared 1_000_001 of ids
        // 4 and 6), not the first future row in insertion order (2_000_000).
        assert_eq!(next_due(&open, now), Some(Timestamp(1_000_001)));

        // Empty and fully-due indexes have no next due.
        let empty: [OpenFollowUp; 0] = [];
        assert!(due(&empty, now).is_empty());
        assert_eq!(next_due(&empty, now), None);
        let all_due = vec![row(9, 1_000_000, "boundary only")];
        assert_eq!(next_due(&all_due, now), None);
        assert_eq!(due(&all_due, now).len(), 1);
    }

    #[test]
    fn note_is_redacted() {
        let secret_note = "deploy with sk-ant-api03-AbCdEf0123456789xyz now";
        let note = FollowUpNote::new(secret_note).expect("redacted note constructs");
        assert_eq!(note.as_str(), format!("deploy with {REDACTED} now"));
        assert!(!note.as_str().contains("AbCdEf0123456789"));

        let validated = request(secret_note, "key", When::In(MIN_DELAY_MS))
            .validate(NOW, 0)
            .expect("redacted note still valid");
        assert_eq!(
            validated.note().as_str(),
            format!("deploy with {REDACTED} now")
        );

        // Deserialization of the validated newtype runs the same redaction.
        let note_wire = serde_json::to_string(secret_note).expect("note encodes");
        let parsed_note: FollowUpNote = serde_json::from_str(&note_wire).expect("note JSON parses");
        assert_eq!(parsed_note.as_str(), format!("deploy with {REDACTED} now"));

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
        assert_eq!(
            FollowUpNote::new(expanding.as_str()),
            Err(NoteError::TooLong)
        );
        let refusal = request(expanding.as_str(), "key", When::In(MIN_DELAY_MS)).validate(NOW, 0);
        assert_eq!(refusal, Err(Refusal::Note(NoteError::TooLong)));
    }

    #[test]
    fn tag_names_only_the_id() {
        let raw_max = i64::MAX;
        let one = FollowUpId::new(1).expect("1 is positive");
        assert_eq!(one.escalation_id(), "follow-up-1");
        assert_eq!(FollowUpId::new(42).unwrap().escalation_id(), "follow-up-42");
        assert_eq!(
            FollowUpId::new(raw_max).unwrap().escalation_id(),
            format!("follow-up-{raw_max}")
        );
        // The tag is exactly the prefix plus the decimal id, nothing else.
        assert_eq!(
            FollowUpId::new(7)
                .unwrap()
                .escalation_id()
                .strip_prefix("follow-up-"),
            Some("7")
        );
        // The newtype exposes the raw id and the standard conversions.
        assert_eq!(one.as_i64(), 1);
        assert_eq!(format!("{one}"), "1");
        assert_eq!(i64::from(one), 1);

        // Non-positive ids are refused at construction ...
        assert_eq!(FollowUpId::new(0), Err(InvalidFollowUpId(0)));
        assert_eq!(FollowUpId::new(-5), Err(InvalidFollowUpId(-5)));
        let error = FollowUpId::new(-1).unwrap_err();
        assert!(error.to_string().contains("must be positive"));
        // ... and through serde, since deserialization uses the same TryFrom.
        assert!(serde_json::from_str::<FollowUpId>("0").is_err());
        assert!(serde_json::from_str::<FollowUpId>("-5").is_err());
        let id: FollowUpId = serde_json::from_str("7").expect("positive id parses");
        assert_eq!(id, FollowUpId::new(7).unwrap());
        assert_eq!(serde_json::to_string(&id).expect("id encodes"), "7");
    }

    #[test]
    fn state_is_one_of_four() {
        assert_eq!(
            State::ALL,
            [State::Waiting, State::Due, State::Told, State::Cancelled]
        );
        assert_eq!(State::ALL.len(), 4);

        // Closed snake-case wire names, as_str, Display and FromStr all agree.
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
            assert_eq!(state.as_str(), wire);
            assert_eq!(format!("{state}"), wire);
            assert_eq!(State::from_str(wire).expect("state parses"), state);
        }

        // Unknown strings produce the typed UnknownState error and the serde
        // representation stays closed.
        let unknown = State::from_str("done").unwrap_err();
        assert_eq!(unknown, UnknownState("done".to_string()));
        assert_eq!(unknown.to_string(), "unknown follow-up state: \"done\"");
        assert!(serde_json::from_str::<State>("\"done\"").is_err());

        let told = Resolution::Told {
            at: Timestamp(1),
            command_id: CommandId(7),
        };
        let cancelled = Resolution::Cancelled { at: Timestamp(2) };

        // Precedence: told > cancelled > due (boundary inclusive) > waiting.
        assert_eq!(
            state(Timestamp(100), Resolution::Open {}, Timestamp(99)),
            State::Waiting
        );
        assert_eq!(
            state(Timestamp(100), Resolution::Open {}, Timestamp(100)),
            State::Due
        );
        assert_eq!(
            state(Timestamp(100), Resolution::Open {}, Timestamp(1_000)),
            State::Due
        );
        assert_eq!(state(Timestamp(100), told, Timestamp(500)), State::Told);
        assert_eq!(
            state(Timestamp(100), cancelled, Timestamp(500)),
            State::Cancelled
        );
        // Terminal resolutions win even when the evaluation instant is before
        // the due instant; the ADT makes a dual-terminal record impossible.
        assert_eq!(state(Timestamp(1_000), told, Timestamp(100)), State::Told);
        assert_eq!(
            state(Timestamp(1_000), cancelled, Timestamp(100)),
            State::Cancelled
        );
    }

    #[test]
    fn resolution_json_round_trips_and_rejects_invalid_wire() {
        let open: Resolution =
            serde_json::from_str(r#"{"status":"open"}"#).expect("open resolution parses");
        assert_eq!(open, Resolution::Open {});
        assert_eq!(
            serde_json::to_string(&open).expect("open encodes"),
            r#"{"status":"open"}"#
        );

        let told_wire = r#"{"status":"told","at":1700000000000,"command_id":42}"#;
        let told: Resolution = serde_json::from_str(told_wire).expect("told resolution parses");
        assert_eq!(
            told,
            Resolution::Told {
                at: Timestamp(1_700_000_000_000),
                command_id: CommandId(42),
            }
        );
        assert_eq!(
            serde_json::to_string(&told).expect("told encodes"),
            told_wire
        );

        let cancelled_wire = r#"{"status":"cancelled","at":1234}"#;
        let cancelled: Resolution =
            serde_json::from_str(cancelled_wire).expect("cancelled resolution parses");
        assert_eq!(
            cancelled,
            Resolution::Cancelled {
                at: Timestamp(1234)
            }
        );
        assert_eq!(
            serde_json::to_string(&cancelled).expect("cancelled encodes"),
            cancelled_wire
        );

        // Unknown status tags are rejected.
        assert!(serde_json::from_str::<Resolution>(r#"{"status":"bogus"}"#).is_err());
        // Required struct fields are missing.
        assert!(serde_json::from_str::<Resolution>(r#"{"status":"told","at":1}"#).is_err());
        assert!(serde_json::from_str::<Resolution>(r#"{"status":"cancelled"}"#).is_err());
        // Unknown fields are denied on every variant.
        assert!(serde_json::from_str::<Resolution>(r#"{"status":"open","extra":1}"#).is_err());
        assert!(
            serde_json::from_str::<Resolution>(
                r#"{"status":"told","at":1,"command_id":7,"extra":1}"#
            )
            .is_err()
        );
        // The command id is a transparent u64, not the `cmd_<n>` display form.
        assert!(
            serde_json::from_str::<Resolution>(r#"{"status":"told","at":1,"command_id":"7"}"#)
                .is_err()
        );
    }

    #[test]
    fn open_follow_up_decodes_validated_fields_and_keeps_key_verbatim() {
        let wire = r#"{
            "id": 7,
            "session_id": "session_abc123",
            "key": "abc123-key",
            "due_at": 1700000000000,
            "note": "remind the owner"
        }"#;
        let open: OpenFollowUp = serde_json::from_str(wire).expect("valid open follow-up parses");
        assert_eq!(open.id(), FollowUpId::new(7).unwrap());
        assert_eq!(open.session_id().as_str(), "session_abc123");
        assert_eq!(open.key(), "abc123-key");
        assert_eq!(open.due_at(), Timestamp(1_700_000_000_000));
        assert_eq!(open.note().as_str(), "remind the owner");
        let encoded = serde_json::to_string(&open).expect("open follow-up encodes");
        let back: OpenFollowUp = serde_json::from_str(&encoded).expect("round-trip parses");
        assert_eq!(back, open);

        // Non-positive ids are rejected by the FollowUpId newtype.
        assert!(
            serde_json::from_str::<OpenFollowUp>(
                r#"{"id":0,"session_id":"session_1","key":"k","due_at":1,"note":"x"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<OpenFollowUp>(
                r#"{"id":-3,"session_id":"session_1","key":"k","due_at":1,"note":"x"}"#
            )
            .is_err()
        );
        // Session ids must carry the `session_` prefix with a non-empty body
        // of [A-Za-z0-9_-].
        assert!(
            serde_json::from_str::<OpenFollowUp>(
                r#"{"id":1,"session_id":"session-1","key":"k","due_at":1,"note":"x"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<OpenFollowUp>(
                r#"{"id":1,"session_id":"session_","key":"k","due_at":1,"note":"x"}"#
            )
            .is_err()
        );
        // The read-face `key` is opaque and verbatim: a blank key and a
        // non-ASCII C1 control (U+0080, which the C-locale SQL
        // `[[:cntrl:]]` CHECK admits) decode and round-trip instead of
        // poisoning the whole open scan (issue #458 R2 P1-2).
        let c1_key = "k\u{0080}c1";
        let poisoned_wire = format!(
            r#"{{"id":1,"session_id":"session_1","key":"{c1_key}","due_at":1,"note":"x"}}"#
        );
        let poisoned: OpenFollowUp =
            serde_json::from_str(&poisoned_wire).expect("opaque C1-control key decodes");
        assert_eq!(poisoned.key(), c1_key);
        let poisoned_encoded = serde_json::to_string(&poisoned).expect("poisoned row encodes");
        let poisoned_back: OpenFollowUp =
            serde_json::from_str(&poisoned_encoded).expect("poisoned row round-trips");
        assert_eq!(poisoned_back.key(), c1_key);
        let blank_key: OpenFollowUp = serde_json::from_str(
            r#"{"id":1,"session_id":"session_1","key":"   ","due_at":1,"note":"x"}"#,
        )
        .expect("blank key is preserved verbatim on the read face");
        assert_eq!(blank_key.key(), "   ");
        // A multiline note is rejected by FollowUpNote after JSON unescaping.
        assert!(
            serde_json::from_str::<OpenFollowUp>(
                r#"{"id":1,"session_id":"session_1","key":"k","due_at":1,"note":"line\nbreak"}"#
            )
            .is_err()
        );
        // Unknown fields and missing fields keep the row contract closed.
        assert!(
            serde_json::from_str::<OpenFollowUp>(
                r#"{"id":1,"session_id":"session_1","key":"k","due_at":1,"note":"x","bogus":true}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<OpenFollowUp>(
                r#"{"id":1,"session_id":"session_1","due_at":1,"note":"x"}"#
            )
            .is_err()
        );

        // The constructor takes the verbatim key string.
        let constructed = OpenFollowUp::new(
            FollowUpId::new(9).unwrap(),
            SessionId::new("session_z").unwrap(),
            "z-key".to_owned(),
            Timestamp(5),
            FollowUpNote::new("n").unwrap(),
        );
        assert_eq!(constructed.id().as_i64(), 9);
        assert_eq!(constructed.session_id().as_str(), "session_z");
        assert_eq!(constructed.key(), "z-key");
        assert_eq!(constructed.due_at(), Timestamp(5));
        assert_eq!(constructed.note().as_str(), "n");
    }

    #[test]
    fn replay_does_not_match_a_locale_poisoned_verbatim_key() {
        // R2 P1-2: the snapshot may carry a SQL-valid C1-control key that no
        // Rust write input can produce. The scan must still build the
        // snapshot (the row is just data), while a candidate carrying the
        // same raw key fails the strict FollowUpKey construction and can
        // never ride the replay rescue; the original cap refusal stands.
        let now = Timestamp(1_700_000_000_000);
        let at = Timestamp(now.0 + 120_000);
        let open = vec![OpenFollowUp::new(
            FollowUpId::new(7).unwrap(),
            session_id(),
            "k\u{0080}c1".to_owned(),
            at,
            FollowUpNote::new("poison note").unwrap(),
        )];
        let poisoned_request = Request {
            when: When::At(at),
            note: "poison note".to_owned(),
            key: "k\u{0080}c1".to_owned(),
        };
        assert_eq!(
            poisoned_request.validate_with_open_replay(
                now,
                MAX_OPEN_PER_SESSION,
                &session_id(),
                &open
            ),
            Err(Refusal::TooManyOpen),
            "a control-char candidate cannot match the verbatim row via replay"
        );

        // An unrelated session's ordinary request is unaffected by the
        // poisoned row in the same snapshot.
        let other_session = SessionId::new("session_other").unwrap();
        let fresh = Request {
            when: When::In(MIN_DELAY_MS),
            note: "unrelated".to_owned(),
            key: "normal-key".to_owned(),
        };
        let validated = fresh
            .validate_with_open_replay(Timestamp(0), 0, &other_session, &open)
            .expect("an unrelated session validates directly despite the poisoned row");
        assert_eq!(validated.key().as_str(), "normal-key");
    }

    #[test]
    fn note_redaction_fixed_point_round_trips_byte_for_byte() {
        // R3 P1-1 (review of 6a878a11): a single `redact` pass is not a
        // fixed point for marker-adjacent punctuation. The canonical craft
        // `--password=,&` yields `--password=[redacted]&` after one pass
        // and `--password=[redacted]` after the second; the constructor must
        // iterate to the fixed point so the stored note is stable under
        // re-redaction and survives byte-for-byte JSON replay in the #417
        // control log.
        let raw = "--password=,&";
        assert_eq!(redact(raw), "--password=[redacted]&");
        assert_eq!(redact(&redact(raw)), "--password=[redacted]");

        let note = FollowUpNote::new(raw).expect("fixed-point redacted note constructs");
        assert_eq!(note.as_str(), "--password=[redacted]");
        assert_eq!(
            redact(note.as_str()),
            note.as_str(),
            "stored note is a redaction fixed point"
        );

        // The exact review-mandated byte-for-byte serialize -> deserialize
        // equality through the validated newtype.
        let round_tripped: FollowUpNote =
            serde_json::from_str(&serde_json::to_string(&note).unwrap()).unwrap();
        assert_eq!(round_tripped, note);
        assert_eq!(
            serde_json::from_str::<FollowUpNote>(&serde_json::to_string(&note).unwrap()).unwrap(),
            note
        );
    }

    #[test]
    fn request_debug_redacts_note() {
        // R3 P2: the manual `Request` Debug impl must never print a raw
        // credential in `note`, while keeping the structured fields readable.
        let secret = "sk-ant-api03-AbCdEf0123456789xyz";
        let debug_request = Request {
            when: When::In(MIN_DELAY_MS),
            note: format!("rotate {secret} now"),
            key: "session_1:debug".to_string(),
        };
        let debug = format!("{debug_request:?}");
        assert!(
            !debug.contains("sk-ant-"),
            "Debug output leaked the key prefix: {debug}"
        );
        assert!(
            !debug.contains("AbCdEf0123456789"),
            "Debug output leaked the key body: {debug}"
        );
        assert!(
            debug.contains(REDACTED),
            "Debug output shows the redaction marker: {debug}"
        );
        assert!(debug.contains("Request"), "Debug names the struct: {debug}");
        assert!(debug.contains("when"), "Debug keeps field names: {debug}");
        assert!(
            debug.contains("session_1:debug"),
            "Debug keeps the non-secret key: {debug}"
        );

        // The marker-adjacent craft is masked on the Debug path too: the raw
        // `password=,` assignment tail must not survive single-pass redaction.
        let tricky = Request {
            when: When::At(Timestamp(1_700_000_000_000)),
            note: "--password=,&".to_string(),
            key: "debug-key".to_string(),
        };
        let tricky_debug = format!("{tricky:?}");
        assert!(
            !tricky_debug.contains("password=,"),
            "Debug output leaked the raw assignment craft: {tricky_debug}"
        );
        assert!(tricky_debug.contains(REDACTED));
    }

    // ---- Stored-note recovery shared with spawn-postgres and the control
    // record decoder (issue #435; moved verbatim from
    // spawn-postgres::follow_ups with the core error type). ----------------

    #[test]
    fn decode_plain_note_takes_fast_path_byte_for_byte() {
        let note = decode_stored_note("plain reminder").expect("a plain note decodes");
        assert_eq!(note.as_str(), "plain reminder");
    }

    #[test]
    fn decode_raw_credential_note_is_redacted_on_read() {
        let note = decode_stored_note("--password=secret_tok")
            .expect("a raw credential note is recovered");
        assert!(!note.as_str().contains("secret_tok"));
        assert!(note.as_str().contains("[redacted]"));
        assert!(note.as_str().len() <= MAX_NOTE_BYTES);
    }

    #[test]
    fn decode_expansion_bomb_is_redacted_and_bounded() {
        // 77 repeats of the 13-byte `--password=a ` unit plus the final
        // 12-byte `--password=a` = 1013 bytes: inside the SQL 1024-byte
        // CHECK and the raw Rust cap, but single-pass redaction expands the
        // 78 short `a` values past MAX_NOTE_BYTES.
        let mut bomb = "--password=a ".repeat(77);
        bomb.push_str("--password=a");
        assert_eq!(bomb.len(), 1_013);

        let note = decode_stored_note(&bomb).expect("the bomb row is recovered");
        assert!(note.as_str().contains("[redacted]"));
        assert!(note.as_str().len() <= MAX_NOTE_BYTES);
        assert!(!note.as_str().contains("--password=a"));
        // The recovered note must itself be redaction-stable.
        assert_eq!(redact(note.as_str()), note.as_str());
    }

    #[test]
    fn decode_glued_comma_chain_peels_to_the_redaction_fixed_point() {
        // The reviewer-approved canonical craft (PR #428 R3, d3267168): a
        // single `redact` pass leaves marker-adjacent glue
        // (`--password=[redacted]&`); the second pass reaches the stable
        // form. The bounded helper (initial pass + up to 8 fixed-point
        // passes) converges this one-layer chain exactly.
        let canonical = "--password=,&";
        assert_eq!(redact(canonical), "--password=[redacted]&");
        assert_eq!(redact(&redact(canonical)), "--password=[redacted]");
        assert_eq!(fixed_point_redact(canonical), "--password=[redacted]");
        assert_eq!(
            redact(&fixed_point_redact(canonical)),
            "--password=[redacted]"
        );

        // The stronger R2 review fixture: nine glued `,&` layers (29 bytes).
        // The helper's cap is deliberately bounded, so it may stop one peel
        // short of full convergence for a nine-layer chain; it must still
        // make monotone peeling progress, stay inside the note cap and carry
        // the marker. Driving the same pure redactor to convergence in the
        // test proves the craft is fully recoverable to the canonical stable
        // form and traps no secret (the chain is punctuation only). The
        // short chain takes the decode fast path and must decode Ok.
        let chain = format!("--password={}", ",&".repeat(9));
        assert_eq!(chain.len(), 29);
        let masked = fixed_point_redact(&chain);
        assert!(masked.contains("[redacted]"));
        assert!(masked.len() <= MAX_NOTE_BYTES);
        assert!(
            masked.matches(",&").count() < chain.matches(",&").count(),
            "the bounded loop must peel glued layers: {masked:?}"
        );

        let mut converged = masked;
        for _ in 0..32 {
            let next = redact(&converged);
            if next == converged {
                break;
            }
            converged = next;
        }
        assert_eq!(converged, "--password=[redacted]");
        assert_eq!(redact(&converged), converged);

        let note = decode_stored_note(&chain).expect("the glued chain decodes");
        assert!(note.as_str().len() <= MAX_NOTE_BYTES);
        assert!(note.as_str().contains("[redacted]"));
    }

    #[test]
    fn decode_rejects_blank_control_and_overlong_raw_notes() {
        let blank = decode_stored_note("   ");
        assert!(blank.is_err(), "whitespace-only note is corrupt");

        let control = decode_stored_note("a\tb");
        assert!(control.is_err(), "control-char note is corrupt");

        let overlong = "x".repeat(MAX_NOTE_BYTES + 1);
        let StoredNoteError(message) =
            decode_stored_note(&overlong).expect_err("1025-byte raw note is rejected");
        assert!(
            message.contains("table invariants"),
            "overlong raw note must name the table-invariant violation, got: {message}"
        );
    }

    #[test]
    fn truncate_utf8_cuts_at_char_boundary() {
        assert_eq!(truncate_utf8("abc", 10), "abc");
        // U+00E9 is two bytes; cutting at 1 byte walks back to the boundary.
        assert_eq!(truncate_utf8("é", 1), "");
        assert_eq!(truncate_utf8("éx", 2), "é");
        assert_eq!(truncate_utf8("éx", 3), "éx");
    }

    #[test]
    fn stored_note_serde_bridge_runs_the_shared_recovery() {
        #[derive(Deserialize)]
        struct Bridged {
            #[serde(deserialize_with = "deserialize_stored_note")]
            note: FollowUpNote,
        }

        // A raw credential note that the strict constructor would accept
        // anyway is redacted on the control-record face.
        let bridged: Bridged =
            serde_json::from_str(r#"{"note":"--password=secret_tok"}"#).expect("bridge decodes");
        assert!(!bridged.note.as_str().contains("secret_tok"));
        assert!(bridged.note.as_str().contains("[redacted]"));

        // A table-invariant violation still fails deserialization rather
        // than being silently reshaped.
        assert!(serde_json::from_str::<Bridged>(r#"{"note":"   "}"#).is_err());
        assert!(
            serde_json::from_str::<Bridged>(&format!(
                r#"{{"note":"{}"}}"#,
                "x".repeat(MAX_NOTE_BYTES + 1)
            ))
            .is_err()
        );
    }

    // ---- Exact open-row replay validation (issue #440) -------------------

    #[test]
    fn replay_validation_rescues_exact_aged_at_row_despite_too_soon() {
        let replay_now = Timestamp(2_000_000_000_000);
        // The original `--at` instant, 120 s after the original clock; at
        // replay time it is far in the past, so ordinary validation says
        // TooSoon.
        let at = Timestamp(1_700_000_120_000);
        let open = vec![row_with_key(7, "replay-key", at.0, "replay note")];
        let request = Request {
            when: When::At(at),
            note: "replay note".to_owned(),
            key: "replay-key".to_owned(),
        };

        let validated = request
            .validate_with_open_replay(replay_now, 1, &session_id(), &open)
            .expect("the exact aged replay reaches the store");
        assert_eq!(validated.key().as_str(), "replay-key");
        assert_eq!(validated.due_at(), at);
        assert_eq!(validated.note().as_str(), "replay note");

        // The ordinary validator still refuses the same request.
        assert_eq!(
            request.validate(replay_now, 1),
            Err(Refusal::Time(TimeError::TooSoon))
        );
    }

    #[test]
    fn replay_validation_rescues_exact_row_when_session_is_at_cap() {
        let now = Timestamp(1_700_000_000_000);
        let at = Timestamp(now.0 + 120_000);
        let open = vec![row_with_key(8, "cap-key", at.0, "cap note")];
        let request = Request {
            when: When::At(at),
            note: "cap note".to_owned(),
            key: "cap-key".to_owned(),
        };

        // open_count == 32 makes the ordinary validator short-circuit on
        // TooManyOpen before key/note/time; the exact snapshot match rescues.
        let validated = request
            .validate_with_open_replay(now, MAX_OPEN_PER_SESSION, &session_id(), &open)
            .expect("the exact cap-bound replay reaches the store");
        assert_eq!(validated.key().as_str(), "cap-key");
        assert_eq!(validated.due_at(), at);
    }

    #[test]
    fn replay_validation_stays_fail_closed_on_any_identity_mismatch() {
        let now = Timestamp(2_000_000_000_000);
        let stored_at = Timestamp(1_700_000_120_000);
        let open = vec![row_with_key(7, "replay-key", stored_at.0, "replay note")];
        let session_other = SessionId::new("session_2").expect("valid other session");

        // Different due instant.
        let different_due = Request {
            when: When::At(Timestamp(stored_at.0 + 60_000)),
            note: "replay note".to_owned(),
            key: "replay-key".to_owned(),
        };
        assert_eq!(
            different_due.validate_with_open_replay(now, 1, &session_id(), &open),
            Err(Refusal::Time(TimeError::TooSoon))
        );

        // Different redacted note.
        let different_note = Request {
            when: When::At(stored_at),
            note: "a different note".to_owned(),
            key: "replay-key".to_owned(),
        };
        assert!(matches!(
            different_note.validate_with_open_replay(now, 1, &session_id(), &open),
            Err(Refusal::Time(TimeError::TooSoon))
        ));

        // Different key.
        let different_key = Request {
            when: When::At(stored_at),
            note: "replay note".to_owned(),
            key: "other-key".to_owned(),
        };
        assert!(matches!(
            different_key.validate_with_open_replay(now, 1, &session_id(), &open),
            Err(Refusal::Time(TimeError::TooSoon))
        ));

        // Different session.
        let same_request = Request {
            when: When::At(stored_at),
            note: "replay note".to_owned(),
            key: "replay-key".to_owned(),
        };
        assert!(matches!(
            same_request.validate_with_open_replay(now, 1, &session_other, &open),
            Err(Refusal::Time(TimeError::TooSoon))
        ));

        // A malformed key cannot ride the cap bypass.
        let malformed = Request {
            when: When::At(Timestamp(now.0 + 120_000)),
            note: "replay note".to_owned(),
            key: "   ".to_owned(),
        };
        assert_eq!(
            malformed.validate_with_open_replay(now, MAX_OPEN_PER_SESSION, &session_id(), &open),
            Err(Refusal::TooManyOpen)
        );

        // A normally valid request takes the direct Ok path unchanged.
        let fresh = Request {
            when: When::In(MIN_DELAY_MS),
            note: "fresh".to_owned(),
            key: "fresh-key".to_owned(),
        };
        let validated = fresh
            .validate_with_open_replay(Timestamp(0), 0, &session_id(), &open)
            .expect("a fresh valid request validates directly");
        assert_eq!(validated.key().as_str(), "fresh-key");
    }
}
