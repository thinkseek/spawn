//! Reading and writing a [`ControlRecord`](super::ControlRecord): its kinds,
//! the strict and compatible parsers, and the value it writes.

use std::collections::BTreeSet;

use serde_json::Value;

use super::error::ControlRecordError;
use super::kind::ControlRecordKind;
use super::record::{CompatControlRecord, ControlRecord};
use super::validate::{extract_record_type, normalize_legacy_json, validate_control_record_strict};

impl ControlRecord {
    /// Every `'type'` wire name in `ControlRecord`, pinned against `schema.sql`.
    pub const ALL_KINDS: &'static [&'static str] = &[
        "mission.added",
        "mission.configured",
        "mission.closed",
        "mission.halted",
        "mission.resumed",
        "mission.paused",
        "mission.unpaused",
        "task.assigned",
        "task.delivered",
        "task.reported",
        "task.report_unfinished",
        "task.fork_failed",
        "task.reviewed",
        "task.rerouted",
        "task.restarted",
        "task.cancelled",
        "task.stolen",
        "task.aborted",
        "task.over_budget",
        "task.gated",
        "task.shadow_gated",
        "task.held",
        "task.released",
        "task.landed",
        "task.contracted",
        "task.drifted",
        "decision.recorded",
        "resident.proposed",
        "resident.approved",
        "resident.retired",
        "objective.solved",
        "objective.verified",
        "objective.retired",
        "source.moved",
        "source.held",
        "source.released",
        "source.hold_expired",
        "source.push_requested",
        "source.push_refused",
        "source.push_no_verdict",
        "source.main_red",
        "source.main_probe",
        "source.main_green",
        "integrator.started",
        "integrator.draining",
        "integrator.drained",
        "integrator.drain_expired",
        "host.disk",
        "host.storage",
        "host.core_lines",
        "host.storage_bytes",
        "host.judge",
        "host.gc",
        "host.messages_marked",
        "host.loop_started",
        "execution.interrupted",
        "execution.cleared",
        "alert.fired",
        "alert.updated",
        "alert.judged",
        "alert.cleared",
        "deploy.finished",
        "backup.dumped",
        "backup.bundled",
        "backup.verified",
        "backup.stored",
        "backup.drilled.transcripts",
        "backup.drilled.missions",
        "backup.drilled.controllers",
        "backup.drilled.sync",
        "legacy.imported",
        "follow_up.set",
        "follow_up.cancelled",
        "follow_up.told",
    ];

    /// Strong kind enum for this record.
    pub const fn kind(&self) -> ControlRecordKind {
        match self {
            Self::MissionAdded(_) => ControlRecordKind::MissionAdded,
            Self::MissionConfigured(_) => ControlRecordKind::MissionConfigured,
            Self::MissionClosed(_) => ControlRecordKind::MissionClosed,
            Self::MissionHalted(_) => ControlRecordKind::MissionHalted,
            Self::MissionResumed(_) => ControlRecordKind::MissionResumed,
            Self::MissionPaused(_) => ControlRecordKind::MissionPaused,
            Self::MissionUnpaused(_) => ControlRecordKind::MissionUnpaused,
            Self::TaskAssigned(_) => ControlRecordKind::TaskAssigned,
            Self::TaskDelivered(_) => ControlRecordKind::TaskDelivered,
            Self::TaskReported(_) => ControlRecordKind::TaskReported,
            Self::TaskReportUnfinished(_) => ControlRecordKind::TaskReportUnfinished,
            Self::TaskForkFailed(_) => ControlRecordKind::TaskForkFailed,
            Self::TaskReviewed(_) => ControlRecordKind::TaskReviewed,
            Self::TaskRerouted(_) => ControlRecordKind::TaskRerouted,
            Self::TaskRestarted(_) => ControlRecordKind::TaskRestarted,
            Self::TaskCancelled(_) => ControlRecordKind::TaskCancelled,
            Self::TaskStolen(_) => ControlRecordKind::TaskStolen,
            Self::TaskAborted(_) => ControlRecordKind::TaskAborted,
            Self::TaskOverBudget(_) => ControlRecordKind::TaskOverBudget,
            Self::TaskGated(_) => ControlRecordKind::TaskGated,
            Self::TaskShadowGated(_) => ControlRecordKind::TaskShadowGated,
            Self::TaskHeld(_) => ControlRecordKind::TaskHeld,
            Self::TaskReleased(_) => ControlRecordKind::TaskReleased,
            Self::TaskLanded(_) => ControlRecordKind::TaskLanded,
            Self::TaskContracted(_) => ControlRecordKind::TaskContracted,
            Self::TaskDrifted(_) => ControlRecordKind::TaskDrifted,
            Self::DecisionRecorded(_) => ControlRecordKind::DecisionRecorded,
            Self::ResidentProposed(_) => ControlRecordKind::ResidentProposed,
            Self::ResidentApproved(_) => ControlRecordKind::ResidentApproved,
            Self::ResidentRetired(_) => ControlRecordKind::ResidentRetired,
            Self::ObjectiveSolved(_) => ControlRecordKind::ObjectiveSolved,
            Self::ObjectiveVerified(_) => ControlRecordKind::ObjectiveVerified,
            Self::ObjectiveRetired(_) => ControlRecordKind::ObjectiveRetired,
            Self::SourceMoved(_) => ControlRecordKind::SourceMoved,
            Self::SourceHeld(_) => ControlRecordKind::SourceHeld,
            Self::SourceReleased(_) => ControlRecordKind::SourceReleased,
            Self::SourceHoldExpired(_) => ControlRecordKind::SourceHoldExpired,
            Self::SourcePushRequested(_) => ControlRecordKind::SourcePushRequested,
            Self::SourcePushRefused(_) => ControlRecordKind::SourcePushRefused,
            Self::SourcePushNoVerdict(_) => ControlRecordKind::SourcePushNoVerdict,
            Self::SourceMainRed(_) => ControlRecordKind::SourceMainRed,
            Self::SourceMainProbe(_) => ControlRecordKind::SourceMainProbe,
            Self::SourceMainGreen(_) => ControlRecordKind::SourceMainGreen,
            Self::IntegratorStarted(_) => ControlRecordKind::IntegratorStarted,
            Self::IntegratorDraining(_) => ControlRecordKind::IntegratorDraining,
            Self::IntegratorDrained(_) => ControlRecordKind::IntegratorDrained,
            Self::IntegratorDrainExpired(_) => ControlRecordKind::IntegratorDrainExpired,
            Self::HostDisk(_) => ControlRecordKind::HostDisk,
            Self::HostStorage(_) => ControlRecordKind::HostStorage,
            Self::HostCoreLines(_) => ControlRecordKind::HostCoreLines,
            Self::HostStorageBytes(_) => ControlRecordKind::HostStorageBytes,
            Self::HostJudge(_) => ControlRecordKind::HostJudge,
            Self::HostGc(_) => ControlRecordKind::HostGc,
            Self::HostMessagesMarked(_) => ControlRecordKind::HostMessagesMarked,
            Self::HostLoopStarted(_) => ControlRecordKind::HostLoopStarted,
            Self::ExecutionInterrupted(_) => ControlRecordKind::ExecutionInterrupted,
            Self::ExecutionCleared(_) => ControlRecordKind::ExecutionCleared,
            Self::AlertFired(_) => ControlRecordKind::AlertFired,
            Self::AlertUpdated(_) => ControlRecordKind::AlertUpdated,
            Self::AlertJudged(_) => ControlRecordKind::AlertJudged,
            Self::AlertCleared(_) => ControlRecordKind::AlertCleared,
            Self::DeployFinished(_) => ControlRecordKind::DeployFinished,
            Self::BackupDumped(_) => ControlRecordKind::BackupDumped,
            Self::BackupBundled(_) => ControlRecordKind::BackupBundled,
            Self::BackupVerified(_) => ControlRecordKind::BackupVerified,
            Self::BackupStored(_) => ControlRecordKind::BackupStored,
            Self::BackupDrilledTranscripts(_) => ControlRecordKind::BackupDrilledTranscripts,
            Self::BackupDrilledMissions(_) => ControlRecordKind::BackupDrilledMissions,
            Self::BackupDrilledControllers(_) => ControlRecordKind::BackupDrilledControllers,
            Self::BackupDrilledSync(_) => ControlRecordKind::BackupDrilledSync,
            Self::LegacyImported(_) => ControlRecordKind::LegacyImported,
            Self::FollowUpSet(_) => ControlRecordKind::FollowUpSet,
            Self::FollowUpCancelled(_) => ControlRecordKind::FollowUpCancelled,
            Self::FollowUpTold(_) => ControlRecordKind::FollowUpTold,
        }
    }

    /// SQL `'type'` string for this record.
    pub(super) const fn kind_str(&self) -> &'static str {
        self.kind().as_str()
    }

    /// Deserialize a `Value` into a strongly-typed [`ControlRecord`]. Refuses
    /// any unknown `'type'` rather than silently falling back.
    pub fn from_value(value: &Value) -> Result<Self, ControlRecordError> {
        let kind = extract_record_type(value)?;
        if ControlRecordKind::parse(kind).is_none() {
            return Err(ControlRecordError::UnknownKind(kind.to_string()));
        }
        serde_json::from_value(value.clone()).map_err(|err| ControlRecordError::Deserialize {
            kind: kind.to_string(),
            message: err.to_string(),
        })
    }

    /// Parse with [`Self::from_value`] and enforce closed-schema & SQL domain
    /// invariants.
    pub fn from_value_strict(value: &Value) -> Result<Self, ControlRecordError> {
        let record = Self::from_value(value)?;
        validate_control_record_strict(&record)?;
        Ok(record)
    }

    /// Legacy- and forward-compatible parser: normalizes older string-encoded
    /// fields when decoding known types, and preserves unrecognized future
    /// `'type'` records in [`CompatControlRecord::Unknown`].
    pub fn from_value_compat(value: &Value) -> Result<CompatControlRecord, ControlRecordError> {
        let kind = extract_record_type(value)?;
        if ControlRecordKind::parse(kind).is_none() {
            return Ok(CompatControlRecord::Unknown {
                kind: kind.to_string(),
                payload: value.clone(),
            });
        }
        let normalized = normalize_legacy_json(value);
        let parsed = Self::from_value(&normalized)?;
        Ok(CompatControlRecord::Known(Box::new(parsed)))
    }

    /// Serialize to `serde_json::Value` preserving the exact wire format.
    pub fn to_value(&self) -> Result<Value, ControlRecordError> {
        serde_json::to_value(self).map_err(|err| ControlRecordError::Serialize(err.to_string()))
    }
}

/// Helper for tests & tooling verifying [`ControlRecord::ALL_KINDS`] and
/// [`ControlRecordKind::ALL`] uniqueness and bijective alignment.
pub fn control_kind_set() -> BTreeSet<&'static str> {
    ControlRecord::ALL_KINDS.iter().copied().collect()
}
