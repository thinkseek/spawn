//! A task's replayed episode ([`TaskEpisode`]) and its closed view
//! ([`TaskEpisodeView`]).

use serde::{Deserialize, Serialize};

use crate::mission::TaskState;

use super::episode_parts::{
    EpisodeObjective, EpisodeOutcome, EpisodePredecessor, EpisodeRouting, EpisodeStage,
    GateSyncPoint, ReviewSyncPoint,
};
use super::episode_views::{EpisodeDelivery, EpisodeGate, EpisodeLifecycle, EpisodeReport};
use super::vocab::{GateVerdict, TaskKind};
use super::wire::GradeWire;

/// Consolidated closed-set view over a [`TaskEpisode`]'s 19 coupled `Option`
/// fields; its 4 independent optional scalars (`created_by`, `engine`,
/// `model_label`, `review_note`) have no cross-field coupling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskEpisodeView<'a> {
    /// Preceding task lineage (`reissue_of`, `reassign_of`, `continues`).
    pub predecessor: Option<EpisodePredecessor>,
    /// Objective index and optional scenario (`objective`, `scenario`).
    pub objective: Option<EpisodeObjective<'a>>,
    /// Preset routing attribution (`preset_id`, `first_preset_id`, `reroutes`).
    pub routing: EpisodeRouting<'a>,
    /// Lifecycle state, outcome, closure sequence/time, and terminal attribution.
    pub lifecycle: EpisodeLifecycle<'a>,
    /// Delivery status, command ID, and timestamp.
    pub delivery: EpisodeDelivery,
    /// Report submission text, commit SHA, and count.
    pub report: EpisodeReport<'a>,
    /// Gate evaluation checkpoints, verdict, and artifacts.
    pub gate: EpisodeGate<'a>,
}

/// Deterministic projection of a single task's lifecycle from `control.recorded`.
///
/// External JSON wire serialization and SQL-parity scalar fields remain flat on
/// the struct so UI, CLI, and store readers stay byte-identical; use
/// [`Self::view`] (or its constituent view methods) to read the 19 coupled
/// `Option` fields through closed-set ADTs. The remaining four optional scalars
/// (`created_by`, `engine`, `model_label`, `review_note`) vary independently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEpisode {
    /// Task identifier.
    pub task_id: i64,
    /// Parent mission identifier.
    pub mission_id: i64,
    /// Worker kind (`resident` or `ephemeral`).
    pub kind: TaskKind,
    /// Assigned agent identifier (updated on restart/steal).
    pub agent_id: String,
    /// Assigned Spawn session identifier (updated on restart/steal).
    pub session_id: String,
    /// Task brief text.
    pub brief: String,
    /// Optional creator/assigner label.
    pub created_by: Option<String>,
    /// Optional numeric objective index within the mission.
    pub objective: Option<i32>,
    /// Optional scenario targeted by this task.
    pub scenario: Option<String>,
    /// Effective model profile string (`default`, `cheap`, etc.).
    pub model: String,
    /// Effective difficulty rank (`l1`..`l3`).
    pub difficulty: GradeWire,
    /// Currently attributed preset identifier, if routed.
    pub preset_id: Option<String>,
    /// Initial preset identifier first assigned to the task.
    pub first_preset_id: Option<String>,
    /// Routed engine label.
    pub engine: Option<String>,
    /// Routed model label.
    pub model_label: Option<String>,
    /// Whether the task is pinned against work stealing/rerouting.
    pub pinned: bool,
    /// Original task ID if reissued.
    pub reissue_of: Option<i64>,
    /// Prior task ID whose work this episode continues.
    pub continues: Option<i64>,
    /// Original task ID if reassigned.
    pub reassign_of: Option<i64>,

    /// Current replayed lifecycle state of the task.
    pub state: TaskState,
    /// High-level terminal or in-flight episode outcome.
    pub outcome: EpisodeOutcome,
    /// Total revision loops (`mission_tasks.revisions`): quality rejections
    /// plus merge conflicts / incompatible heads.
    pub rework: u32,
    /// Quality-only sends-back (`mission_tasks.quality_rejections`).
    pub quality_rejections: u32,
    /// Count of `task.rerouted` transitions observed.
    pub reroutes: u32,
    /// Count of `task.restarted` transitions observed.
    pub restarts: u32,
    /// Count of `task.stolen` transitions observed.
    pub steals: u32,
    /// Count of `task.delivered` transitions observed.
    pub deliveries: u32,
    /// Count of `task.reported` submissions observed.
    pub reports: u32,

    /// Most recent delivered command identifier.
    pub last_command_id: Option<i64>,
    /// The agent job of the most recent delivery, when it went to a node
    /// (AR-5C); exactly one of this and `last_command_id` after a
    /// `task.delivered`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_remote_job: Option<String>,
    /// Latest submitted completion report text.
    pub last_report: Option<String>,
    /// Commit SHA carried on the latest completion report.
    pub last_report_commit: Option<String>,
    /// Latest review feedback note.
    pub review_note: Option<String>,
    /// Baseline commit SHA from `task.landed` or `task.gated`.
    pub base: Option<String>,
    /// Latest gated candidate commit SHA.
    pub candidate: Option<String>,
    /// Latest metric string emitted by the gate.
    pub metric: Option<String>,
    /// Most recent integrator gate verdict observed.
    pub last_gate_verdict: Option<GateVerdict>,
    /// Chronological review checkpoints observed in the episode.
    pub review_sync_points: Vec<ReviewSyncPoint>,
    /// Chronological gate checkpoints observed in the episode.
    pub gate_verdicts: Vec<GateSyncPoint>,
    /// Actor credited with closing/aborting the task, if terminal.
    pub terminal_by: Option<String>,
    /// Reason recorded when closing/aborting the task, if terminal.
    pub terminal_reason: Option<String>,

    /// Event sequence number of `task.assigned`.
    pub assigned_seq: i64,
    /// Assignment timestamp in Unix epoch milliseconds.
    pub assigned_at_ms: i64,
    /// First delivery timestamp in Unix epoch milliseconds.
    pub delivered_at_ms: Option<i64>,
    /// Sequence number of the closing terminal event, if closed.
    pub closed_seq: Option<i64>,
    /// Closure timestamp in Unix epoch milliseconds, if closed.
    pub closed_at_ms: Option<i64>,
    /// Most recent event timestamp folded into this episode (epoch ms).
    pub updated_at_ms: i64,
    /// Ordered timeline of control events touching this episode.
    pub stages: Vec<EpisodeStage>,
}
