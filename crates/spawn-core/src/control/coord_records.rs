//! The coordination payloads of [`ControlRecord`](super::ControlRecord): a
//! task's contract (`task.contracted`), a drift under an open task
//! (`task.drifted`) and a decision (`decision.recorded`). Each carries one
//! [`crate::coord`] record inline, as the log is its truth; where the log
//! addresses the record by digest, the payload names that digest, and the
//! strict reading checks it against the record's canonical bytes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::{ControlRecordError, invariant_err};
use super::kind::ControlRecordKind;
use crate::coord::{
    Canonical, DecisionRecord, DriftAction, DriftCause, DriftRecord, Sha256, TaskContract,
};

/// Payload for `task.contracted`: revision `revision` of task `id`'s
/// contract, written by `spawn_task_contract` under the key
/// `contract-<id>-<revision>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskContractedRecord {
    /// The contracted task.
    pub id: i64,
    /// The contract's revision, from 1.
    pub revision: u32,
    /// The digest of the contract's canonical bytes.
    pub digest: Sha256,
    /// The contract.
    pub contract: TaskContract,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

impl TaskContractedRecord {
    /// Refuses a record whose header is not its contract's: another task or
    /// revision, revision 0, or a digest of other bytes.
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

/// Payload for `task.drifted`: a [`DriftRecord`] whose `task` is the
/// record's `id`. Written by the integrator for a move of main
/// (`drift-<id>-main-<to>`) and by the dispatcher for a sibling's
/// checkpoint (`drift-<id>-sib-<event>`); folded into no table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskDriftedRecord {
    /// The open task that drifted.
    pub id: i64,
    /// The digest of the contract it works under.
    pub contract: Sha256,
    /// What moved.
    pub cause: DriftCause,
    /// What the dispatcher does.
    pub action: DriftAction,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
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

    /// Refuses a drift whose `spawn-context-v1` record is over its cap
    /// (`RECORD_CAP`): it has no canonical bytes, so nothing can address it.
    pub fn check(&self) -> Result<(), ControlRecordError> {
        self.drift().encode().map(drop).map_err(|error| {
            invariant_err(
                ControlRecordKind::TaskDrifted.as_str(),
                format!("the drift has no canonical bytes: {error}"),
            )
        })
    }
}

/// Payload for `decision.recorded`: a decision of the supervisor or the
/// owner, written by `spawn_decision_record` under `decision-<digest>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRecordedRecord {
    /// The digest of the decision's canonical bytes.
    pub digest: Sha256,
    /// The decision.
    pub decision: DecisionRecord,
    /// Forward-compatible extra JSON fields.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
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

/// Refuses `digest` unless it is `record`'s, the digest of its canonical
/// bytes; a record over its cap has no digest and is refused too.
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
