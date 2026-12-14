//! One-shot follow-up records for the Wake-on-Record roadmap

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
pub const MAX_DELAY_MS: i64 = 90 * 24 * 60 * 60 * 1_000;

/// Maximum UTF-8 byte length of a follow-up note, both before and after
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
    pub fn resolve(self, now: Timestamp) -> Result<Timestamp, TimeError> {
        let (delay, due) = match self {
            Self::In(delay_ms) => (delay_ms, Timestamp(now.0.saturating_add(delay_ms))),
            Self::At(due_at) => (due_at.0.saturating_sub(now.0), due_at),
        };
        if delay < MIN_DELAY_MS {
            Err(TimeError::TooSoon)
        } else if delay > MAX_DELAY_MS {
            Err(TimeError::TooFar)
        } else {
            Ok(due)
        }
    }

    /// Resolve the variant to its absolute due instant without applying the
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
pub struct FollowUpId(i64);

impl FollowUpId {
    /// Validate and wrap a raw id; only strictly positive values are accepted.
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
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FollowUpKey(String);

impl FollowUpKey {
    /// Validate and wrap a raw key.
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
    #[error("follow-up note exceeds the 1024-byte limit")]
    TooLong,
}

/// The one-line, credential-redacted human note of a follow-up.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FollowUpNote(String);

impl FollowUpNote {
    /// Validate, redact and wrap a raw note.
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
        let redacted = fixed_point_redact(&raw);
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
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct StoredNoteError(pub String);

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
            FollowUpNote::new("[redacted]").map_err(|error| {
                StoredNoteError(format!("constant follow-up marker invalid: {error}"))
            })
        }
        Err(error) => Err(StoredNoteError(error.to_string())),
    }
}

/// Serde bridge for stored/control-log note fields: deserialize the raw
pub fn deserialize_stored_note<'de, D>(deserializer: D) -> Result<FollowUpNote, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    decode_stored_note(&raw).map_err(serde::de::Error::custom)
}

/// Why a follow-up create request is refused before any record is written.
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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// When the follow-up becomes due: `{"in": <delay-ms>}` or
    pub when: When,
    /// The one-line human note; credentials are redacted by validation.
    pub note: String,
    /// The caller-chosen idempotency key, unique within the session.
    pub key: String,
}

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidatedRequest {
    key: FollowUpKey,
    due_at: Timestamp,
    note: FollowUpNote,
}

impl Request {
    /// Validate the request against the caller-supplied clock and open count.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Resolution {
    /// The follow-up is still open; its due instant governs [`State::Due`].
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

impl_str_enum!(State, as_str {
    Waiting => "waiting",
    Due => "due",
    Told => "told",
    Cancelled => "cancelled",
});

impl State {
    /// All four states in canonical lifecycle order.
    pub const ALL: [Self; 4] = [Self::Waiting, Self::Due, Self::Told, Self::Cancelled];
}

impl_display_as_str!(State);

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
pub fn due(open: &[OpenFollowUp], now: Timestamp) -> Vec<&OpenFollowUp> {
    let mut due: Vec<&OpenFollowUp> = open.iter().filter(|item| item.due_at() <= now).collect();
    due.sort_by_key(|item| (item.due_at(), item.id()));
    due
}

/// Return the earliest `due_at` strictly greater than `now`, or `None` when
#[must_use]
pub fn next_due(open: &[OpenFollowUp], now: Timestamp) -> Option<Timestamp> {
    open.iter()
        .filter(|item| item.due_at() > now)
        .map(OpenFollowUp::due_at)
        .min()
}
