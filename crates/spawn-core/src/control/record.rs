//! The [`ControlRecord`] ADT (74 variants) and its compatible reading
//! ([`CompatControlRecord`]).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::backup_drill_records::{BackupDrillRecord, BackupDrilledControllersRecord};
use super::backup_records::{
    BackupBundledRecord, BackupDumpedRecord, BackupStoredRecord, BackupVerifiedRecord,
};
use super::coord_records::{DecisionRecordedRecord, TaskContractedRecord, TaskDriftedRecord};
use super::follow_up_records::{FollowUpCancelledRecord, FollowUpSetRecord, FollowUpToldRecord};
use super::host_records::{
    AlertClearedRecord, AlertFiredRecord, AlertJudgedRecord, AlertUpdatedRecord,
    DeployFinishedRecord, ExecutionClearedRecord, ExecutionInterruptedRecord, HostCoreLinesRecord,
    HostDiskRecord, HostGcRecord, HostJudgeRecord, HostLoopStartedRecord, HostMessagesMarkedRecord,
    HostStorageBytesRecord, HostStorageRecord, IntegratorDrainRecord, IntegratorStartedRecord,
};
use super::legacy_records::LegacyImportedRecord;
use super::mission_records::{
    MissionAddedRecord, MissionClosedRecord, MissionConfiguredRecord, MissionHaltedRecord,
    MissionPausedRecord, MissionResumedRecord, MissionUnpausedRecord, ObjectiveRetiredRecord,
    ObjectiveSolvedRecord, ObjectiveVerifiedRecord, ResidentNamedRecord, ResidentProposedRecord,
};
use super::source_records::{
    SourceHeldRecord, SourceHoldExpiredRecord, SourceMainGreenRecord, SourceMainProbeRecord,
    SourceMainRedRecord, SourceMovedRecord, SourcePushNoVerdictRecord, SourcePushRefusedRecord,
    SourcePushRequestedRecord, SourceReleasedRecord,
};
use super::task_assigned::TaskAssignedRecord;
use super::task_gated::TaskGatedRecord;
use super::task_records::{
    TaskAbortedRecord, TaskCancelledRecord, TaskDeliveredRecord, TaskForkFailedRecord,
    TaskHeldRecord, TaskLandedRecord, TaskOverBudgetRecord, TaskReleasedRecord,
    TaskReportUnfinishedRecord, TaskReroutedRecord, TaskRestartedRecord, TaskReviewedRecord,
    TaskShadowGatedRecord, TaskStolenRecord,
};
use super::task_reported::TaskReportedRecord;

/// Strongly-typed ADT covering every `control.recorded` record folded or
/// stored through `spawn_control_apply` / `spawn_control_record`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ControlRecord {
    /// `mission.added` control record.
    #[serde(rename = "mission.added")]
    MissionAdded(MissionAddedRecord),
    /// `mission.configured` control record.
    #[serde(rename = "mission.configured")]
    MissionConfigured(MissionConfiguredRecord),
    /// `mission.closed` control record.
    #[serde(rename = "mission.closed")]
    MissionClosed(MissionClosedRecord),
    /// `mission.halted` control record.
    #[serde(rename = "mission.halted")]
    MissionHalted(Box<MissionHaltedRecord>),
    /// `mission.resumed` control record.
    #[serde(rename = "mission.resumed")]
    MissionResumed(MissionResumedRecord),
    /// `mission.paused` control record.
    #[serde(rename = "mission.paused")]
    MissionPaused(MissionPausedRecord),
    /// `mission.unpaused` control record.
    #[serde(rename = "mission.unpaused")]
    MissionUnpaused(MissionUnpausedRecord),

    /// `task.assigned` control record.
    #[serde(rename = "task.assigned")]
    TaskAssigned(Box<TaskAssignedRecord>),
    /// `task.delivered` control record.
    #[serde(rename = "task.delivered")]
    TaskDelivered(TaskDeliveredRecord),
    /// `task.reported` control record.
    #[serde(rename = "task.reported")]
    TaskReported(TaskReportedRecord),
    /// `task.report_unfinished` control record.
    #[serde(rename = "task.report_unfinished")]
    TaskReportUnfinished(Box<TaskReportUnfinishedRecord>),
    /// `task.fork_failed` control record.
    #[serde(rename = "task.fork_failed")]
    TaskForkFailed(TaskForkFailedRecord),
    /// `task.reviewed` control record.
    #[serde(rename = "task.reviewed")]
    TaskReviewed(TaskReviewedRecord),
    /// `task.rerouted` control record.
    #[serde(rename = "task.rerouted")]
    TaskRerouted(Box<TaskReroutedRecord>),
    /// `task.restarted` control record.
    #[serde(rename = "task.restarted")]
    TaskRestarted(Box<TaskRestartedRecord>),
    /// `task.cancelled` control record.
    #[serde(rename = "task.cancelled")]
    TaskCancelled(Box<TaskCancelledRecord>),
    /// `task.stolen` control record.
    #[serde(rename = "task.stolen")]
    TaskStolen(Box<TaskStolenRecord>),
    /// `task.aborted` control record.
    #[serde(rename = "task.aborted")]
    TaskAborted(TaskAbortedRecord),
    /// `task.over_budget` control record.
    #[serde(rename = "task.over_budget")]
    TaskOverBudget(Box<TaskOverBudgetRecord>),
    /// `task.gated` control record.
    #[serde(rename = "task.gated")]
    TaskGated(Box<TaskGatedRecord>),
    /// `task.shadow_gated` control record.
    #[serde(rename = "task.shadow_gated")]
    TaskShadowGated(Box<TaskShadowGatedRecord>),
    /// `task.held` control record.
    #[serde(rename = "task.held")]
    TaskHeld(TaskHeldRecord),
    /// `task.released` control record.
    #[serde(rename = "task.released")]
    TaskReleased(TaskReleasedRecord),
    /// `task.landed` control record.
    #[serde(rename = "task.landed")]
    TaskLanded(Box<TaskLandedRecord>),
    /// `task.contracted` control record.
    #[serde(rename = "task.contracted")]
    TaskContracted(Box<TaskContractedRecord>),
    /// `task.drifted` control record.
    #[serde(rename = "task.drifted")]
    TaskDrifted(Box<TaskDriftedRecord>),
    /// `decision.recorded` control record.
    #[serde(rename = "decision.recorded")]
    DecisionRecorded(Box<DecisionRecordedRecord>),

    /// `resident.proposed` control record.
    #[serde(rename = "resident.proposed")]
    ResidentProposed(ResidentProposedRecord),
    /// `resident.approved` control record.
    #[serde(rename = "resident.approved")]
    ResidentApproved(ResidentNamedRecord),
    /// `resident.retired` control record.
    #[serde(rename = "resident.retired")]
    ResidentRetired(ResidentNamedRecord),

    /// `objective.solved` control record.
    #[serde(rename = "objective.solved")]
    ObjectiveSolved(Box<ObjectiveSolvedRecord>),
    /// `objective.verified` control record.
    #[serde(rename = "objective.verified")]
    ObjectiveVerified(ObjectiveVerifiedRecord),
    /// `objective.retired` control record.
    #[serde(rename = "objective.retired")]
    ObjectiveRetired(ObjectiveRetiredRecord),

    /// `source.moved` control record.
    #[serde(rename = "source.moved")]
    SourceMoved(Box<SourceMovedRecord>),
    /// `source.held` control record.
    #[serde(rename = "source.held")]
    SourceHeld(Box<SourceHeldRecord>),
    /// `source.released` control record.
    #[serde(rename = "source.released")]
    SourceReleased(SourceReleasedRecord),
    /// `source.hold_expired` control record.
    #[serde(rename = "source.hold_expired")]
    SourceHoldExpired(SourceHoldExpiredRecord),
    /// `source.push_requested` control record.
    #[serde(rename = "source.push_requested")]
    SourcePushRequested(Box<SourcePushRequestedRecord>),
    /// `source.push_refused` control record.
    #[serde(rename = "source.push_refused")]
    SourcePushRefused(Box<SourcePushRefusedRecord>),
    /// `source.push_no_verdict` control record.
    #[serde(rename = "source.push_no_verdict")]
    SourcePushNoVerdict(SourcePushNoVerdictRecord),
    /// `source.main_red` control record.
    #[serde(rename = "source.main_red")]
    SourceMainRed(Box<SourceMainRedRecord>),
    /// `source.main_probe` control record.
    #[serde(rename = "source.main_probe")]
    SourceMainProbe(SourceMainProbeRecord),
    /// `source.main_green` control record.
    #[serde(rename = "source.main_green")]
    SourceMainGreen(Box<SourceMainGreenRecord>),

    /// `integrator.started` control record.
    #[serde(rename = "integrator.started")]
    IntegratorStarted(Box<IntegratorStartedRecord>),
    /// `integrator.draining` control record.
    #[serde(rename = "integrator.draining")]
    IntegratorDraining(IntegratorDrainRecord),
    /// `integrator.drained` control record.
    #[serde(rename = "integrator.drained")]
    IntegratorDrained(IntegratorDrainRecord),
    /// `integrator.drain_expired` control record.
    #[serde(rename = "integrator.drain_expired")]
    IntegratorDrainExpired(IntegratorDrainRecord),

    /// `host.disk` control record.
    #[serde(rename = "host.disk")]
    HostDisk(Box<HostDiskRecord>),
    /// `host.storage` control record.
    #[serde(rename = "host.storage")]
    HostStorage(HostStorageRecord),
    /// `host.core_lines` control record.
    #[serde(rename = "host.core_lines")]
    HostCoreLines(HostCoreLinesRecord),
    /// `host.storage_bytes` control record.
    #[serde(rename = "host.storage_bytes")]
    HostStorageBytes(HostStorageBytesRecord),
    /// `host.judge` control record.
    #[serde(rename = "host.judge")]
    HostJudge(Box<HostJudgeRecord>),
    /// `host.gc` control record.
    #[serde(rename = "host.gc")]
    HostGc(Box<HostGcRecord>),
    /// `host.messages_marked` control record.
    #[serde(rename = "host.messages_marked")]
    HostMessagesMarked(HostMessagesMarkedRecord),
    /// `host.loop_started` control record.
    #[serde(rename = "host.loop_started")]
    HostLoopStarted(HostLoopStartedRecord),

    /// `execution.interrupted` control record.
    #[serde(rename = "execution.interrupted")]
    ExecutionInterrupted(Box<ExecutionInterruptedRecord>),
    /// `execution.cleared` control record.
    #[serde(rename = "execution.cleared")]
    ExecutionCleared(ExecutionClearedRecord),

    /// `alert.fired` control record.
    #[serde(rename = "alert.fired")]
    AlertFired(Box<AlertFiredRecord>),
    /// `alert.updated` control record.
    #[serde(rename = "alert.updated")]
    AlertUpdated(Box<AlertUpdatedRecord>),
    /// `alert.judged` control record.
    #[serde(rename = "alert.judged")]
    AlertJudged(AlertJudgedRecord),
    /// `alert.cleared` control record.
    #[serde(rename = "alert.cleared")]
    AlertCleared(Box<AlertClearedRecord>),

    /// `deploy.finished` control record.
    #[serde(rename = "deploy.finished")]
    DeployFinished(DeployFinishedRecord),

    /// `backup.dumped` control record.
    #[serde(rename = "backup.dumped")]
    BackupDumped(Box<BackupDumpedRecord>),
    /// `backup.bundled` control record.
    #[serde(rename = "backup.bundled")]
    BackupBundled(Box<BackupBundledRecord>),
    /// `backup.verified` control record.
    #[serde(rename = "backup.verified")]
    BackupVerified(Box<BackupVerifiedRecord>),
    /// `backup.stored` control record.
    #[serde(rename = "backup.stored")]
    BackupStored(Box<BackupStoredRecord>),
    /// `backup.drilled.transcripts` control record.
    #[serde(rename = "backup.drilled.transcripts")]
    BackupDrilledTranscripts(Box<BackupDrillRecord>),
    /// `backup.drilled.missions` control record.
    #[serde(rename = "backup.drilled.missions")]
    BackupDrilledMissions(Box<BackupDrillRecord>),
    /// `backup.drilled.controllers` control record.
    #[serde(rename = "backup.drilled.controllers")]
    BackupDrilledControllers(Box<BackupDrilledControllersRecord>),
    /// `backup.drilled.sync` control record.
    #[serde(rename = "backup.drilled.sync")]
    BackupDrilledSync(Box<BackupDrillRecord>),

    /// `legacy.imported` control record.
    #[serde(rename = "legacy.imported")]
    LegacyImported(LegacyImportedRecord),

    /// `follow_up.set` control record.
    #[serde(rename = "follow_up.set")]
    FollowUpSet(FollowUpSetRecord),
    /// `follow_up.cancelled` control record.
    #[serde(rename = "follow_up.cancelled")]
    FollowUpCancelled(FollowUpCancelledRecord),
    /// `follow_up.told` control record.
    #[serde(rename = "follow_up.told")]
    FollowUpTold(FollowUpToldRecord),
}

/// Legacy/forward-compatible parse result for `control.recorded` rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CompatControlRecord {
    /// Decoded known [`ControlRecord`] variant.
    Known(Box<ControlRecord>),
    /// Forward-compatible fallback carrying an unrecognized `'type'` name and raw payload.
    Unknown {
        /// Unrecognized `"type"` string.
        kind: String,
        /// Full raw JSON object payload.
        payload: Value,
    },
}
