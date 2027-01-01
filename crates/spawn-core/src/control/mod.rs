//! Strongly-typed `ControlRecord` ADT, strict/compatible parsers, and the

macro_rules! record_struct {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            $($field:tt)*
        }
    ) => {
        record_struct!(@build [$(#[$meta])*] $name [] $($field)*);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*]) => {
        #[derive(Debug, Clone, PartialEq, ::serde::Serialize, ::serde::Deserialize)]
        $($meta)*
        pub struct $name {
            $($out)*
            /// Forward-compatible extra JSON fields.
            #[serde(flatten, default, skip_serializing_if = "::std::collections::BTreeMap::is_empty")]
            pub extra: ::std::collections::BTreeMap<String, ::serde_json::Value>,
        }
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] opt $f:ident : $t:ty $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("Optional `", stringify!($f), "` field.")]
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub $f: Option<$t>,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] opt_null $f:ident : $t:ty $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("Optional `", stringify!($f), "` field.")]
            #[serde(default)]
            pub $f: Option<$t>,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] flag $f:ident $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("Boolean `", stringify!($f), "` flag.")]
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            pub $f: bool,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] vec $f:ident : $t:ty $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("`", stringify!($f), "` items.")]
            #[serde(default)]
            pub $f: Vec<$t>,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] vec_opt $f:ident : $t:ty $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("Optional `", stringify!($f), "` items.")]
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            pub $f: Vec<$t>,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] opt_i64s $f:ident $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("Optional `", stringify!($f), "` IDs.")]
            #[serde(default, deserialize_with = "super::wire::deserialize_opt_vec_i64", skip_serializing_if = "Option::is_none")]
            pub $f: Option<Vec<i64>>,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] opt_grade $f:ident $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("Optional `", stringify!($f), "` grade.")]
            #[serde(default, deserialize_with = "super::wire::deserialize_opt_grade_wire", skip_serializing_if = "Option::is_none")]
            pub $f: Option<super::wire::GradeWire>,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] opt_grade_null $f:ident $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("Optional `", stringify!($f), "` grade.")]
            #[serde(default, deserialize_with = "super::wire::deserialize_opt_grade_wire")]
            pub $f: Option<super::wire::GradeWire>,
        ] $($($rest)*)?);
    };
    (@build [$($meta:tt)*] $name:ident [$($out:tt)*] $(#[$a:meta])* $f:ident : $t:ty $(, $($rest:tt)*)?) => {
        record_struct!(@build [$($meta)*] $name [
            $($out)*
            #[doc = concat!("`", stringify!($f), "` field.")]
            $(#[$a])*
            pub $f: $t,
        ] $($($rest)*)?);
    };
}

macro_rules! tagged_record_enum {
    (
        kind: $kind:ident ($count:expr),
        record: $rec:ident,
        variants: {
            $($var:ident ($wire:literal) => $payload:ty),+ $(,)?
        }
    ) => {
        /// Discriminant for every tagged record variant.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, ::serde::Serialize, ::serde::Deserialize)]
        pub enum $kind {
            $(
                #[doc = concat!("`", $wire, "` record.")]
                $var,
            )+
        }
        impl $kind {
            /// Every variant in canonical declaration order.
            pub const ALL: [Self; $count] = [$(Self::$var,)+];
            /// Exact SQL `'type'` wire name.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var => $wire,)+ }
            }
            /// Parse a SQL `'type'` wire name.
            #[must_use]
            pub fn parse(raw: &str) -> Option<Self> {
                match raw { $($wire => Some(Self::$var),)+ _ => None }
            }
        }
        /// Strongly-typed tagged record ADT.
        #[derive(Debug, Clone, PartialEq, ::serde::Serialize, ::serde::Deserialize)]
        #[serde(tag = "type")]
        pub enum $rec {
            $(
                #[doc = concat!("`", $wire, "` record.")]
                #[serde(rename = $wire)]
                $var($payload),
            )+
        }
        impl $rec {
            /// Every `'type'` wire name, pinned against `schema.sql`.
            pub const ALL_KINDS: &'static [&'static str] = &[$($wire,)+];
            /// Strong kind enum for this record.
            #[must_use]
            pub const fn kind(&self) -> $kind {
                match self { $(Self::$var(_) => $kind::$var,)+ }
            }
            pub(super) const fn kind_str(&self) -> &'static str {
                self.kind().as_str()
            }
        }
    };
}

mod backup_drill_records;
mod backup_records;
mod coord_records;
mod episode;
mod episode_parts;
mod episode_read;
mod episode_views;
mod error;
mod experiment_ledger;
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
pub use experiment_ledger::{
    EXPERIMENT_LEDGER_SCHEMA, ExperimentEntry, ExperimentLedger, ExperimentVerdict,
    MAX_LEDGER_ENTRIES,
};
pub use follow_up_records::{FollowUpCancelledRecord, FollowUpSetRecord, FollowUpToldRecord};
pub use grading::{
    GradingRecord, GradingRecordKind, PresetCoolingRecord, PresetGradeLockedRecord,
    PresetOnboardedRecord, PresetRegisteredRecord, PresetRegradedRecord, PresetStateChangedRecord,
    PresetUrgencyChangedRecord,
};
pub use host_records::{
    AdmissionAdmittedRecord, AdmissionWaitingRecord, AlertClearedRecord, AlertFiredRecord,
    AlertJudgedRecord, AlertUpdatedRecord, DeployFinishedRecord, ExecutionClearedRecord,
    ExecutionInterruptedRecord, HostCoreLinesRecord, HostDiskRecord, HostEnvelopeRecord,
    HostGcRecord, HostJudgeRecord, HostLoopStartedRecord, HostMessagesMarkedRecord,
    HostStorageBytesRecord, HostStorageRecord, IntegratorDrainRecord, IntegratorStartedRecord,
    ProcessAncestor, SelfHealTriggeredRecord,
};
pub use kind::ControlRecordKind;
pub use legacy_records::{LegacyImportedRecord, LegacyTable};
pub use mission_records::{
    MissionAddedRecord, MissionClosedRecord, MissionConfiguredRecord, MissionHaltedRecord,
    MissionPausedRecord, MissionResumedRecord, MissionUnpausedRecord, ObjectiveRetiredRecord,
    ObjectiveSolvedRecord, ObjectiveVerifiedRecord, ResidentNamedRecord, ResidentProposedRecord,
};
pub use record::{CompatControlRecord, ControlRecord};
pub use replay::replay_task_episodes;
pub use replay_checkpoint::ReplayCheckpointError;
pub use replay_state::ReplayState;
pub use replay_tasks::{is_gate_infra_refusal, is_non_quality_review};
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
    AcceptMode, AdmissionKind, AdmissionMeasure, AlertVerdict, BackupArea, DeployBy, GateVerdict,
    GateVerdictClass, HostDiskState, HostEnvelopeState, HostJudgeState, InterruptionCause,
    MissionCloseState, ObjectiveRetireKind, RecoveryPath, TaskKind, VerificationResult,
};
pub use wire::GradeWire;
