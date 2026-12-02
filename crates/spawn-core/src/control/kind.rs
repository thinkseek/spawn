//! The wire kind of every [`ControlRecord`](super::ControlRecord) variant
//! ([`ControlRecordKind`]).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Discriminant for every `control.recorded` variant handled by
/// `spawn_control_apply`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ControlRecordKind {
    /// `mission.added` record.
    MissionAdded,
    /// `mission.configured` record.
    MissionConfigured,
    /// `mission.closed` record.
    MissionClosed,
    /// `mission.halted` record.
    MissionHalted,
    /// `mission.resumed` record.
    MissionResumed,
    /// `mission.paused` record.
    MissionPaused,
    /// `mission.unpaused` record.
    MissionUnpaused,
    /// `task.assigned` record.
    TaskAssigned,
    /// `task.delivered` record.
    TaskDelivered,
    /// `task.reported` record.
    TaskReported,
    /// `task.report_unfinished` record.
    TaskReportUnfinished,
    /// `task.fork_failed` record.
    TaskForkFailed,
    /// `task.reviewed` record.
    TaskReviewed,
    /// `task.rerouted` record.
    TaskRerouted,
    /// `task.restarted` record.
    TaskRestarted,
    /// `task.cancelled` record.
    TaskCancelled,
    /// `task.stolen` record.
    TaskStolen,
    /// `task.aborted` record.
    TaskAborted,
    /// `task.over_budget` record.
    TaskOverBudget,
    /// `task.gated` record.
    TaskGated,
    /// `task.shadow_gated` record.
    TaskShadowGated,
    /// `task.held` record.
    TaskHeld,
    /// `task.released` record.
    TaskReleased,
    /// `task.landed` record.
    TaskLanded,
    /// `task.contracted` record.
    TaskContracted,
    /// `task.drifted` record.
    TaskDrifted,
    /// `decision.recorded` record.
    DecisionRecorded,
    /// `resident.proposed` record.
    ResidentProposed,
    /// `resident.approved` record.
    ResidentApproved,
    /// `resident.retired` record.
    ResidentRetired,
    /// `objective.solved` record.
    ObjectiveSolved,
    /// `objective.verified` record.
    ObjectiveVerified,
    /// `objective.retired` record.
    ObjectiveRetired,
    /// `source.moved` record.
    SourceMoved,
    /// `source.held` record.
    SourceHeld,
    /// `source.released` record.
    SourceReleased,
    /// `source.hold_expired` record.
    SourceHoldExpired,
    /// `source.push_requested` record.
    SourcePushRequested,
    /// `source.push_refused` record.
    SourcePushRefused,
    /// `source.push_no_verdict` record.
    SourcePushNoVerdict,
    /// `source.main_red` record.
    SourceMainRed,
    /// `source.main_probe` record.
    SourceMainProbe,
    /// `source.main_green` record.
    SourceMainGreen,
    /// `integrator.started` record.
    IntegratorStarted,
    /// `integrator.draining` record.
    IntegratorDraining,
    /// `integrator.drained` record.
    IntegratorDrained,
    /// `integrator.drain_expired` record.
    IntegratorDrainExpired,
    /// `host.disk` record.
    HostDisk,
    /// `host.storage` record.
    HostStorage,
    /// `host.core_lines` record.
    HostCoreLines,
    /// `host.storage_bytes` record.
    HostStorageBytes,
    /// `host.judge` record.
    HostJudge,
    /// `host.gc` record.
    HostGc,
    /// `host.messages_marked` record.
    HostMessagesMarked,
    /// `host.loop_started` record.
    HostLoopStarted,
    /// `execution.interrupted` record.
    ExecutionInterrupted,
    /// `execution.cleared` record.
    ExecutionCleared,
    /// `alert.fired` record.
    AlertFired,
    /// `alert.updated` record.
    AlertUpdated,
    /// `alert.judged` record.
    AlertJudged,
    /// `alert.cleared` record.
    AlertCleared,
    /// `deploy.finished` record.
    DeployFinished,
    /// `backup.dumped` record.
    BackupDumped,
    /// `backup.bundled` record.
    BackupBundled,
    /// `backup.verified` record.
    BackupVerified,
    /// `backup.stored` record.
    BackupStored,
    /// `backup.drilled.transcripts` record.
    BackupDrilledTranscripts,
    /// `backup.drilled.missions` record.
    BackupDrilledMissions,
    /// `backup.drilled.controllers` record.
    BackupDrilledControllers,
    /// `backup.drilled.sync` record.
    BackupDrilledSync,
    /// `legacy.imported` record.
    LegacyImported,
    /// `follow_up.set` record.
    FollowUpSet,
    /// `follow_up.cancelled` record.
    FollowUpCancelled,
    /// `follow_up.told` record.
    FollowUpTold,
}

impl ControlRecordKind {
    /// Every `ControlRecordKind` in canonical declaration order (74 variants).
    pub const ALL: [Self; 74] = [
        Self::MissionAdded,
        Self::MissionConfigured,
        Self::MissionClosed,
        Self::MissionHalted,
        Self::MissionResumed,
        Self::MissionPaused,
        Self::MissionUnpaused,
        Self::TaskAssigned,
        Self::TaskDelivered,
        Self::TaskReported,
        Self::TaskReportUnfinished,
        Self::TaskForkFailed,
        Self::TaskReviewed,
        Self::TaskRerouted,
        Self::TaskRestarted,
        Self::TaskCancelled,
        Self::TaskStolen,
        Self::TaskAborted,
        Self::TaskOverBudget,
        Self::TaskGated,
        Self::TaskShadowGated,
        Self::TaskHeld,
        Self::TaskReleased,
        Self::TaskLanded,
        Self::TaskContracted,
        Self::TaskDrifted,
        Self::DecisionRecorded,
        Self::ResidentProposed,
        Self::ResidentApproved,
        Self::ResidentRetired,
        Self::ObjectiveSolved,
        Self::ObjectiveVerified,
        Self::ObjectiveRetired,
        Self::SourceMoved,
        Self::SourceHeld,
        Self::SourceReleased,
        Self::SourceHoldExpired,
        Self::SourcePushRequested,
        Self::SourcePushRefused,
        Self::SourcePushNoVerdict,
        Self::SourceMainRed,
        Self::SourceMainProbe,
        Self::SourceMainGreen,
        Self::IntegratorStarted,
        Self::IntegratorDraining,
        Self::IntegratorDrained,
        Self::IntegratorDrainExpired,
        Self::HostDisk,
        Self::HostStorage,
        Self::HostCoreLines,
        Self::HostStorageBytes,
        Self::HostJudge,
        Self::HostGc,
        Self::HostMessagesMarked,
        Self::HostLoopStarted,
        Self::ExecutionInterrupted,
        Self::ExecutionCleared,
        Self::AlertFired,
        Self::AlertUpdated,
        Self::AlertJudged,
        Self::AlertCleared,
        Self::DeployFinished,
        Self::BackupDumped,
        Self::BackupBundled,
        Self::BackupVerified,
        Self::BackupStored,
        Self::BackupDrilledTranscripts,
        Self::BackupDrilledMissions,
        Self::BackupDrilledControllers,
        Self::BackupDrilledSync,
        Self::LegacyImported,
        Self::FollowUpSet,
        Self::FollowUpCancelled,
        Self::FollowUpTold,
    ];

    /// Exact SQL `'type'` wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissionAdded => "mission.added",
            Self::MissionConfigured => "mission.configured",
            Self::MissionClosed => "mission.closed",
            Self::MissionHalted => "mission.halted",
            Self::MissionResumed => "mission.resumed",
            Self::MissionPaused => "mission.paused",
            Self::MissionUnpaused => "mission.unpaused",
            Self::TaskAssigned => "task.assigned",
            Self::TaskDelivered => "task.delivered",
            Self::TaskReported => "task.reported",
            Self::TaskReportUnfinished => "task.report_unfinished",
            Self::TaskForkFailed => "task.fork_failed",
            Self::TaskReviewed => "task.reviewed",
            Self::TaskRerouted => "task.rerouted",
            Self::TaskRestarted => "task.restarted",
            Self::TaskCancelled => "task.cancelled",
            Self::TaskStolen => "task.stolen",
            Self::TaskAborted => "task.aborted",
            Self::TaskOverBudget => "task.over_budget",
            Self::TaskGated => "task.gated",
            Self::TaskShadowGated => "task.shadow_gated",
            Self::TaskHeld => "task.held",
            Self::TaskReleased => "task.released",
            Self::TaskLanded => "task.landed",
            Self::TaskContracted => "task.contracted",
            Self::TaskDrifted => "task.drifted",
            Self::DecisionRecorded => "decision.recorded",
            Self::ResidentProposed => "resident.proposed",
            Self::ResidentApproved => "resident.approved",
            Self::ResidentRetired => "resident.retired",
            Self::ObjectiveSolved => "objective.solved",
            Self::ObjectiveVerified => "objective.verified",
            Self::ObjectiveRetired => "objective.retired",
            Self::SourceMoved => "source.moved",
            Self::SourceHeld => "source.held",
            Self::SourceReleased => "source.released",
            Self::SourceHoldExpired => "source.hold_expired",
            Self::SourcePushRequested => "source.push_requested",
            Self::SourcePushRefused => "source.push_refused",
            Self::SourcePushNoVerdict => "source.push_no_verdict",
            Self::SourceMainRed => "source.main_red",
            Self::SourceMainProbe => "source.main_probe",
            Self::SourceMainGreen => "source.main_green",
            Self::IntegratorStarted => "integrator.started",
            Self::IntegratorDraining => "integrator.draining",
            Self::IntegratorDrained => "integrator.drained",
            Self::IntegratorDrainExpired => "integrator.drain_expired",
            Self::HostDisk => "host.disk",
            Self::HostStorage => "host.storage",
            Self::HostCoreLines => "host.core_lines",
            Self::HostStorageBytes => "host.storage_bytes",
            Self::HostJudge => "host.judge",
            Self::HostGc => "host.gc",
            Self::HostMessagesMarked => "host.messages_marked",
            Self::HostLoopStarted => "host.loop_started",
            Self::ExecutionInterrupted => "execution.interrupted",
            Self::ExecutionCleared => "execution.cleared",
            Self::AlertFired => "alert.fired",
            Self::AlertUpdated => "alert.updated",
            Self::AlertJudged => "alert.judged",
            Self::AlertCleared => "alert.cleared",
            Self::DeployFinished => "deploy.finished",
            Self::BackupDumped => "backup.dumped",
            Self::BackupBundled => "backup.bundled",
            Self::BackupVerified => "backup.verified",
            Self::BackupStored => "backup.stored",
            Self::BackupDrilledTranscripts => "backup.drilled.transcripts",
            Self::BackupDrilledMissions => "backup.drilled.missions",
            Self::BackupDrilledControllers => "backup.drilled.controllers",
            Self::BackupDrilledSync => "backup.drilled.sync",
            Self::LegacyImported => "legacy.imported",
            Self::FollowUpSet => "follow_up.set",
            Self::FollowUpCancelled => "follow_up.cancelled",
            Self::FollowUpTold => "follow_up.told",
        }
    }

    /// Parse a SQL `'type'` wire name.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

impl fmt::Display for ControlRecordKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
