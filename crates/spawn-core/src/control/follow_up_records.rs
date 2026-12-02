//! Payloads for the follow-up ledger control records (issue #417, epic #426).
//!
//! These three records are the control-log face of the canonical follow-up
//! ADT in [`crate::follow_up`]: `follow_up.set` creates one durable row,
//! `follow_up.cancelled` closes it early, and `follow_up.told` records the
//! one delivery of the reminder to its owner. Every domain bound is reused
//! from the validated newtypes (`FollowUpId`, `SessionId`, `FollowUpKey`,
//! `FollowUpNote`, `Timestamp`, `CommandId`), so the record layer duplicates
//! no bounds; the strict validator only adds the closed-schema extra-field
//! refusal and the non-blank actor strings.
//!
//! The SQL side is the 1:1 isomorphism: `spawn_follow_ups` columns carry the
//! same shapes and `spawn_control_apply` folds these three kinds into it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::follow_up::{FollowUpId, FollowUpKey, FollowUpNote};
use crate::id::{CommandId, SessionId};
use crate::time::Timestamp;

/// Payload for `follow_up.set`: one follow-up created for a session.
///
/// The `id` is the store-assigned positive id carried in the record itself
/// (the `spawn_follow_ups.id` sequence value), so live apply and full-log
/// refold insert the identical primary key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FollowUpSetRecord {
    /// Store-assigned positive follow-up id.
    pub id: FollowUpId,
    /// The session the follow-up names (`session_<body>`).
    pub session_id: SessionId,
    /// Caller-chosen idempotency key, unique within the session.
    pub key: FollowUpKey,
    /// Absolute due instant in epoch milliseconds.
    pub due_ms: Timestamp,
    /// The validated, credential-redacted single-line note.
    ///
    /// Control-log records can be written by a direct restricted-SQL call
    /// that stored a raw note satisfying the table CHECKs but expanding
    /// under redaction; deserialization therefore runs the same shared
    /// stored-note recovery as the PostgreSQL row reads
    /// ([`crate::follow_up::decode_stored_note`], issue #435) instead of the
    /// strict request-time constructor, so the control face and the table
    /// face recover one identical note and genuine corruption still fails.
    #[serde(deserialize_with = "crate::follow_up::deserialize_stored_note")]
    pub note: FollowUpNote,
    /// Who created the follow-up (`human` for the owner path,
    /// `spawn_supervisor` for the supervisor login).
    pub set_by: String,
    /// Forward-compatible extra JSON fields; rejected by strict parsing.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `follow_up.cancelled`: an open follow-up closed before it
/// was told.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FollowUpCancelledRecord {
    /// The follow-up id being cancelled.
    pub id: FollowUpId,
    /// Who cancelled it (`human` or `spawn_supervisor`).
    pub by: String,
    /// Forward-compatible extra JSON fields; rejected by strict parsing.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Payload for `follow_up.told`: the dispatcher delivered the reminder once,
/// bound to the command that carried the tell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FollowUpToldRecord {
    /// The follow-up id that was told.
    pub id: FollowUpId,
    /// The store-assigned command that delivered the tell.
    pub command_id: CommandId,
    /// Forward-compatible extra JSON fields; rejected by strict parsing.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}
