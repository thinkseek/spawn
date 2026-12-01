//! In-memory causal event log, command queue, git source, and task state.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Independent Spawn control loops interleaved by the simulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopRole {
    /// Bridge loop executing commands and recording checkpoints.
    Bridge,
    /// Observer loop classifying facts into `ObservationRecorded`.
    Observer,
    /// Dispatcher loop managing task lifecycle, stops, and delivery retries.
    Dispatcher,
    /// Integrator loop gating reports and executing CAS landings.
    Integrator,
    /// Owner pushing external changes to `main`.
    Owner,
}

/// Command action kind queued in the simulated command table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    /// Start execution.
    Start,
    /// Deliver prompt/input.
    Input,
    /// Stop running execution.
    Stop,
}

/// Command execution status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    /// Waiting to be claimed by Bridge.
    Queued,
    /// Claimed and executed successfully.
    Succeeded,
    /// Execution failed (intent did NOT happen).
    Failed,
}

/// Queued command record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimCommand {
    /// Monotonic command ID.
    pub id: u64,
    /// Associated task ID.
    pub task_id: u64,
    /// Command kind.
    pub kind: CommandKind,
    /// Recorded command status.
    pub status: CommandStatus,
}

/// Typed event appended to the simulated PostgreSQL event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SimEvent {
    /// Execution started for a task.
    ExecutionStarted {
        /// Task ID.
        task_id: u64,
    },
    /// Turn checkpoint written on worker branch.
    TurnCheckpoint {
        /// Event log sequence of the checkpoint.
        seq: u64,
        /// Commit SHA produced at turn end.
        commit: String,
    },
    /// Agent wrote a report revision (possibly before checkpoint!).
    ReportWritten {
        /// Task ID.
        task_id: u64,
        /// Monotonic report revision.
        revision: u32,
        /// Turn sequence visible when report was written.
        turn_seq: u64,
        /// Commit SHA visible when report was written.
        commit: String,
    },
    /// Observer recorded a semantic judgement covering `fact_seq`.
    ObservationRecorded {
        /// Task ID.
        task_id: u64,
        /// Latest fact sequence covered by this observation.
        fact_seq: u64,
    },
    /// Command completion recorded by Bridge.
    CommandFinished {
        /// Command ID.
        cmd_id: u64,
        /// Outcome recorded by Bridge.
        succeeded: bool,
    },
    /// Gate verdict recorded against a specific report `revision` and `checkpoint_seq`.
    TaskGated {
        /// Task ID.
        task_id: u64,
        /// Report revision evaluated.
        revision: u32,
        /// Checkpoint sequence covered by the gate run.
        checkpoint_seq: u64,
        /// Candidate commit SHA judged.
        commit: String,
        /// Verdict outcome.
        accepted: bool,
    },
    /// Task landed onto `main`.
    TaskLanded {
        /// Task ID.
        task_id: u64,
        /// Report revision landed.
        revision: u32,
        /// Resulting `main` commit SHA.
        main_commit: String,
    },
    /// Owner pushed directly to `main`.
    OwnerMoved {
        /// New `main` commit SHA.
        new_main: String,
    },
}

/// Lifecycle of Dispatcher's latest `Stop` intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopLifecycle {
    /// No stop currently requested.
    #[default]
    Idle,
    /// Stop requested and awaiting recorded `Succeeded` command outcome.
    Requested,
    /// Stop confirmed after observing `CommandStatus::Succeeded`.
    Confirmed,
}

/// Simulated task & loop projection folded from [`WorldState`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskState {
    /// Current active task ID.
    pub task_id: u64,
    /// Latest event sequence relevant to this task.
    pub latest_fact_seq: u64,
    /// Latest observation's `fact_seq`.
    pub latest_observed_seq: Option<u64>,
    /// Stop request / confirmation lifecycle.
    pub stop_status: StopLifecycle,
    /// Command ID of the latest `Stop` command issued.
    pub last_stop_cmd_id: Option<u64>,
    /// Whether Dispatcher falsely treated missing observation as idle/completed.
    pub inferred_idle_without_obs: bool,
    /// Latest turn checkpoint sequence.
    pub latest_checkpoint_seq: u64,
    /// Latest turn checkpoint commit.
    pub latest_checkpoint_commit: Option<String>,
    /// Latest report revision written.
    pub report_revision: u32,
    /// Commit captured when latest report was written.
    pub report_commit: Option<String>,
    /// Checkpoint sequence captured when latest report was written.
    pub report_checkpoint_seq: u64,
    /// Gate verdict recorded `(revision, checkpoint_seq, commit, accepted)`.
    pub gated: Option<(u32, u64, String, bool)>,
    /// Whether the task is currently marked landed in the event log.
    pub landed: bool,
    /// Whether the task is waiting on a retired producer event (`auto_merge`).
    pub waiting_on_retired_producer: bool,
}

/// Simulated Git bare source with compare-and-swap `main` movement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSource {
    /// Current `main` branch tip.
    pub main_sha: String,
    /// Ancestor history reachable from `main_sha`.
    pub main_history: BTreeSet<String>,
    /// Current worker branch tip.
    pub worker_head: String,
    /// Base commit that the worker branch started from.
    pub worker_base: String,
    /// Monotonic counter for synthetic commits.
    pub next_commit_seq: u64,
}

impl Default for GitSource {
    fn default() -> Self {
        let mut history = BTreeSet::new();
        history.insert("c0".to_string());
        Self {
            main_sha: "c0".to_string(),
            main_history: history,
            worker_head: "c0".to_string(),
            worker_base: "c0".to_string(),
            next_commit_seq: 1,
        }
    }
}

impl GitSource {
    /// Allocate a fresh synthetic commit ID.
    pub fn mint_commit(&mut self) -> String {
        let id = format!("c{}", self.next_commit_seq);
        self.next_commit_seq += 1;
        id
    }

    /// Compare-and-swap update of `main` from `expected_base` to `new_commit`.
    pub fn cas_push(&mut self, expected_base: &str, new_commit: &str) -> bool {
        if self.main_sha != expected_base {
            return false;
        }
        self.main_sha = new_commit.to_string();
        self.main_history.insert(new_commit.to_string());
        true
    }

    /// Unconditional overwrite (used only when injecting `SkipCasMainCheck` bug!).
    pub fn blind_overwrite_main(&mut self, new_commit: &str) {
        self.main_sha = new_commit.to_string();
        self.main_history.insert(new_commit.to_string());
    }
}

/// Complete mutable world state of one simulation run.
#[derive(Debug, Clone, Default)]
pub struct WorldState {
    /// Append-only causal event log.
    pub log: Vec<SimEvent>,
    /// Command queue.
    pub commands: Vec<SimCommand>,
    /// Git source state.
    pub git: GitSource,
    /// Active task state.
    pub task: TaskState,
    /// Pending CAS push that landed in git right before an Integrator crash
    /// (`(task_id, revision, candidate_commit)`).
    pub unlogged_cas_landing: Option<(u64, u32, String)>,
    /// Whether an Owner push jumped `main` ahead of the task's base without CAS.
    pub main_overwritten_stale: bool,
    /// Whether Integrator was configured with a buggy drop-recovery path.
    pub dropped_unlogged_cas: bool,
    /// Count of successfully landed tasks.
    pub landings_completed: usize,
    /// Count of retried failed `Stop` commands.
    pub stop_retries: usize,
    /// Count of crash recoveries where `TaskLanded` was reconciled from `main_history`.
    pub crash_recoveries: usize,
    /// Simulated DB clock in ms.
    pub db_clock_ms: u64,
    /// Latest simulated wall-clock skew.
    pub wall_clock_skew_ms: i64,
    /// Next command ID.
    pub next_cmd_id: u64,
}

impl WorldState {
    /// Append an event to the simulated log and advance `latest_fact_seq`.
    pub fn append_event(&mut self, ev: SimEvent) -> u64 {
        self.log.push(ev);
        let seq = self.log.len() as u64;
        self.task.latest_fact_seq = seq;
        seq
    }

    /// Reset for the next synthetic task once the previous one lands.
    pub fn start_next_task(&mut self) {
        let next_id = self.task.task_id + 1;
        self.git.worker_base = self.git.main_sha.clone();
        self.git.worker_head = self.git.main_sha.clone();
        self.task = TaskState {
            task_id: next_id,
            latest_fact_seq: self.task.latest_fact_seq,
            ..TaskState::default()
        };
    }
}
