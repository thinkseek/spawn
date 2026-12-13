//! Strongly-typed `ControlRecord` ADT, strict/compatible parsers, and the
//! pure RSI Episode Replay engine over `session_control` records.
//!
//! SQL (`crates/spawn-postgres/sql/schema.sql`) is the source of truth:
//! - [`ControlRecord`] covers every `control.recorded` `'type'` folded or
//!   accepted by `spawn_control_apply` / `spawn_control_record` (74 variants),
//!   the coordination records of [`crate::coord`] among them
//!   (`task.contracted`, `task.drifted`, `decision.recorded`), and the
//!   follow-up ledger records (`follow_up.set`, `follow_up.cancelled`,
//!   `follow_up.told`, issue #417).
//! - [`GradingRecord`] covers every `grading.recorded` `'type'` folded by
//!   `spawn_grading_apply` / `spawn_grading_record` (`preset.*`, 6 variants).
//! - Spawn's restore drills are emitted under `backup.drilled.*`; there are no
//!   separate `restore.*` event types in `schema.sql`.
//!
//! `spawn-postgres` pins [`ControlRecord::ALL_KINDS`] and
//! [`GradingRecord::ALL_KINDS`] bidirectionally against `sql/schema.sql` in
//! `crates/spawn-postgres/tests/control_records.rs`.
//!
//! [`ReplayState`] is the replay's fold; it can be checkpointed after any
//! record and resumed from there with the rest of the stream.
//!
//! This module performs no IO and uses zero `unsafe` code.

mod backup_drill_records;
mod backup_records;
mod coord_records;
mod episode;
mod episode_parts;
mod episode_read;
mod episode_views;
mod error;
mod follow_up_records;
mod grading;
mod host_records;
mod kind;
mod legacy_records;
mod mission_records;
mod record;
mod record_wire;
mod replay;
mod replay_checkpoint;
mod replay_legacy;
mod replay_state;
mod replay_tasks;
mod source_records;
mod task_assigned;
mod task_gated;
mod task_records;
mod task_reported;
mod validate;
mod vocab;
mod wire;

#[cfg(test)]
mod tests;

pub use backup_drill_records::{
    BackupDrillRecord, BackupDrilledControllersRecord, ControllersDrillOutcome, DrillOutcome,
};
pub use backup_records::{
    BackupBundledRecord, BackupDumpedRecord, BackupStoredRecord, BackupVerifiedRecord,
};
pub use coord_records::{DecisionRecordedRecord, TaskContractedRecord, TaskDriftedRecord};
pub use episode::{TaskEpisode, TaskEpisodeView};
pub use episode_parts::{
    EpisodeObjective, EpisodeOutcome, EpisodePredecessor, EpisodeRouting, EpisodeStage,
    GateSyncPoint, InFlightState, ReviewSyncPoint,
};
pub use episode_views::{
    EpisodeClosedAt, EpisodeClosure, EpisodeDelivery, EpisodeGate, EpisodeLifecycle, EpisodeReport,
};
pub use error::ControlRecordError;
pub use follow_up_records::{FollowUpCancelledRecord, FollowUpSetRecord, FollowUpToldRecord};
pub use grading::{
    GradingRecord, GradingRecordKind, PresetCoolingRecord, PresetGradeLockedRecord,
    PresetOnboardedRecord, PresetRegisteredRecord, PresetRegradedRecord, PresetStateChangedRecord,
};
pub use host_records::{
    AlertClearedRecord, AlertFiredRecord, AlertJudgedRecord, AlertUpdatedRecord,
    DeployFinishedRecord, ExecutionClearedRecord, ExecutionInterruptedRecord, HostCoreLinesRecord,
    HostDiskRecord, HostGcRecord, HostJudgeRecord, HostLoopStartedRecord, HostMessagesMarkedRecord,
    HostStorageBytesRecord, HostStorageRecord, IntegratorDrainRecord, IntegratorStartedRecord,
    ProcessAncestor,
};
pub use kind::ControlRecordKind;
pub use legacy_records::{LegacyImportedRecord, LegacyTable};
pub use mission_records::{
    MissionAddedRecord, MissionClosedRecord, MissionConfiguredRecord, MissionHaltedRecord,
    MissionPausedRecord, MissionResumedRecord, MissionUnpausedRecord, ObjectiveRetiredRecord,
    ObjectiveSolvedRecord, ObjectiveVerifiedRecord, ResidentNamedRecord, ResidentProposedRecord,
};
pub use record::{CompatControlRecord, ControlRecord};
pub use record_wire::control_kind_set;
pub use replay::replay_task_episodes;
pub use replay_checkpoint::ReplayCheckpointError;
pub use replay_state::ReplayState;
pub use source_records::{
    SourceHeldRecord, SourceHoldExpiredRecord, SourceMainGreenRecord, SourceMainProbeRecord,
    SourceMainRedRecord, SourceMovedRecord, SourcePushNoVerdictRecord, SourcePushRefusedRecord,
    SourcePushRequestedRecord, SourceReleasedRecord,
};
pub use task_assigned::{TaskAssignedRecord, TaskOrigin};
pub use task_gated::{GateOutcome, HostRetry, TaskGatedRecord};
pub use task_records::{
    TaskAbortedRecord, TaskCancelledRecord, TaskDeliveredRecord, TaskDelivery,
    TaskForkFailedRecord, TaskHeldRecord, TaskLandedRecord, TaskOverBudgetRecord,
    TaskReleasedRecord, TaskReportUnfinishedRecord, TaskReroutedRecord, TaskRestartedRecord,
    TaskReviewedRecord, TaskShadowGatedRecord, TaskStolenRecord, remote_restart_reset_state,
};
pub use task_reported::{ReportBody, TaskReportedRecord};
pub use vocab::{
    AcceptMode, AlertVerdict, BackupArea, DeployBy, GateVerdict, GateVerdictClass, HostDiskState,
    HostJudgeState, InterruptionCause, MissionCloseState, ObjectiveRetireKind, RecoveryPath,
    TaskKind, VerificationResult,
};
pub use wire::GradeWire;
