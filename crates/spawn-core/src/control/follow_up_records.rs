//! Payloads for the follow-up ledger control records (issue #417, epic #426).

use crate::follow_up::{FollowUpId, FollowUpKey, FollowUpNote};
use crate::id::{CommandId, SessionId};
use crate::time::Timestamp;

record_struct! {
    /// Payload for `follow_up.set`.
    pub struct FollowUpSetRecord {
        id: FollowUpId,
        session_id: SessionId,
        key: FollowUpKey,
        due_ms: Timestamp,
        #[serde(deserialize_with = "crate::follow_up::deserialize_stored_note")]
        note: FollowUpNote,
        set_by: String,
    }
}

record_struct! {
    /// Payload for `follow_up.cancelled`.
    pub struct FollowUpCancelledRecord {
        id: FollowUpId,
        by: String,
    }
}

record_struct! {
    /// Payload for `follow_up.told`.
    pub struct FollowUpToldRecord {
        id: FollowUpId,
        command_id: CommandId,
    }
}
