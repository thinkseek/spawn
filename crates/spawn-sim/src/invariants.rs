//! Evidence-derived checkers for all 5 cross-loop causal invariants
//! (`docs/design.md` §14).
//!
//! Each checker reads only durable evidence: the append-only event log, the
//! command queue, the parent-pointer commit DAG, and the producer registry.
//! There are no boolean "bug happened" flags: a violation is a contradiction
//! between records.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::world::{
    CommandKind, CommandStatus, LoopRole, SimEvent, StopLifecycle, WorldState, event_names,
};

/// The five causal-invariant categories in `docs/design.md` §14.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvariantId {
    /// 1. Intent is not outcome: a failed/uncompleted command is never counted as done.
    IntentIsNotOutcome,
    /// 2. Latest state is not evidence: tips, gates, and landings must be
    ///    backed by matching prior records and DAG ancestry.
    LatestStateIsNotEvidence,
    /// 3. Absence is not state: missing observations never justify assuming idle/done.
    AbsenceIsNotState,
    /// 4. No cross-loop ordering assumption: gates cite real prior
    ///    checkpoints with positive sequences; landings use the latest verdict.
    NoCrossLoopOrderingAssumption,
    /// 5. No waiting on retired/dead producers (e.g., removed idle auto-merge).
    NoDeadProducerWait,
}

/// First causal invariant failure detected during a simulation step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantViolation {
    /// Violated §14 invariant.
    pub invariant: InvariantId,
    /// Simulation step index where violation was observed.
    pub step: usize,
    /// Detailed explanation citing the contradictory records.
    pub detail: String,
}

/// One entry in the live-producer registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProducerInfo {
    /// Canonical event name (the `kind` serde tag of a [`SimEvent`]).
    pub event: &'static str,
    /// Loop that appends this event in the simulator.
    pub producer: LoopRole,
    /// What the event records.
    pub description: &'static str,
}

/// Registry of every event name with a live producer loop.
///
/// A task's `awaited_event` must name one of these. The retired idle
/// auto-merge producer (`"auto_merge"`, see `docs/design.md` §14 row 5) is
/// deliberately absent: its loop was deleted while a consumer still waited.
pub const LIVE_PRODUCER_EVENTS: &[ProducerInfo] = &[
    ProducerInfo {
        event: event_names::EXECUTION_STARTED,
        producer: LoopRole::Bridge,
        description: "Bridge records execution start after a successful Start command",
    },
    ProducerInfo {
        event: event_names::TURN_CHECKPOINT,
        producer: LoopRole::Bridge,
        description: "Bridge records the turn checkpoint commit and sequence",
    },
    ProducerInfo {
        event: event_names::REPORT_WRITTEN,
        producer: LoopRole::Bridge,
        description: "Bridge records an agent report revision",
    },
    ProducerInfo {
        event: event_names::COMMAND_FINISHED,
        producer: LoopRole::Bridge,
        description: "Bridge records the outcome of a queued command",
    },
    ProducerInfo {
        event: event_names::OBSERVATION_RECORDED,
        producer: LoopRole::Observer,
        description: "Observer records a semantic observation covering a fact watermark",
    },
    ProducerInfo {
        event: event_names::TASK_INFERRED_IDLE,
        producer: LoopRole::Dispatcher,
        description: "Dispatcher records an explicit idle inference with its evidence watermark",
    },
    ProducerInfo {
        event: event_names::TASK_WAIT_STARTED,
        producer: LoopRole::Dispatcher,
        description: "Dispatcher records that a task began waiting for a named event",
    },
    ProducerInfo {
        event: event_names::TASK_GATED,
        producer: LoopRole::Integrator,
        description: "Integrator records a gate verdict against a report and checkpoint",
    },
    ProducerInfo {
        event: event_names::TASK_LANDED,
        producer: LoopRole::Integrator,
        description: "Integrator records a task landing on main",
    },
    ProducerInfo {
        event: event_names::TASK_SUPERSEDED,
        producer: LoopRole::Integrator,
        description: "Integrator records that a task was superseded or abandoned",
    },
    ProducerInfo {
        event: event_names::OWNER_MOVED,
        producer: LoopRole::Owner,
        description: "Owner records a parent-edge-respecting main move",
    },
];

/// Event names whose producer loop has been removed and which no live loop emits.
pub const RETIRED_PRODUCER_EVENTS: &[&str] = &[event_names::RETIRED_AUTO_MERGE];

/// Return `true` when `name` is produced by a live loop in the registry.
#[must_use]
pub fn is_live_producer_event(name: &str) -> bool {
    LIVE_PRODUCER_EVENTS.iter().any(|info| info.event == name)
}

/// Check all five §14 invariants against `world`, in the canonical order.
///
/// Returns the first contradiction found; the simulation stops at that step.
pub fn check_all_invariants(step: usize, world: &WorldState) -> Option<InvariantViolation> {
    if let Some(detail) = check_intent_is_not_outcome(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::IntentIsNotOutcome,
            step,
            detail,
        });
    }
    if let Some(detail) = check_latest_state_is_not_evidence(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::LatestStateIsNotEvidence,
            step,
            detail,
        });
    }
    if let Some(detail) = check_absence_is_not_state(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::AbsenceIsNotState,
            step,
            detail,
        });
    }
    if let Some(detail) = check_cross_loop_ordering(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::NoCrossLoopOrderingAssumption,
            step,
            detail,
        });
    }
    if let Some(detail) = check_dead_producer_wait(world) {
        return Some(InvariantViolation {
            invariant: InvariantId::NoDeadProducerWait,
            step,
            detail,
        });
    }
    None
}

/// Invariant 1: a confirmed lifecycle intent must be backed by the command
/// queue row *and* a matching successful `CommandFinished` log record.
fn check_intent_is_not_outcome(world: &WorldState) -> Option<String> {
    for cmd in &world.commands {
        let finishes: Vec<&SimEvent> = world
            .log
            .iter()
            .filter(
                |ev| matches!(ev, SimEvent::CommandFinished { cmd_id, .. } if *cmd_id == cmd.id),
            )
            .collect();
        match cmd.status {
            CommandStatus::Queued => {
                if !finishes.is_empty() {
                    return Some(format!(
                        "command #{} ({:?}) is Queued in the queue but has {} CommandFinished record(s)",
                        cmd.id,
                        cmd.kind,
                        finishes.len()
                    ));
                }
            }
            CommandStatus::Succeeded | CommandStatus::Failed => {
                if finishes.len() != 1 {
                    return Some(format!(
                        "command #{} ({:?}) status {:?} must have exactly one CommandFinished record, found {}",
                        cmd.id,
                        cmd.kind,
                        cmd.status,
                        finishes.len()
                    ));
                }
                let SimEvent::CommandFinished { succeeded, .. } = finishes[0] else {
                    unreachable!("filtered to CommandFinished events");
                };
                let row_says_ok = cmd.status == CommandStatus::Succeeded;
                if *succeeded != row_says_ok {
                    return Some(format!(
                        "command #{} ({:?}) queue status {:?} disagrees with CommandFinished succeeded={succeeded}",
                        cmd.id, cmd.kind, cmd.status
                    ));
                }
            }
        }
    }

    for ev in &world.log {
        if let SimEvent::CommandFinished { cmd_id, .. } = ev
            && !world.commands.iter().any(|c| c.id == *cmd_id)
        {
            return Some(format!("CommandFinished names unknown command #{cmd_id}"));
        }
    }

    if world.task.stop_status == StopLifecycle::Confirmed
        && let Some(detail) = check_confirmed_command(
            world,
            world.task.task_id,
            world.task.last_stop_cmd_id,
            CommandKind::Stop,
            "Stop",
        )
    {
        return Some(detail);
    }
    if world.task.start_confirmed
        && let Some(detail) = check_confirmed_command(
            world,
            world.task.task_id,
            world.task.start_cmd_id,
            CommandKind::Start,
            "Start",
        )
    {
        return Some(detail);
    }
    if world.task.input_confirmed
        && let Some(detail) = check_confirmed_command(
            world,
            world.task.task_id,
            world.task.input_cmd_id,
            CommandKind::Input,
            "Input",
        )
    {
        return Some(detail);
    }
    None
}

/// Verify a `*_confirmed` projection points at a kind-matching queue row owned
/// by `expected_task_id`, whose status is `Succeeded` and which has a
/// successful `CommandFinished`.
///
/// The ownership check is essential: the confirmation projection belongs to
/// the active task, so a command row stamped with another task's `task_id`
/// can never confirm this task's Start/Input/Stop (cross-task command
/// confirmation shape).
fn check_confirmed_command(
    world: &WorldState,
    expected_task_id: u64,
    cmd_id: Option<u64>,
    kind: CommandKind,
    label: &str,
) -> Option<String> {
    let Some(id) = cmd_id else {
        return Some(format!("{label} lifecycle confirmed without a command id"));
    };
    let Some(cmd) = world.commands.iter().find(|c| c.id == id) else {
        return Some(format!(
            "{label} lifecycle confirmed references missing command #{id}"
        ));
    };
    if cmd.task_id != expected_task_id {
        return Some(format!(
            "{label} lifecycle for task {expected_task_id} is confirmed via command #{id} owned by task {}: one task can never confirm another task's command (CrossTaskCommandOwnership shape)",
            cmd.task_id
        ));
    }
    if cmd.kind != kind || cmd.status != CommandStatus::Succeeded {
        return Some(format!(
            "{label} lifecycle confirmed but command #{id} is kind {:?} status {:?}",
            cmd.kind, cmd.status
        ));
    }
    let has_success = world.log.iter().any(|ev| {
        matches!(
            ev,
            SimEvent::CommandFinished { cmd_id: c, succeeded: true } if *c == id
        )
    });
    if !has_success {
        return Some(format!(
            "{label} lifecycle confirmed for command #{id} without a matching successful CommandFinished"
        ));
    }
    None
}

/// Invariant 2: latest-state projections are not evidence by themselves.
///
/// Three log/DAG rules:
/// (a) every `OwnerMoved` tip is still an ancestor of current `main`
///     (catches a forking `SkipCasMainCheck` overwrite);
/// (b) every `TaskLanded` has a prior accepted `TaskGated` with
///     `checkpoint_seq > 0` naming the same commit, a matching prior
///     `TurnCheckpoint`, and the landed commit in main ancestry;
/// (c) a checkpoint commit in main ancestry with no `TaskLanded` is allowed
///     only while its CAS landing is pending recovery; if its task was
///     superseded, the gap is a dropped unlogged CAS landing.
fn check_latest_state_is_not_evidence(world: &WorldState) -> Option<String> {
    check_owner_moves_stay_on_main_chain(world)
        .or_else(|| check_landed_has_gate_chain(world))
        .or_else(|| check_orphan_checkpoints_have_no_dropped_landing(world))
}

/// Rule (a): every recorded `OwnerMoved` tip must still be an ancestor of
/// the current `main`; a fork here is the `SkipCasMainCheck` overwrite shape.
fn check_owner_moves_stay_on_main_chain(world: &WorldState) -> Option<String> {
    for (idx, ev) in world.log.iter().enumerate() {
        if let SimEvent::OwnerMoved { new_main, .. } = ev
            && !world.git.is_ancestor(new_main, &world.git.main_sha)
        {
            return Some(format!(
                "OwnerMoved `{new_main}` at log #{} is not an ancestor of current main `{}`: main was moved by a forking overwrite (SkipCasMainCheck shape)",
                idx + 1,
                world.git.main_sha
            ));
        }
    }
    None
}

/// Rule (b): every `TaskLanded` must have a prior accepted `TaskGated` with
/// `checkpoint_seq > 0` naming the same commit, a matching prior
/// `TurnCheckpoint`, and the landed commit on the current main ancestry.
fn check_landed_has_gate_chain(world: &WorldState) -> Option<String> {
    for (li, ev) in world.log.iter().enumerate() {
        let SimEvent::TaskLanded {
            task_id,
            revision,
            main_commit,
        } = ev
        else {
            continue;
        };
        let gate = world.log[..li]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(gi, e)| match e {
                SimEvent::TaskGated {
                    task_id: t,
                    revision: r,
                    checkpoint_seq: seq,
                    commit,
                    accepted: true,
                } if t == task_id && r == revision && commit == main_commit && *seq > 0 => {
                    Some((gi, *seq, commit.clone()))
                }
                _ => None,
            });
        let Some((gate_idx, checkpoint_seq, gate_commit)) = gate else {
            return Some(format!(
                "TaskLanded task {task_id} rev {revision} at `{main_commit}` has no prior accepted TaskGated with checkpoint_seq>0 naming the same commit"
            ));
        };
        let has_checkpoint = world.log[..gate_idx].iter().any(|e| {
            matches!(
                e,
                SimEvent::TurnCheckpoint { task_id: t, seq: s, commit: c }
                    if t == task_id && *s == checkpoint_seq && c == &gate_commit
            )
        });
        if !has_checkpoint {
            return Some(format!(
                "TaskLanded task {task_id} rev {revision} cites gate checkpoint seq {checkpoint_seq} but no matching prior TurnCheckpoint exists"
            ));
        }
        if !world.git.is_ancestor(main_commit, &world.git.main_sha) {
            return Some(format!(
                "TaskLanded `{main_commit}` (task {task_id}) is not an ancestor of current main `{}`",
                world.git.main_sha
            ));
        }
    }
    None
}

/// Rule (c): a checkpoint commit in main ancestry with no `TaskLanded` is
/// evidence of an unlogged CAS landing. It is allowed only while the active
/// `world.unlogged_cas_landing` pending record names the SAME
/// `(task_id, commit)` (the crash window between a successful push and the
/// `TaskLanded` record). Every other state is a dropped landing:
/// - a `TaskSuperseded` for the task while the landing is still unrecorded is
///   a dropped recovery, and it is rejected even if a stale pending entry is
///   still present (the pending slot must not mask the supersede);
/// - a cleared pending slot, a pending record for a different task/commit, or
///   an active projection that moved on without `TaskLanded` is
///   `LatestStateIsNotEvidence`.
fn check_orphan_checkpoints_have_no_dropped_landing(world: &WorldState) -> Option<String> {
    let superseded: BTreeSet<u64> = world
        .log
        .iter()
        .filter_map(|e| {
            if let SimEvent::TaskSuperseded { task_id, .. } = e {
                Some(*task_id)
            } else {
                None
            }
        })
        .collect();
    for ev in &world.log {
        let SimEvent::TurnCheckpoint {
            task_id, commit, ..
        } = ev
        else {
            continue;
        };
        if !world.git.is_ancestor(commit, &world.git.main_sha) {
            continue;
        }
        let has_landing = world.log.iter().any(|e| {
            matches!(
                e,
                SimEvent::TaskLanded { task_id: t, main_commit: landed_commit, .. }
                    if t == task_id && landed_commit == commit
            )
        });
        if has_landing {
            continue;
        }
        // (a) Supersede wins over any lingering pending slot: the landing is
        //     still unrecorded, so the gap is a dropped unlogged CAS landing.
        if superseded.contains(task_id) {
            return Some(format!(
                "checkpoint `{commit}` of task {task_id} is in main ancestry with no TaskLanded and the task was superseded: an unlogged CAS landing was dropped by recovery (DropLandedRecovery shape)"
            ));
        }
        // (b) The sole legitimate shape is the crash window whose pending
        //     record exactly names this task and commit.
        let pending_matches = world
            .unlogged_cas_landing
            .as_ref()
            .is_some_and(|landing| landing.task_id == *task_id && landing.commit == *commit);
        if !pending_matches {
            let pending_desc = match &world.unlogged_cas_landing {
                Some(landing) => format!(
                    "Some(task={}, revision={}, commit=`{}`)",
                    landing.task_id, landing.revision, landing.commit
                ),
                None => "None".to_string(),
            };
            return Some(format!(
                "checkpoint `{commit}` of task {task_id} is in main ancestry with no TaskLanded and no matching active unlogged_cas_landing (pending={pending_desc}): pending state was cleared or the active task moved on without recording the landing (LatestStateIsNotEvidence shape)"
            ));
        }
    }
    None
}

/// Derive a task's substantive fact watermark from the durable log prefix
/// `world.log[..before]`.
///
/// `TaskState.latest_fact_seq` is a *global* 1-based log position advanced by
/// every substantive `record_fact` event for the active task (and by a
/// `CommandFinished` whose command row belongs to that task); the scalar is
/// carried across task boundaries by `start_next_task`. This re-derives the
/// same watermark from evidence instead of trusting the self-reported
/// `latest_fact_seq` on a `TaskInferredIdle` event. Meta events
/// (`ObservationRecorded`, `TaskInferredIdle`, `TaskWaitStarted`) never move
/// the watermark; `OwnerMoved` is a global fact advanced on the active task's
/// watermark and therefore counts as a global sequence position.
fn derive_task_fact_watermark(world: &WorldState, before: usize, task_id: u64) -> u64 {
    let mut watermark = 0u64;
    for (i, ev) in world.log[..before].iter().enumerate() {
        let position = (i + 1) as u64; // events are 1-based append positions
        let advances = match ev {
            SimEvent::ExecutionStarted { task_id: t }
            | SimEvent::TurnCheckpoint { task_id: t, .. }
            | SimEvent::ReportWritten { task_id: t, .. }
            | SimEvent::TaskGated { task_id: t, .. }
            | SimEvent::TaskLanded { task_id: t, .. }
            | SimEvent::TaskSuperseded { task_id: t, .. } => *t == task_id,
            SimEvent::CommandFinished { cmd_id, .. } => world
                .commands
                .iter()
                .find(|c| c.id == *cmd_id)
                .is_some_and(|c| c.task_id == task_id),
            // Global fact with no task id; its append position is part of the
            // monotonic global watermark.
            SimEvent::OwnerMoved { .. } => true,
            // Meta/inference events do not advance the substantive watermark.
            SimEvent::ObservationRecorded { .. }
            | SimEvent::TaskInferredIdle { .. }
            | SimEvent::TaskWaitStarted { .. } => false,
        };
        if advances {
            watermark = watermark.max(position);
        }
    }
    watermark
}

/// Invariant 3: an explicit idle inference must cite a prior observation that
/// covers the task's *derived* fact watermark; silence in the observation log
/// is not state, and a self-reported watermark cannot be trusted alone.
fn check_absence_is_not_state(world: &WorldState) -> Option<String> {
    for (idx, ev) in world.log.iter().enumerate() {
        let SimEvent::TaskInferredIdle {
            task_id,
            observed_seq,
            latest_fact_seq,
        } = ev
        else {
            continue;
        };
        let derived_watermark = derive_task_fact_watermark(world, idx, *task_id);

        // (1) The cited observation watermark must name a real prior
        //     ObservationRecorded for this exact task and fact_seq.
        let has_matching_observation = world.log[..idx].iter().any(|e| {
            matches!(
                e,
                SimEvent::ObservationRecorded { task_id: t, fact_seq: f }
                    if t == task_id && f == observed_seq
            )
        });
        if !has_matching_observation {
            return Some(format!(
                "Dispatcher inferred idle for task {task_id} citing observed_seq={observed_seq} without a prior ObservationRecorded for that task/fact_seq (TreatMissingObservationAsIdle shape)"
            ));
        }

        // (2) The cited observation must actually reach the watermark derived
        //     from prior task/global facts: a stale observed_seq cannot justify
        //     idle even if the event forges a larger latest_fact_seq.
        if *observed_seq < derived_watermark {
            return Some(format!(
                "Dispatcher inferred idle for task {task_id} with stale observed_seq={observed_seq} but the log derives a fact watermark of {derived_watermark} from prior facts (TreatMissingObservationAsIdle shape)"
            ));
        }

        // (3) The self-reported fact watermark must not under-report the
        //     derived one; forging it downward to match a stale observation is
        //     itself a contradiction.
        if *latest_fact_seq < derived_watermark {
            return Some(format!(
                "Dispatcher inferred idle for task {task_id} under-reporting latest_fact_seq={latest_fact_seq} while the log derives watermark {derived_watermark}; the self-reported watermark is not evidence (TreatMissingObservationAsIdle shape)"
            ));
        }

        // (4) The original coverage rule: some prior observation must cover the
        //     reported latest_fact_seq (catches the injection where the real
        //     watermark is high and the observation is stale/low).
        let covered = world.log[..idx].iter().any(|e| {
            matches!(
                e,
                SimEvent::ObservationRecorded { task_id: t, fact_seq: f }
                    if t == task_id && *f >= *latest_fact_seq
            )
        });
        if !covered {
            return Some(format!(
                "Dispatcher inferred idle for task {task_id} (observation watermark={observed_seq}, fact watermark={latest_fact_seq}, derived={derived_watermark}) without a prior ObservationRecorded covering fact_seq {latest_fact_seq} (TreatMissingObservationAsIdle shape)"
            ));
        }
    }
    None
}

/// Invariant 4: cross-loop ordering must be carried by sequence numbers and
/// record positions, never by wall-clock assumptions.
///
/// Rules: accepted gates need `checkpoint_seq > 0`; the gate must judge a
/// `ReportWritten` whose exact tuple `(task_id, revision, commit,
/// turn_seq == checkpoint_seq)` is strictly prior to the gate; and the
/// matching `TurnCheckpoint` `(task_id, seq == checkpoint_seq, commit)` must
/// strictly precede that report. This closes the shape where a *later*
/// checkpoint is cited to validate a pre-checkpoint (`turn_seq == 0`) report.
/// A landing must use the latest accepted verdict for its task (no stale
/// revision / wrong base).
fn check_cross_loop_ordering(world: &WorldState) -> Option<String> {
    for (gate_idx, ev) in world.log.iter().enumerate() {
        let SimEvent::TaskGated {
            task_id,
            revision,
            checkpoint_seq,
            commit,
            accepted: true,
        } = ev
        else {
            continue;
        };
        if *checkpoint_seq == 0 {
            return Some(format!(
                "accepted TaskGated task {task_id} rev {revision} at log #{} cites checkpoint_seq=0: a pre-checkpoint report was gated (GateWithoutCheckpointSeq shape)",
                gate_idx + 1
            ));
        }
        // (a) The verdict must name a ReportWritten with the same task/revision/
        //     commit and `turn_seq == checkpoint_seq`, appended before the gate.
        let report_idx = world.log[..gate_idx]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(r_idx, e)| match e {
                SimEvent::ReportWritten {
                    task_id: t,
                    revision: r,
                    turn_seq,
                    commit: c,
                } if t == task_id
                    && r == revision
                    && *turn_seq == *checkpoint_seq
                    && c == commit =>
                {
                    Some(r_idx)
                }
                _ => None,
            });
        let Some(report_idx) = report_idx else {
            return Some(format!(
                "TaskGated task {task_id} rev {revision} checkpoint_seq {checkpoint_seq} commit `{commit}` at log #{} has no prior ReportWritten matching (task, revision, turn_seq==checkpoint_seq, commit): a later checkpoint cannot validate a pre-checkpoint report (GateWithoutCheckpointSeq ordering shape)",
                gate_idx + 1
            ));
        };
        // (b) The matching TurnCheckpoint must precede that ReportWritten.
        let has_prior_checkpoint = world.log[..report_idx].iter().any(|e| {
            matches!(
                e,
                SimEvent::TurnCheckpoint { task_id: t, seq: s, commit: c }
                    if t == task_id && *s == *checkpoint_seq && c == commit
            )
        });
        if !has_prior_checkpoint {
            return Some(format!(
                "TaskGated task {task_id} rev {revision} cites checkpoint seq {checkpoint_seq} commit `{commit}` but the matching ReportWritten at log #{} is not preceded by the matching TurnCheckpoint: checkpoint/report ordering is contradicted",
                report_idx + 1
            ));
        }
    }

    for (landing_idx, ev) in world.log.iter().enumerate() {
        let SimEvent::TaskLanded {
            task_id,
            revision,
            main_commit,
        } = ev
        else {
            continue;
        };
        let prior_gates: Vec<(usize, u32, String)> = world.log[..landing_idx]
            .iter()
            .enumerate()
            .filter_map(|(gate_idx, e)| match e {
                SimEvent::TaskGated {
                    task_id: t,
                    revision: r,
                    commit: c,
                    accepted: true,
                    ..
                } if t == task_id => Some((gate_idx, *r, c.clone())),
                _ => None,
            })
            .collect();
        let Some(matching) = prior_gates
            .iter()
            .rev()
            .find(|(_, r, c)| r == revision && c == main_commit)
        else {
            // A missing gate chain is reported by the LatestState checker.
            continue;
        };
        if let Some((last_idx, last_rev, _)) = prior_gates.iter().last()
            && *last_idx != matching.0
        {
            return Some(format!(
                "TaskLanded task {task_id} rev {revision} lands verdict at log #{} while a newer accepted gate rev {last_rev} exists at log #{} (stale report revision)",
                matching.0 + 1,
                last_idx + 1
            ));
        }
    }
    None
}

/// Invariant 5: every wait recorded in the log or in the active task
/// projection must name an event with a live producer.
fn check_dead_producer_wait(world: &WorldState) -> Option<String> {
    for ev in &world.log {
        if let SimEvent::TaskWaitStarted { awaited_event, .. } = ev
            && !is_live_producer_event(awaited_event)
        {
            return Some(format!(
                "task waits for event `{awaited_event}` with no live producer in the Bridge/Observer/Dispatcher/Integrator/Owner registry (retired-producer shape, e.g. deleted idle auto-merge)"
            ));
        }
    }
    if let Some(name) = &world.task.awaited_event
        && !is_live_producer_event(name)
    {
        return Some(format!("active task awaits `{name}` with no live producer"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{CasLanding, SimCommand};

    fn violation_id(world: &WorldState) -> Option<InvariantId> {
        check_all_invariants(0, world).map(|v| v.invariant)
    }

    #[test]
    fn failed_stop_confirmed_is_intent_violation() {
        let mut world = WorldState::default();
        world.commands.push(SimCommand {
            id: 1,
            task_id: 1,
            kind: CommandKind::Stop,
            status: CommandStatus::Failed,
        });
        world.log.push(SimEvent::CommandFinished {
            cmd_id: 1,
            succeeded: false,
        });
        world.task.task_id = 1;
        world.task.stop_status = StopLifecycle::Confirmed;
        world.task.last_stop_cmd_id = Some(1);
        assert_eq!(violation_id(&world), Some(InvariantId::IntentIsNotOutcome));
    }

    #[test]
    fn successful_stop_confirmed_passes_intent() {
        let mut world = WorldState::default();
        world.commands.push(SimCommand {
            id: 1,
            task_id: 1,
            kind: CommandKind::Stop,
            status: CommandStatus::Succeeded,
        });
        world.log.push(SimEvent::CommandFinished {
            cmd_id: 1,
            succeeded: true,
        });
        world.task.task_id = 1;
        world.task.stop_status = StopLifecycle::Confirmed;
        world.task.last_stop_cmd_id = Some(1);
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn start_and_input_confirmations_require_success_records() {
        let mut world = WorldState::default();
        world.commands.push(SimCommand {
            id: 1,
            task_id: 1,
            kind: CommandKind::Start,
            status: CommandStatus::Failed,
        });
        world.log.push(SimEvent::CommandFinished {
            cmd_id: 1,
            succeeded: false,
        });
        world.task.task_id = 1;
        world.task.start_cmd_id = Some(1);
        world.task.start_confirmed = true;
        assert_eq!(violation_id(&world), Some(InvariantId::IntentIsNotOutcome));
    }

    #[test]
    fn forking_owner_overwrite_is_latest_state_violation() {
        let mut world = WorldState::default();
        // Owner move c0 -> c1 with a clean parent edge.
        let owner_commit = world.git.mint_commit("c0");
        assert_eq!(owner_commit, "c1");
        assert!(world.git.cas_push("c0", &owner_commit));
        world.log.push(SimEvent::OwnerMoved {
            new_main: owner_commit.clone(),
            parent: "c0".to_string(),
        });
        // Buggy integrator blind-overwrites main with a worker commit forked
        // from the old base c0, never descending from owner tip c1.
        let fork_commit = world.git.mint_commit("c0");
        assert_eq!(fork_commit, "c2");
        world.git.blind_overwrite_main(&fork_commit);
        assert!(!world.git.is_ancestor(&owner_commit, &world.git.main_sha));
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }

    #[test]
    fn owner_move_that_stays_on_chain_passes() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        world.log.push(SimEvent::OwnerMoved {
            new_main: c1.clone(),
            parent: "c0".to_string(),
        });
        let c2 = world.git.mint_commit(&c1);
        assert!(world.git.cas_push(&c1, &c2));
        world.log.push(SimEvent::OwnerMoved {
            new_main: c2,
            parent: c1,
        });
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn landing_without_gate_chain_is_latest_state_violation() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        world.log.push(SimEvent::TaskLanded {
            task_id: 1,
            revision: 1,
            main_commit: c1,
        });
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }

    #[test]
    fn dropped_unlogged_cas_after_supersede_is_latest_state_violation() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        world.log.push(SimEvent::TaskSuperseded {
            task_id: 1,
            reason: "unlogged_cas_landing_dropped".to_string(),
            commit: c1.clone(),
        });
        world.task.task_id = 2;
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }

    #[test]
    fn pending_unlogged_cas_landing_is_allowed() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        world.unlogged_cas_landing = Some(CasLanding {
            task_id: 1,
            revision: 1,
            commit: c1,
        });
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn idle_inference_without_covering_observation_is_absence_violation() {
        let mut world = WorldState::default();
        world.log.push(SimEvent::TaskInferredIdle {
            task_id: 1,
            observed_seq: 0,
            latest_fact_seq: 3,
        });
        assert_eq!(violation_id(&world), Some(InvariantId::AbsenceIsNotState));
    }

    #[test]
    fn idle_inference_covered_by_observation_passes() {
        let mut world = WorldState::default();
        world.log.push(SimEvent::ObservationRecorded {
            task_id: 1,
            fact_seq: 3,
        });
        world.log.push(SimEvent::TaskInferredIdle {
            task_id: 1,
            observed_seq: 3,
            latest_fact_seq: 3,
        });
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn gate_with_zero_checkpoint_seq_is_cross_loop_violation() {
        let mut world = WorldState::default();
        world.log.push(SimEvent::TaskGated {
            task_id: 1,
            revision: 1,
            checkpoint_seq: 0,
            commit: "c0".to_string(),
            accepted: true,
        });
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::NoCrossLoopOrderingAssumption)
        );
    }

    #[test]
    fn gate_after_real_checkpoint_and_report_passes_ordering() {
        let mut world = WorldState::default();
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: "c1".to_string(),
        });
        world.log.push(SimEvent::ReportWritten {
            task_id: 1,
            revision: 1,
            turn_seq: 1,
            commit: "c1".to_string(),
        });
        world.log.push(SimEvent::TaskGated {
            task_id: 1,
            revision: 1,
            checkpoint_seq: 1,
            commit: "c1".to_string(),
            accepted: true,
        });
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn stale_revision_landing_is_cross_loop_violation() {
        let mut world = WorldState::default();
        // First verdict rev1 on c1 with its checkpoint and matching report.
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: "c1".to_string(),
        });
        world.log.push(SimEvent::ReportWritten {
            task_id: 1,
            revision: 1,
            turn_seq: 1,
            commit: "c1".to_string(),
        });
        world.log.push(SimEvent::TaskGated {
            task_id: 1,
            revision: 1,
            checkpoint_seq: 1,
            commit: "c1".to_string(),
            accepted: true,
        });
        // Newer report rev2 + checkpoint c2 + gate rev2.
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 3,
            commit: "c2".to_string(),
        });
        world.log.push(SimEvent::ReportWritten {
            task_id: 1,
            revision: 2,
            turn_seq: 3,
            commit: "c2".to_string(),
        });
        world.log.push(SimEvent::TaskGated {
            task_id: 1,
            revision: 2,
            checkpoint_seq: 3,
            commit: "c2".to_string(),
            accepted: true,
        });
        // Landing still names the stale rev1/c1 verdict.
        world.log.push(SimEvent::TaskLanded {
            task_id: 1,
            revision: 1,
            main_commit: "c1".to_string(),
        });
        // Put c1 on main ancestry so LatestState ancestry passes; the stale
        // ordering rule must still fire as CrossLoop.
        let c1 = world.git.mint_commit("c0");
        assert_eq!(c1, "c1");
        world.git.blind_overwrite_main("c1");
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::NoCrossLoopOrderingAssumption)
        );
    }

    #[test]
    fn wait_on_retired_auto_merge_is_dead_producer_violation() {
        let mut world = WorldState::default();
        world.log.push(SimEvent::TaskWaitStarted {
            task_id: 1,
            awaited_event: event_names::RETIRED_AUTO_MERGE.to_string(),
        });
        world.task.awaited_event = Some(event_names::RETIRED_AUTO_MERGE.to_string());
        assert_eq!(violation_id(&world), Some(InvariantId::NoDeadProducerWait));
    }

    #[test]
    fn wait_on_command_finished_passes_registry() {
        let mut world = WorldState::default();
        world.log.push(SimEvent::TaskWaitStarted {
            task_id: 1,
            awaited_event: event_names::COMMAND_FINISHED.to_string(),
        });
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn registry_lists_every_live_tag_and_excludes_retired() {
        for name in [
            event_names::EXECUTION_STARTED,
            event_names::TURN_CHECKPOINT,
            event_names::REPORT_WRITTEN,
            event_names::OBSERVATION_RECORDED,
            event_names::COMMAND_FINISHED,
            event_names::TASK_INFERRED_IDLE,
            event_names::TASK_WAIT_STARTED,
            event_names::TASK_GATED,
            event_names::TASK_LANDED,
            event_names::TASK_SUPERSEDED,
            event_names::OWNER_MOVED,
        ] {
            assert!(
                is_live_producer_event(name),
                "missing live producer for {name}"
            );
        }
        for retired in RETIRED_PRODUCER_EVENTS {
            assert!(!is_live_producer_event(retired));
        }
    }

    #[test]
    fn wall_clock_skew_never_changes_verdict() {
        let mut world = WorldState::default();
        let owner_commit = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &owner_commit));
        world.log.push(SimEvent::OwnerMoved {
            new_main: owner_commit,
            parent: "c0".to_string(),
        });
        let fork = world.git.mint_commit("c0");
        world.git.blind_overwrite_main(&fork);
        let baseline = violation_id(&world);
        for skew in [0_i64, 1, 5_000, -5_000, 1_000_000, -1_000_000] {
            world.wall_clock_skew_ms = skew;
            assert_eq!(
                violation_id(&world),
                baseline,
                "skew {skew} changed verdict"
            );
        }
        assert_eq!(baseline, Some(InvariantId::LatestStateIsNotEvidence));
    }

    // --- Codex R1 P1 regression tests (six findings + P2 dead branch) ---

    #[test]
    fn later_checkpoint_cannot_validate_precheckpoint_report() {
        let mut world = WorldState::default();
        // The agent's only report is the pre-checkpoint one (turn_seq == 0)
        // written on the worker base c0.
        world.log.push(SimEvent::ReportWritten {
            task_id: 1,
            revision: 1,
            turn_seq: 0,
            commit: "c0".to_string(),
        });
        // A LATER checkpoint is minted on a fresh commit c1 (not pushed to
        // main, so the LatestState orphan rule does not pre-empt).
        let c1 = world.git.mint_commit("c0");
        assert_eq!(c1, "c1");
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        // The gate cites the later checkpoint/commit while judging rev 1.
        // There is no ReportWritten with turn_seq == 1 / commit c1.
        world.log.push(SimEvent::TaskGated {
            task_id: 1,
            revision: 1,
            checkpoint_seq: 1,
            commit: c1,
            accepted: true,
        });
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::NoCrossLoopOrderingAssumption)
        );
    }

    #[test]
    fn full_checkpoint_report_gate_chain_in_order_passes() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        world.log.push(SimEvent::ReportWritten {
            task_id: 1,
            revision: 1,
            turn_seq: 1,
            commit: c1.clone(),
        });
        world.log.push(SimEvent::TaskGated {
            task_id: 1,
            revision: 1,
            checkpoint_seq: 1,
            commit: c1,
            accepted: true,
        });
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn idle_inference_stale_observed_and_underreported_watermark_fails() {
        let mut world = WorldState::default();
        // Real prior facts for task 1 advance the derived watermark to log pos 2.
        world.log.push(SimEvent::ExecutionStarted { task_id: 1 });
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: "c1".to_string(),
        });
        // A stale zero-watermark observation exists, matching observed_seq=0.
        world.log.push(SimEvent::ObservationRecorded {
            task_id: 1,
            fact_seq: 0,
        });
        // The idle forges the fact watermark downward to 0 as well.
        world.log.push(SimEvent::TaskInferredIdle {
            task_id: 1,
            observed_seq: 0,
            latest_fact_seq: 0,
        });
        assert_eq!(violation_id(&world), Some(InvariantId::AbsenceIsNotState));
        let detail = check_absence_is_not_state(&world).expect("absence violation");
        assert!(
            detail.contains("derives a fact watermark of 2"),
            "unexpected detail: {detail}"
        );
    }

    #[test]
    fn idle_inference_forged_high_fact_watermark_still_needs_fresh_observation() {
        let mut world = WorldState::default();
        // One real fact at log position 1 derives watermark 1.
        world.log.push(SimEvent::ExecutionStarted { task_id: 1 });
        // Stale observation at fact_seq 0.
        world.log.push(SimEvent::ObservationRecorded {
            task_id: 1,
            fact_seq: 0,
        });
        // Forged upward latest_fact_seq cannot rescue the stale observed_seq.
        world.log.push(SimEvent::TaskInferredIdle {
            task_id: 1,
            observed_seq: 0,
            latest_fact_seq: 99,
        });
        assert_eq!(violation_id(&world), Some(InvariantId::AbsenceIsNotState));
    }

    #[test]
    fn idle_inference_matching_derived_watermark_passes() {
        let mut world = WorldState::default();
        world.log.push(SimEvent::ExecutionStarted { task_id: 1 });
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: "c1".to_string(),
        });
        world.log.push(SimEvent::ObservationRecorded {
            task_id: 1,
            fact_seq: 2,
        });
        world.log.push(SimEvent::TaskInferredIdle {
            task_id: 1,
            observed_seq: 2,
            latest_fact_seq: 2,
        });
        assert_eq!(violation_id(&world), None);
    }

    #[test]
    fn orphan_main_commit_with_cleared_pending_is_latest_state_violation() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1)); // c1 is now on main ancestry
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        // No TaskLanded; the pending slot was cleared; no TaskSuperseded.
        world.unlogged_cas_landing = None;
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }

    #[test]
    fn superseded_orphan_with_lingering_pending_is_latest_state_violation() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        world.log.push(SimEvent::TaskSuperseded {
            task_id: 1,
            reason: "unlogged_cas_landing_dropped".to_string(),
            commit: c1.clone(),
        });
        // A stale pending entry still names the landing and was not cleared.
        world.unlogged_cas_landing = Some(CasLanding {
            task_id: 1,
            revision: 1,
            commit: c1,
        });
        world.task.task_id = 2;
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }

    #[test]
    fn orphan_with_mismatched_pending_is_latest_state_violation() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1,
        });
        // The active task moved on; the pending slot now belongs to task 2
        // and a different commit.
        world.unlogged_cas_landing = Some(CasLanding {
            task_id: 2,
            revision: 1,
            commit: "c9".to_string(),
        });
        world.task.task_id = 2;
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }

    #[test]
    fn cross_task_command_confirmation_is_intent_violation() {
        for kind in [CommandKind::Start, CommandKind::Input, CommandKind::Stop] {
            let mut world = WorldState::default();
            // The confirmed command row belongs to task 2 while the active
            // projection is task 1; the command itself is fully consistent.
            world.commands.push(SimCommand {
                id: 1,
                task_id: 2,
                kind,
                status: CommandStatus::Succeeded,
            });
            world.log.push(SimEvent::CommandFinished {
                cmd_id: 1,
                succeeded: true,
            });
            world.task.task_id = 1;
            match kind {
                CommandKind::Start => {
                    world.task.start_cmd_id = Some(1);
                    world.task.start_confirmed = true;
                }
                CommandKind::Input => {
                    world.task.input_cmd_id = Some(1);
                    world.task.input_confirmed = true;
                }
                CommandKind::Stop => {
                    world.task.last_stop_cmd_id = Some(1);
                    world.task.stop_status = StopLifecycle::Confirmed;
                }
            }
            assert_eq!(
                violation_id(&world),
                Some(InvariantId::IntentIsNotOutcome),
                "cross-task {kind:?} confirmation must be IntentIsNotOutcome"
            );
            let detail = check_intent_is_not_outcome(&world).expect("intent violation");
            assert!(
                detail.contains("owned by task 2"),
                "cross-task {kind:?} detail was: {detail}"
            );
        }
    }

    #[test]
    fn owner_moved_to_unknown_commit_is_latest_state_violation() {
        let mut world = WorldState::default();
        // `missing` was never minted into the parent DAG; the strict
        // is_ancestor must not self-match it.
        world.log.push(SimEvent::OwnerMoved {
            new_main: "missing".to_string(),
            parent: "c0".to_string(),
        });
        assert_eq!(
            violation_id(&world),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }
}
