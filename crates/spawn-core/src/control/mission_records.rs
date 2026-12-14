//! Mission, resident and objective payloads of [`ControlRecord`](super::ControlRecord).

use serde_json::Value;

use super::vocab::{AcceptMode, MissionCloseState, ObjectiveRetireKind, VerificationResult};

record_struct! {
    /// Payload for `mission.added`.
    pub struct MissionAddedRecord {
        id: i64,
        text: String,
        opt origin: String,
        vec sources: String,
    }
}

record_struct! {
    /// Payload for `mission.configured`.
    pub struct MissionConfiguredRecord {
        id: i64,
        opt gate: String,
        opt accept: AcceptMode,
        opt budget: Value,
        opt objectives: Value,
        vec_opt node_labels: String,
    }
}

record_struct! {
    /// Payload for `mission.closed`.
    pub struct MissionClosedRecord {
        id: i64,
        state: MissionCloseState,
        opt summary: String,
    }
}

record_struct! {
    /// Payload for `mission.halted`.
    pub struct MissionHaltedRecord {
        id: i64,
        opt reason: String,
        opt cause: String,
        opt source: String,
        opt from: String,
        opt to: String,
        opt gone: Vec<String>,
    }
}

record_struct! {
    /// Payload for `mission.resumed`.
    pub struct MissionResumedRecord {
        id: i64,
        opt by: String,
        opt halt: i64,
        opt key: String,
    }
}

record_struct! {
    /// Payload for `mission.paused`.
    pub struct MissionPausedRecord {
        id: i64,
        opt reason: String,
    }
}

record_struct! {
    /// Payload for `mission.unpaused`.
    pub struct MissionUnpausedRecord {
        id: i64,
        opt pause_event: i64,
    }
}

record_struct! {
    /// Payload for `resident.proposed`.
    pub struct ResidentProposedRecord {
        name: String,
        charter: String,
        opt proposed_by: String,
        opt pool: String,
    }
}

record_struct! {
    /// Payload for `resident.approved` and `resident.retired`.
    pub struct ResidentNamedRecord {
        name: String,
    }
}

record_struct! {
    /// Payload for `objective.solved`.
    pub struct ObjectiveSolvedRecord {
        id: i64,
        objective: i32,
        opt task: i64,
        scenario: String,
        base: String,
        opt log: String,
    }
}

record_struct! {
    /// Payload for `objective.verified`.
    pub struct ObjectiveVerifiedRecord {
        mission: i64,
        objective: i32,
        by: String,
        how: String,
        result: VerificationResult,
    }
}

record_struct! {
    /// Payload for `objective.retired`.
    pub struct ObjectiveRetiredRecord {
        id: i64,
        objective: i32,
        kind: ObjectiveRetireKind,
        by: String,
        reason: String,
        opt caller: String,
    }
}
