//! The coordination payloads of [`ControlRecord`](super::ControlRecord).

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use crate::coord::{
    Canonical, DecisionRecord, DriftAction, DriftCause, DriftRecord, Sha256, TaskContract,
};

record_struct! {
    /// Payload for `task.contracted`.
    pub struct TaskContractedRecord {
        id: i64,
        revision: u32,
        digest: Sha256,
        contract: TaskContract,
    }
}

impl TaskContractedRecord {
    /// Refuses a record whose header is not its contract's.
    pub fn check(&self) -> Result<(), ControlRecordError> {
        let kind = ControlRecordKind::TaskContracted.as_str();
        if self.contract.task != self.id || self.contract.revision != self.revision {
            return Err(invariant_err(
                kind,
                format!(
                    "the contract binds task {} revision {}, not task {} revision {}",
                    self.contract.task, self.contract.revision, self.id, self.revision
                ),
            ));
        }
        if self.revision == 0 {
            return Err(invariant_err(kind, "contract revisions start at 1"));
        }
        check_digest(kind, "contract", &self.contract, self.digest)
    }
}

record_struct! {
    /// Payload for `task.drifted`.
    pub struct TaskDriftedRecord {
        id: i64,
        contract: Sha256,
        cause: DriftCause,
        action: DriftAction,
    }
}

impl TaskDriftedRecord {
    /// The drift as its `spawn-context-v1` record.
    pub fn drift(&self) -> DriftRecord {
        DriftRecord {
            task: self.id,
            contract: self.contract,
            cause: self.cause.clone(),
            action: self.action.clone(),
        }
    }

    /// Refuses a drift whose `spawn-context-v1` record cannot be canonically encoded.
    pub fn check(&self) -> Result<(), ControlRecordError> {
        self.drift().encode().map(drop).map_err(|error| {
            invariant_err(
                ControlRecordKind::TaskDrifted.as_str(),
                format!("the drift has no canonical bytes: {error}"),
            )
        })
    }
}

record_struct! {
    /// Payload for `decision.recorded`.
    pub struct DecisionRecordedRecord {
        digest: Sha256,
        decision: DecisionRecord,
    }
}

impl DecisionRecordedRecord {
    /// Refuses a record whose digest is not its decision's.
    pub fn check(&self) -> Result<(), ControlRecordError> {
        check_digest(
            ControlRecordKind::DecisionRecorded.as_str(),
            "decision",
            &self.decision,
            self.digest,
        )
    }
}

pub(super) fn check_digest<R: Canonical>(
    kind: &str,
    what: &str,
    record: &R,
    digest: Sha256,
) -> Result<(), ControlRecordError> {
    let actual = record
        .digest()
        .map_err(|error| invariant_err(kind, format!("the {what} has no digest: {error}")))?;
    if actual == digest {
        Ok(())
    } else {
        Err(invariant_err(
            kind,
            format!("{digest} is not the digest of the {what} ({actual})"),
        ))
    }
}
