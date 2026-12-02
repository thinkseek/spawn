//! In-memory causal event log, command queue, parent-pointer commit DAG,
//! producer registry inputs, and per-task projection for one deterministic run.
//!
//! The simulator never stores "the invariant held" flags that a checker could
//! simply read back. Every [`crate::invariants`] checker derives its verdict
//! from the append-only [`SimEvent`] log, the [`SimCommand`] queue, the
//! parent-pointer [`GitSource`] DAG, or the live-producer registry.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// The ID of the simulator's first task.
///
/// Every deterministic run opens with `world.task.task_id = INITIAL_TASK_ID`
/// (task IDs are 1-based; `TaskState::default().task_id == 0` is only the
/// blank projection before the runner initializes it). Evidence replays that
/// reconstruct the active task window from the append-only log — notably
/// [`crate::invariants::derive_task_fact_watermark`] — must anchor that window
/// at this same constant. The anchor is never bootstrapped from an event's
/// stamped task or a command row's owner: a leading record stamped with a
/// later task (for example `TaskSuperseded { task_id: 2 }` or a task-2-owned
/// `CommandFinished` at log position 1) must not hijack the initial task-1
/// window.
pub const INITIAL_TASK_ID: u64 = 1;

/// Canonical serde `kind` tags of [`SimEvent`] variants.
///
/// These strings are the names a task may wait on via
/// [`TaskState::awaited_event`]; the producer registry in
/// [`crate::invariants`] maps each live name to the loop that emits it.
pub mod event_names {
    /// Bridge records that execution started after a successful Start command.
    pub const EXECUTION_STARTED: &str = "execution_started";
    /// Bridge records a turn checkpoint on the worker branch.
    pub const TURN_CHECKPOINT: &str = "turn_checkpoint";
    /// Bridge records an agent report revision.
    pub const REPORT_WRITTEN: &str = "report_written";
    /// Observer records a semantic observation covering a fact watermark.
    pub const OBSERVATION_RECORDED: &str = "observation_recorded";
    /// Bridge records the outcome of a queued command.
    pub const COMMAND_FINISHED: &str = "command_finished";
    /// Dispatcher records an explicit idle/done inference.
    pub const TASK_INFERRED_IDLE: &str = "task_inferred_idle";
    /// Dispatcher records that a task started waiting for a named producer event.
    pub const TASK_WAIT_STARTED: &str = "task_wait_started";
    /// Integrator records a gate verdict.
    pub const TASK_GATED: &str = "task_gated";
    /// Integrator records a task landing on `main`.
    pub const TASK_LANDED: &str = "task_landed";
    /// Integrator records that a task was superseded/abandoned.
    pub const TASK_SUPERSEDED: &str = "task_superseded";
    /// Owner records a direct `main` move.
    pub const OWNER_MOVED: &str = "owner_moved";
    /// Retired idle auto-merge producer: its loop was deleted, so no event with
    /// this name is ever appended. This constant exists so injections and
    /// tests name the exact dead producer from `docs/design.md` §14 row 5.
    pub const RETIRED_AUTO_MERGE: &str = "auto_merge";
}

/// Independent Spawn control loops interleaved by the simulator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopRole {
    /// Bridge loop executing commands and recording checkpoints.
    Bridge,
    /// Observer loop classifying facts into `ObservationRecorded`.
    Observer,
    /// Dispatcher loop managing task lifecycle, starts, inputs, and stops.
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
    /// Execution failed (the intent did not happen).
    Failed,
}

/// Queued command record (the simulated `spawn_commands` table row).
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
///
/// The enum is the single source of truth for causal evidence: invariant
/// checkers never read injection flags, only these records and the queues/DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SimEvent {
    /// Execution started for a task after a successful Start command.
    ExecutionStarted {
        /// Task ID.
        task_id: u64,
    },
    /// Turn checkpoint written on worker branch.
    TurnCheckpoint {
        /// Task ID.
        task_id: u64,
        /// Event log sequence of the checkpoint (its append position).
        seq: u64,
        /// Commit SHA produced at turn end.
        commit: String,
    },
    /// Agent wrote a report revision (possibly before its checkpoint).
    ReportWritten {
        /// Task ID.
        task_id: u64,
        /// Monotonic report revision.
        revision: u32,
        /// Turn sequence visible when report was written (`0` = pre-checkpoint).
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
        /// Outcome recorded by Bridge (`true` = succeeded).
        succeeded: bool,
    },
    /// Dispatcher explicitly inferred that a task is idle/done.
    ///
    /// `latest_fact_seq` is the fact watermark the inference claims to cover;
    /// the Absence invariant requires a prior `ObservationRecorded` covering it.
    TaskInferredIdle {
        /// Task ID.
        task_id: u64,
        /// Observation watermark the dispatcher actually had.
        observed_seq: u64,
        /// Latest substantive fact sequence at inference time.
        latest_fact_seq: u64,
    },
    /// Dispatcher recorded that a task lifecycle is waiting for an event.
    TaskWaitStarted {
        /// Task ID.
        task_id: u64,
        /// Canonical event name awaited (must name a live producer).
        awaited_event: String,
    },
    /// Gate verdict recorded against a specific report `revision` and `checkpoint_seq`.
    TaskGated {
        /// Task ID.
        task_id: u64,
        /// Report revision evaluated.
        revision: u32,
        /// Checkpoint sequence covered by the gate run (`0` = none).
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
    /// Integrator recorded that a task was superseded or abandoned.
    TaskSuperseded {
        /// Task ID.
        task_id: u64,
        /// Machine-readable reason.
        reason: String,
        /// Commit whose landing was abandoned, if any.
        commit: String,
    },
    /// Owner pushed directly to `main` (a parent-edge-respecting move).
    OwnerMoved {
        /// New `main` commit SHA.
        new_main: String,
        /// Parent commit the owner move descended from.
        parent: String,
    },
}

/// Lifecycle of Dispatcher's latest `Stop` intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopLifecycle {
    /// No stop currently requested.
    #[default]
    Idle,
    /// Stop requested and awaiting a recorded `Succeeded` command outcome.
    Requested,
    /// Stop confirmed only after a matching successful `CommandFinished`.
    Confirmed,
}

/// Projection of the latest accepted gate verdict for the active task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRecord {
    /// Report revision judged.
    pub revision: u32,
    /// Checkpoint sequence cited by the verdict (`0` means no checkpoint).
    pub checkpoint_seq: u64,
    /// Candidate commit judged.
    pub commit: String,
    /// Verdict outcome.
    pub accepted: bool,
}

/// A CAS landing whose git push succeeded but whose `TaskLanded` record is not
/// yet in the log (the Integrator crashed in between).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasLanding {
    /// Task the landing belongs to.
    pub task_id: u64,
    /// Report revision landed.
    pub revision: u32,
    /// Commit pushed to `main`.
    pub commit: String,
}

/// Simulated task & loop projection folded from [`WorldState`].
///
/// These fields are *working state* of the simulated loops; invariant checks
/// never treat a projection field as proof — they re-derive the fact from the
/// log, queue, and DAG.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskState {
    /// Current active task ID.
    pub task_id: u64,
    /// Log sequence of the latest substantive fact for this task's lineage.
    pub latest_fact_seq: u64,
    /// Latest observation's covered `fact_seq` for the current task.
    pub latest_observed_seq: Option<u64>,
    /// Stop request / confirmation lifecycle.
    pub stop_status: StopLifecycle,
    /// Command ID of the latest `Stop` command issued.
    pub last_stop_cmd_id: Option<u64>,
    /// Command ID of the latest `Start` command issued.
    pub start_cmd_id: Option<u64>,
    /// Whether a successful Start outcome was observed from the command queue.
    pub start_confirmed: bool,
    /// Command ID of the latest `Input` command issued.
    pub input_cmd_id: Option<u64>,
    /// Whether a successful Input outcome was observed from the command queue.
    pub input_confirmed: bool,
    /// Event name the active task is currently waiting for (producer registry).
    pub awaited_event: Option<String>,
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
    /// Latest gate verdict record.
    pub gated: Option<GateRecord>,
    /// Whether the task is currently marked landed in the event log.
    pub landed: bool,
}

/// Simulated Git source with an explicit parent-pointer commit DAG.
///
/// Every minted commit records its parent, so ancestry is a real graph walk
/// rather than a set of strings: a blind `main` overwrite that forks away from
/// the previous tip is detectable because the old tip is no longer an ancestor
/// of the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSource {
    /// Current `main` branch tip.
    pub main_sha: String,
    /// Parent pointer for every commit minted in the simulation (`c0` is root).
    pub parents: BTreeMap<String, Option<String>>,
    /// Current worker branch tip.
    pub worker_head: String,
    /// Base commit that the worker branch started from.
    pub worker_base: String,
    /// Monotonic counter for synthetic commits.
    pub next_commit_seq: u64,
}

impl Default for GitSource {
    fn default() -> Self {
        let mut parents = BTreeMap::new();
        parents.insert("c0".to_string(), None);
        Self {
            main_sha: "c0".to_string(),
            parents,
            worker_head: "c0".to_string(),
            worker_base: "c0".to_string(),
            next_commit_seq: 1,
        }
    }
}

impl GitSource {
    /// Allocate a fresh synthetic commit descending from `parent`.
    pub fn mint_commit(&mut self, parent: impl Into<String>) -> String {
        let id = format!("c{}", self.next_commit_seq);
        self.next_commit_seq += 1;
        self.parents.insert(id.clone(), Some(parent.into()));
        id
    }

    /// Compare-and-swap update of `main` from `expected_base` to `new_commit`.
    ///
    /// The new commit must already carry its parent edge (via
    /// [`GitSource::mint_commit`]); the CAS only moves the branch tip. The
    /// swap is accepted only when the tip still equals `expected_base`, both
    /// commits are recorded nodes in [`GitSource::parents`], and
    /// `expected_base` is a real ancestor of `new_commit`: a bare SHA string
    /// that was never minted (or a commit whose parent edge is missing) can
    /// never be CAS-pushed.
    pub fn cas_push(&mut self, expected_base: &str, new_commit: &str) -> bool {
        if self.main_sha != expected_base {
            return false;
        }
        if !self.parents.contains_key(expected_base)
            || !self.parents.contains_key(new_commit)
            || !self.is_ancestor(expected_base, new_commit)
        {
            return false;
        }
        self.main_sha = new_commit.to_string();
        true
    }

    /// Unconditional overwrite of `main` without a CAS or ancestry check.
    ///
    /// This is the `SkipCasMainCheck` injection shape: it moves the tip to a
    /// commit that may fork from the current `main` lineage.
    pub fn blind_overwrite_main(&mut self, new_commit: &str) {
        self.main_sha = new_commit.to_string();
    }

    /// Walk parent pointers from `tip` all the way to the recorded root
    /// (the node whose edge is `None`); return `true` only when `ancestor` is
    /// reached on a fully valid, acyclic chain.
    ///
    /// A `visited` set is the cycle detector: if any commit repeats the parent
    /// graph contains a cycle and the answer is `false` immediately. At every
    /// step the current commit must resolve to a recorded node with a parent
    /// edge: a pointer to an unrecorded SHA (a broken tail such as
    /// `child -> base -> missing`) fails closed even when `ancestor` was
    /// already seen higher on the walk. Reaching a recorded root (`Some`
    /// edge `None`) with `ancestor` seen yields `true`; reaching it without
    /// `ancestor` yields `false`. Both endpoints must themselves be recorded
    /// commits, so an unknown SHA never self-matches (`is_ancestor(
    /// "missing", "missing") == false`).
    pub fn is_ancestor(&self, ancestor: &str, tip: &str) -> bool {
        if !self.parents.contains_key(ancestor) || !self.parents.contains_key(tip) {
            return false;
        }
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        let mut current = tip;
        let mut seen_ancestor = false;
        loop {
            // A repeated commit means the parent-pointer graph is cyclic.
            if !visited.insert(current) {
                return false;
            }
            // Every visited commit must be a recorded DAG node with an edge.
            let Some(edge) = self.parents.get(current) else {
                return false;
            };
            if current == ancestor {
                seen_ancestor = true;
            }
            match edge {
                // Clean recorded root: the whole chain down to `None` is valid.
                None => return seen_ancestor,
                Some(parent) => current = parent.as_str(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GitSource;

    #[test]
    fn ancestor_walk_requires_recorded_endpoints_and_edges() {
        let mut git = GitSource::default();
        // c0 is the recorded root; c1 descends from c0.
        let c1 = git.mint_commit("c0");
        assert_eq!(c1, "c1");

        assert!(git.is_ancestor("c0", "c0"));
        assert!(git.is_ancestor("c0", "c1"));
        assert!(git.is_ancestor("c1", "c1"));
        // A descendant is not an ancestor of its parent.
        assert!(!git.is_ancestor("c1", "c0"));
        // Unknown SHAs never self-match or match across the graph.
        assert!(!git.is_ancestor("missing", "missing"));
        assert!(!git.is_ancestor("c0", "missing"));
        assert!(!git.is_ancestor("missing", "c0"));
    }

    #[test]
    fn cas_push_rejects_unknown_or_non_descendant_commits() {
        let mut git = GitSource::default();
        let c1 = git.mint_commit("c0");
        assert_eq!(c1, "c1");
        // A sibling fork of c0.
        let fork = git.mint_commit("c0");
        assert_eq!(fork, "c2");

        // Unknown new commit: the CAS must fail and leave main at c0.
        assert!(!git.cas_push("c0", "missing"));
        assert_eq!(git.main_sha, "c0");
        // Unknown expected base even though main still names c0.
        assert!(!git.cas_push("missing", &c1));
        assert_eq!(git.main_sha, "c0");

        // Legal linear CAS c0 -> c1.
        assert!(git.cas_push("c0", &c1));
        assert_eq!(git.main_sha, "c1");
        // Tip matches expected_base c1, but fork c2 descends from c0, not c1:
        // the ancestry guard must reject the sideways move.
        assert!(!git.cas_push("c1", &fork));
        assert_eq!(git.main_sha, "c1");
        // A genuine child of c1 is accepted.
        let c3 = git.mint_commit("c1");
        assert!(git.cas_push("c1", &c3));
        assert_eq!(git.main_sha, "c3");
    }

    #[test]
    fn is_ancestor_rejects_broken_parent_tail_even_when_ancestor_reached() {
        let mut git = GitSource::default();
        // child -> base -> missing, where `missing` is never a recorded node.
        // `base` is reachable from `child`, but the full chain has a broken
        // tail; the strict full-chain walk must fail closed.
        git.parents
            .insert("base".to_string(), Some("missing".to_string()));
        git.parents
            .insert("child".to_string(), Some("base".to_string()));

        assert!(!git.is_ancestor("base", "child"));
        assert!(!git.is_ancestor("child", "child"));
        // The broken-tail chain also blocks a CAS from main=base to child.
        git.main_sha = "base".to_string();
        assert!(!git.cas_push("base", "child"));
        assert_eq!(git.main_sha, "base");
    }

    #[test]
    fn is_ancestor_rejects_cycles_containing_the_queried_ancestor() {
        let mut git = GitSource::default();
        // Cycle base <-> child2; the queried ancestor `base` is on the cycle.
        git.parents
            .insert("base".to_string(), Some("child2".to_string()));
        git.parents
            .insert("child2".to_string(), Some("base".to_string()));

        assert!(!git.is_ancestor("base", "child2"));
        assert!(!git.is_ancestor("child2", "base"));
        git.main_sha = "base".to_string();
        assert!(!git.cas_push("base", "child2"));
        assert_eq!(git.main_sha, "base");
    }

    #[test]
    fn is_ancestor_accepts_long_honest_chain_to_recorded_root() {
        let mut git = GitSource::default();
        let mut tip = "c0".to_string();
        for _ in 0..40 {
            tip = git.mint_commit(tip.clone());
        }
        // The 40-deep chain terminates at the recorded root c0 (None).
        assert!(git.is_ancestor("c0", &tip));
        assert!(git.is_ancestor(&tip, &tip));
        assert!(git.is_ancestor("c20", &tip));
        assert!(!git.is_ancestor(&tip, "c0"));
    }
}

/// Complete mutable world state of one simulation run.
#[derive(Debug, Clone, Default)]
pub struct WorldState {
    /// Append-only causal event log.
    pub log: Vec<SimEvent>,
    /// Command queue.
    pub commands: Vec<SimCommand>,
    /// Git source state with the parent-pointer DAG.
    pub git: GitSource,
    /// Active task projection.
    pub task: TaskState,
    /// CAS landing pushed but not yet recorded as `TaskLanded` (crash window).
    pub unlogged_cas_landing: Option<CasLanding>,
    /// Landings a buggy recovery path dropped into abandoned/forgotten tasks.
    pub forgotten_cas_landings: Vec<CasLanding>,
    /// Count of successfully landed tasks.
    pub landings_completed: usize,
    /// Count of crash recoveries where `TaskLanded` was reconciled from the DAG.
    pub crash_recoveries: usize,
    /// Count of CAS landings dropped by the injected buggy recovery path.
    pub dropped_landings: usize,
    /// Count of Start commands retried after a failed outcome.
    pub start_retries: usize,
    /// Count of Input commands retried after a failed outcome.
    pub input_retries: usize,
    /// Count of Stop commands retried after a failed outcome.
    pub stop_retries: usize,
    /// Count of successful Start command outcomes.
    pub start_succeeded: usize,
    /// Count of successful Input command outcomes.
    pub input_succeeded: usize,
    /// Count of successful Stop command outcomes.
    pub stop_succeeded: usize,
    /// Simulated DB clock in ms.
    pub db_clock_ms: u64,
    /// Latest simulated wall-clock skew (must never perturb causal ordering).
    pub wall_clock_skew_ms: i64,
    /// Next command ID.
    pub next_cmd_id: u64,
}

impl WorldState {
    /// Append an event to the log and return its 1-based sequence position.
    pub fn append(&mut self, ev: SimEvent) -> u64 {
        self.log.push(ev);
        self.log.len() as u64
    }

    /// Append a substantive fact for the active task and advance its fact
    /// watermark to the event's log position.
    pub fn record_fact(&mut self, ev: SimEvent) -> u64 {
        let seq = self.append(ev);
        self.task.latest_fact_seq = seq;
        seq
    }

    /// Append a meta/inference event (observation, wait, idle inference)
    /// without moving the substantive-fact watermark.
    pub fn record_meta(&mut self, ev: SimEvent) -> u64 {
        self.append(ev)
    }

    /// Reset projections for the next synthetic task once the previous one has
    /// landed or been superseded. The global fact watermark is preserved
    /// because log sequence numbers are global positions.
    pub fn start_next_task(&mut self) {
        let next_id = self.task.task_id + 1;
        let preserved_watermark = self.task.latest_fact_seq;
        self.git.worker_base = self.git.main_sha.clone();
        self.git.worker_head = self.git.main_sha.clone();
        self.task = TaskState {
            task_id: next_id,
            latest_fact_seq: preserved_watermark,
            ..TaskState::default()
        };
    }
}
