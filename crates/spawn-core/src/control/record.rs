//! The [`ControlRecord`] ADT (78 variants) and its compatible reading.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::backup_drill_records::{BackupDrillRecord, BackupDrilledControllersRecord};
use super::backup_records::{
    BackupBundledRecord, BackupDumpedRecord, BackupStoredRecord, BackupVerifiedRecord,
};
use super::coord_records::{DecisionRecordedRecord, TaskContractedRecord, TaskDriftedRecord};
use super::follow_up_records::{FollowUpCancelledRecord, FollowUpSetRecord, FollowUpToldRecord};
use super::host_records::{
    AdmissionAdmittedRecord, AdmissionWaitingRecord, AlertClearedRecord, AlertFiredRecord,
    AlertJudgedRecord, AlertUpdatedRecord, DeployFinishedRecord, ExecutionClearedRecord,
    ExecutionInterruptedRecord, HostCoreLinesRecord, HostDiskRecord, HostEnvelopeRecord,
    HostGcRecord, HostJudgeRecord, HostLoopStartedRecord, HostMessagesMarkedRecord,
    HostStorageBytesRecord, HostStorageRecord, IntegratorDrainRecord, IntegratorStartedRecord,
    SelfHealTriggeredRecord,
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

tagged_record_enum! {
    kind: ControlRecordKind (78),
    record: ControlRecord,
    variants: {
        MissionAdded("mission.added") => MissionAddedRecord,
        MissionConfigured("mission.configured") => MissionConfiguredRecord,
        MissionClosed("mission.closed") => MissionClosedRecord,
        MissionHalted("mission.halted") => Box<MissionHaltedRecord>,
        MissionResumed("mission.resumed") => MissionResumedRecord,
        MissionPaused("mission.paused") => MissionPausedRecord,
        MissionUnpaused("mission.unpaused") => MissionUnpausedRecord,
        TaskAssigned("task.assigned") => Box<TaskAssignedRecord>,
        TaskDelivered("task.delivered") => TaskDeliveredRecord,
        TaskReported("task.reported") => TaskReportedRecord,
        TaskReportUnfinished("task.report_unfinished") => Box<TaskReportUnfinishedRecord>,
        TaskForkFailed("task.fork_failed") => TaskForkFailedRecord,
        TaskReviewed("task.reviewed") => TaskReviewedRecord,
        TaskRerouted("task.rerouted") => Box<TaskReroutedRecord>,
        TaskRestarted("task.restarted") => Box<TaskRestartedRecord>,
        TaskCancelled("task.cancelled") => Box<TaskCancelledRecord>,
        TaskStolen("task.stolen") => Box<TaskStolenRecord>,
        TaskAborted("task.aborted") => TaskAbortedRecord,
        TaskOverBudget("task.over_budget") => Box<TaskOverBudgetRecord>,
        TaskGated("task.gated") => Box<TaskGatedRecord>,
        TaskShadowGated("task.shadow_gated") => Box<TaskShadowGatedRecord>,
        TaskHeld("task.held") => TaskHeldRecord,
        TaskReleased("task.released") => TaskReleasedRecord,
        TaskLanded("task.landed") => Box<TaskLandedRecord>,
        TaskContracted("task.contracted") => Box<TaskContractedRecord>,
        TaskDrifted("task.drifted") => Box<TaskDriftedRecord>,
        DecisionRecorded("decision.recorded") => Box<DecisionRecordedRecord>,
        ResidentProposed("resident.proposed") => ResidentProposedRecord,
        ResidentApproved("resident.approved") => ResidentNamedRecord,
        ResidentRetired("resident.retired") => ResidentNamedRecord,
        ObjectiveSolved("objective.solved") => Box<ObjectiveSolvedRecord>,
        ObjectiveVerified("objective.verified") => ObjectiveVerifiedRecord,
        ObjectiveRetired("objective.retired") => ObjectiveRetiredRecord,
        SourceMoved("source.moved") => Box<SourceMovedRecord>,
        SourceHeld("source.held") => Box<SourceHeldRecord>,
        SourceReleased("source.released") => SourceReleasedRecord,
        SourceHoldExpired("source.hold_expired") => SourceHoldExpiredRecord,
        SourcePushRequested("source.push_requested") => Box<SourcePushRequestedRecord>,
        SourcePushRefused("source.push_refused") => Box<SourcePushRefusedRecord>,
        SourcePushNoVerdict("source.push_no_verdict") => SourcePushNoVerdictRecord,
        SourceMainRed("source.main_red") => Box<SourceMainRedRecord>,
        SourceMainProbe("source.main_probe") => SourceMainProbeRecord,
        SourceMainGreen("source.main_green") => Box<SourceMainGreenRecord>,
        IntegratorStarted("integrator.started") => Box<IntegratorStartedRecord>,
        IntegratorDraining("integrator.draining") => IntegratorDrainRecord,
        IntegratorDrained("integrator.drained") => IntegratorDrainRecord,
        IntegratorDrainExpired("integrator.drain_expired") => IntegratorDrainRecord,
        HostDisk("host.disk") => Box<HostDiskRecord>,
        HostEnvelope("host.envelope") => Box<HostEnvelopeRecord>,
        AdmissionWaiting("admission.waiting") => Box<AdmissionWaitingRecord>,
        AdmissionAdmitted("admission.admitted") => Box<AdmissionAdmittedRecord>,
        HostStorage("host.storage") => HostStorageRecord,
        HostCoreLines("host.core_lines") => HostCoreLinesRecord,
        HostStorageBytes("host.storage_bytes") => HostStorageBytesRecord,
        HostJudge("host.judge") => Box<HostJudgeRecord>,
        HostGc("host.gc") => Box<HostGcRecord>,
        HostMessagesMarked("host.messages_marked") => HostMessagesMarkedRecord,
        HostLoopStarted("host.loop_started") => HostLoopStartedRecord,
        SelfHealTriggered("self_heal.triggered") => SelfHealTriggeredRecord,
        ExecutionInterrupted("execution.interrupted") => Box<ExecutionInterruptedRecord>,
        ExecutionCleared("execution.cleared") => ExecutionClearedRecord,
        AlertFired("alert.fired") => Box<AlertFiredRecord>,
        AlertUpdated("alert.updated") => Box<AlertUpdatedRecord>,
        AlertJudged("alert.judged") => AlertJudgedRecord,
        AlertCleared("alert.cleared") => Box<AlertClearedRecord>,
        DeployFinished("deploy.finished") => DeployFinishedRecord,
        BackupDumped("backup.dumped") => Box<BackupDumpedRecord>,
        BackupBundled("backup.bundled") => Box<BackupBundledRecord>,
        BackupVerified("backup.verified") => Box<BackupVerifiedRecord>,
        BackupStored("backup.stored") => Box<BackupStoredRecord>,
        BackupDrilledTranscripts("backup.drilled.transcripts") => Box<BackupDrillRecord>,
        BackupDrilledMissions("backup.drilled.missions") => Box<BackupDrillRecord>,
        BackupDrilledControllers("backup.drilled.controllers") => Box<BackupDrilledControllersRecord>,
        BackupDrilledSync("backup.drilled.sync") => Box<BackupDrillRecord>,
        LegacyImported("legacy.imported") => LegacyImportedRecord,
        FollowUpSet("follow_up.set") => FollowUpSetRecord,
        FollowUpCancelled("follow_up.cancelled") => FollowUpCancelledRecord,
        FollowUpTold("follow_up.told") => FollowUpToldRecord,
    }
}

impl_display_as_str!(ControlRecordKind);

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
