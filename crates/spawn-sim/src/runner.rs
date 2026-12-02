//! Deterministic tick interleaving and chaos execution engine.
//!
//! Each run fresh-seeds a [`SimRng`] and interleaves the five loop roles with
//! SplitMix64-driven choices. The engine itself is invariant-clean unless an
//! explicit [`InjectedBug`] is active; injected bugs append the same kind of
//! contradictory records a real defective loop would, so the checkers in
//! [`crate::invariants`] catch them from evidence rather than from flags.

use serde::{Deserialize, Serialize};

use crate::faults::{FaultConfig, FaultEvent};
use crate::invariants::{InvariantId, check_all_invariants};
use crate::rng::SimRng;
use crate::world::{
    CasLanding, CommandKind, CommandStatus, GateRecord, INITIAL_TASK_ID, LoopRole, SimCommand,
    SimEvent, StopLifecycle, WorldState, event_names,
};

/// Deliberate §14 anti-pattern injections used to verify simulator fault-finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectedBug {
    /// Dispatcher marks stop confirmed even when the `Stop` command failed.
    CountFailedStopAsDone,
    /// Integrator gates a pre-checkpoint report (`checkpoint_seq == 0`).
    GateWithoutCheckpointSeq,
    /// Dispatcher assumes idle/ready when no observation covers latest facts.
    TreatMissingObservationAsIdle,
    /// Integrator skips the CAS/ancestry check and blind-overwrites moved `main`.
    SkipCasMainCheck,
    /// Integrator drops an already-pushed unlogged CAS landing after a crash.
    DropLandedRecovery,
    /// Dispatcher blocks waiting for the retired `auto_merge` producer.
    WaitOnRetiredAutoMerge,
}

/// One canonical bug-verification case shared by the CLI and the test suite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BugCase {
    /// Deliberate injection.
    pub bug: InjectedBug,
    /// Invariant the upgraded evidence checks must raise for this bug.
    pub expected_invariant: InvariantId,
    /// Fault probabilities used for the search run.
    pub faults: FaultConfig,
}

/// The six canonical §14 bug cases with the required (upgraded) mapping:
///
/// - `CountFailedStopAsDone`      → [`InvariantId::IntentIsNotOutcome`]
/// - `GateWithoutCheckpointSeq`   → [`InvariantId::NoCrossLoopOrderingAssumption`]
/// - `TreatMissingObservationAsIdle` → [`InvariantId::AbsenceIsNotState`]
/// - `SkipCasMainCheck`          → [`InvariantId::LatestStateIsNotEvidence`]
/// - `DropLandedRecovery`         → [`InvariantId::LatestStateIsNotEvidence`]
/// - `WaitOnRetiredAutoMerge`      → [`InvariantId::NoDeadProducerWait`]
#[must_use]
pub fn bug_cases() -> Vec<BugCase> {
    vec![
        BugCase {
            bug: InjectedBug::CountFailedStopAsDone,
            expected_invariant: InvariantId::IntentIsNotOutcome,
            faults: FaultConfig {
                failed_command_pct: 100,
                ..FaultConfig::default()
            },
        },
        BugCase {
            bug: InjectedBug::GateWithoutCheckpointSeq,
            expected_invariant: InvariantId::NoCrossLoopOrderingAssumption,
            faults: FaultConfig {
                pre_checkpoint_report_pct: 100,
                ..FaultConfig::default()
            },
        },
        BugCase {
            bug: InjectedBug::TreatMissingObservationAsIdle,
            expected_invariant: InvariantId::AbsenceIsNotState,
            faults: FaultConfig::default(),
        },
        BugCase {
            bug: InjectedBug::SkipCasMainCheck,
            expected_invariant: InvariantId::LatestStateIsNotEvidence,
            faults: FaultConfig {
                pre_checkpoint_report_pct: 0,
                concurrent_owner_push_pct: 90,
                ..FaultConfig::default()
            },
        },
        BugCase {
            bug: InjectedBug::DropLandedRecovery,
            expected_invariant: InvariantId::LatestStateIsNotEvidence,
            faults: FaultConfig {
                pre_checkpoint_report_pct: 0,
                crash_after_cas_pct: 100,
                concurrent_owner_push_pct: 0,
                ..FaultConfig::default()
            },
        },
        BugCase {
            bug: InjectedBug::WaitOnRetiredAutoMerge,
            expected_invariant: InvariantId::NoDeadProducerWait,
            faults: FaultConfig::default(),
        },
    ]
}

/// Simulation configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimConfig {
    /// Deterministic PRNG seed.
    pub seed: u64,
    /// Maximum interleaved steps.
    pub max_steps: usize,
    /// Fault injection probabilities.
    pub faults: FaultConfig,
    /// Optional deliberate bug to prove invariant enforcement catches it.
    pub bug_injection: Option<InjectedBug>,
}

/// One executed step recorded in the counterexample trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceStep {
    /// Step number.
    pub step: usize,
    /// Actor executing this step.
    pub actor: LoopRole,
    /// Summary of action taken.
    pub summary: String,
}

/// Result of running a [`Simulation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimReport {
    /// Seed used.
    pub seed: u64,
    /// Total steps executed before completion or invariant failure.
    pub steps_executed: usize,
    /// Total events appended to the causal log.
    pub events_recorded: usize,
    /// Landings cleanly completed.
    pub landings_completed: usize,
    /// Stop commands retried after failure.
    pub stop_retries: usize,
    /// Start commands retried after failure.
    pub start_retries: usize,
    /// Input commands retried after failure.
    pub input_retries: usize,
    /// Unlogged CAS pushes reconciled from the DAG after crash.
    pub crash_recoveries: usize,
    /// Successful Start command outcomes.
    pub start_succeeded: usize,
    /// Successful Input command outcomes.
    pub input_succeeded: usize,
    /// Explicit idle inferences appended (covered ones are legal).
    pub idle_inferences: usize,
    /// Total injected fault events.
    pub faults_injected: usize,
    /// First invariant violation found, if any.
    pub violation: Option<crate::invariants::InvariantViolation>,
    /// Chronological trace of steps executed.
    pub trace: Vec<TraceStep>,
    /// Injected fault events.
    pub faults: Vec<FaultEvent>,
}

/// Deterministic cross-loop chaos simulator.
pub struct Simulation;

impl Simulation {
    /// Execute a deterministic chaos run from `config`.
    ///
    /// Identical `config` values produce byte-identical reports: the PRNG is
    /// freshly seeded per run and no wall clock or environment input is read.
    #[must_use]
    pub fn run(config: &SimConfig) -> SimReport {
        let mut rng = SimRng::new(config.seed);
        let mut world = WorldState::default();
        // The first task is always task 1; the evidence replay anchors its
        // reconstructed window at the same shared constant.
        world.task.task_id = INITIAL_TASK_ID;

        let mut trace = Vec::new();
        let mut fault_log = Vec::new();
        let roles = [
            LoopRole::Bridge,
            LoopRole::Observer,
            LoopRole::Dispatcher,
            LoopRole::Integrator,
            LoopRole::Owner,
        ];

        let mut violation = None;
        let mut steps_executed = config.max_steps;

        for step in 0..config.max_steps {
            world.db_clock_ms = world.db_clock_ms.saturating_add(250);
            let skew_bound = config.faults.max_clock_skew_ms.unsigned_abs();
            if skew_bound > 0 {
                let magnitude = rng.next_u64() % (skew_bound + 1);
                let magnitude_i64 = i64::try_from(magnitude).unwrap_or(i64::MAX);
                world.wall_clock_skew_ms = if rng.chance(50) {
                    magnitude_i64
                } else {
                    magnitude_i64.saturating_neg()
                };
            } else {
                world.wall_clock_skew_ms = 0;
            }

            let actor = roles[rng.gen_index(roles.len())];
            let summary = step_actor(step, actor, config, &mut rng, &mut world, &mut fault_log);
            trace.push(TraceStep {
                step,
                actor,
                summary,
            });

            if let Some(found) = check_all_invariants(step, &world) {
                violation = Some(found);
                steps_executed = step + 1;
                break;
            }
        }

        let idle_inferences = world
            .log
            .iter()
            .filter(|ev| matches!(ev, SimEvent::TaskInferredIdle { .. }))
            .count();

        SimReport {
            seed: config.seed,
            steps_executed,
            events_recorded: world.log.len(),
            landings_completed: world.landings_completed,
            stop_retries: world.stop_retries,
            start_retries: world.start_retries,
            input_retries: world.input_retries,
            crash_recoveries: world.crash_recoveries,
            start_succeeded: world.start_succeeded,
            input_succeeded: world.input_succeeded,
            idle_inferences,
            faults_injected: fault_log.len(),
            violation,
            trace,
            faults: fault_log,
        }
    }
}

fn step_actor(
    step: usize,
    actor: LoopRole,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    match actor {
        LoopRole::Bridge => step_bridge(step, config, rng, world, fault_log),
        LoopRole::Observer => step_observer(world),
        LoopRole::Dispatcher => step_dispatcher(step, config, rng, world, fault_log),
        LoopRole::Integrator => step_integrator(step, config, rng, world, fault_log),
        LoopRole::Owner => step_owner(step, config, rng, world, fault_log),
    }
}

/// Push a command row and record that the task now waits for its completion.
fn issue_command(world: &mut WorldState, kind: CommandKind) -> u64 {
    world.next_cmd_id += 1;
    let id = world.next_cmd_id;
    let task_id = world.task.task_id;
    world.commands.push(SimCommand {
        id,
        task_id,
        kind,
        status: CommandStatus::Queued,
    });
    world.task.awaited_event = Some(event_names::COMMAND_FINISHED.to_string());
    world.record_meta(SimEvent::TaskWaitStarted {
        task_id,
        awaited_event: event_names::COMMAND_FINISHED.to_string(),
    });
    id
}

fn step_bridge(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    // 1. Complete the oldest queued command (FIFO claim).
    if let Some(pos) = world
        .commands
        .iter()
        .position(|c| c.status == CommandStatus::Queued)
    {
        let (cmd_id, kind, task_id) = {
            let cmd = &world.commands[pos];
            (cmd.id, cmd.kind, cmd.task_id)
        };
        let failed = rng.chance(config.faults.failed_command_pct);
        world.commands[pos].status = if failed {
            CommandStatus::Failed
        } else {
            CommandStatus::Succeeded
        };
        let seq = world.append(SimEvent::CommandFinished {
            cmd_id,
            succeeded: !failed,
        });
        if task_id == world.task.task_id {
            world.task.latest_fact_seq = seq;
        }
        if failed {
            fault_log.push(FaultEvent {
                step,
                detail: format!("command #{cmd_id} ({kind:?}) finished Failed"),
            });
            return format!("command #{cmd_id} ({kind:?}) failed");
        }
        match kind {
            CommandKind::Start => {
                world.start_succeeded += 1;
                if task_id == world.task.task_id {
                    world.record_fact(SimEvent::ExecutionStarted { task_id });
                }
                format!("Start #{cmd_id} succeeded; execution started for task {task_id}")
            }
            CommandKind::Input => {
                world.input_succeeded += 1;
                format!("Input #{cmd_id} delivered for task {task_id}")
            }
            CommandKind::Stop => {
                world.stop_succeeded += 1;
                format!("Stop #{cmd_id} succeeded for task {task_id}")
            }
        }
    } else {
        // 2. No command pending: advance the turn with a checkpoint + report.
        advance_turn(step, config, rng, world, fault_log)
    }
}

fn advance_turn(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    let tid = world.task.task_id;
    if !world.task.start_confirmed
        || world.task.latest_checkpoint_commit.is_some()
        || world.task.landed
    {
        return "bridge idle: waiting for Start confirmation or next task".to_string();
    }

    // Injected shape: an agent writes report rev 1 against the worker base
    // before any TurnCheckpoint exists (turn_seq == 0).
    if rng.chance(config.faults.pre_checkpoint_report_pct) && world.task.report_revision == 0 {
        let base = world.git.worker_base.clone();
        world.task.report_revision = 1;
        world.task.report_commit = Some(base.clone());
        world.task.report_checkpoint_seq = 0;
        world.record_fact(SimEvent::ReportWritten {
            task_id: tid,
            revision: 1,
            turn_seq: 0,
            commit: base.clone(),
        });
        fault_log.push(FaultEvent {
            step,
            detail: format!("pre-checkpoint report rev=1 written on {base}"),
        });
        return format!("injected pre-checkpoint report rev=1 on {base}");
    }

    let parent = world.git.worker_head.clone();
    let commit = world.git.mint_commit(parent);
    world.git.worker_head.clone_from(&commit);
    let seq = (world.log.len() + 1) as u64;
    world.task.latest_checkpoint_seq = seq;
    world.task.latest_checkpoint_commit = Some(commit.clone());

    let next_rev = world.task.report_revision + 1;
    world.task.report_revision = next_rev;
    world.task.report_commit = Some(commit.clone());
    world.task.report_checkpoint_seq = seq;
    world.record_fact(SimEvent::TurnCheckpoint {
        task_id: tid,
        seq,
        commit: commit.clone(),
    });
    world.record_fact(SimEvent::ReportWritten {
        task_id: tid,
        revision: next_rev,
        turn_seq: seq,
        commit: commit.clone(),
    });
    format!("turn checkpoint seq={seq} commit={commit} report rev={next_rev}")
}

fn step_observer(world: &mut WorldState) -> String {
    let latest = world.task.latest_fact_seq;
    if world.task.latest_observed_seq == Some(latest) {
        return "observer caught up".to_string();
    }
    let tid = world.task.task_id;
    world.task.latest_observed_seq = Some(latest);
    world.record_meta(SimEvent::ObservationRecorded {
        task_id: tid,
        fact_seq: latest,
    });
    format!("observed fact_seq={latest}")
}

fn step_dispatcher(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    // Deliberate bug manifestations emit the contradictory evidence event.
    if let Some(summary) = dispatcher_inject_bug(config, world) {
        return summary;
    }

    // Correct idle inference is allowed only when an observation covers the
    // current fact watermark; the event itself carries both watermarks.
    maybe_infer_idle(rng, world);

    if rng.chance(config.faults.dropped_notify_pct) {
        fault_log.push(FaultEvent {
            step,
            detail: "LISTEN spawn_events wakeup dropped; dispatcher falls back to watermark poll"
                .to_string(),
        });
    }

    if let Some(summary) = process_stop_outcome(config, world) {
        return summary;
    }

    if world.task.stop_status == StopLifecycle::Idle && rng.chance(30) {
        let id = issue_command(world, CommandKind::Stop);
        world.task.stop_status = StopLifecycle::Requested;
        world.task.last_stop_cmd_id = Some(id);
        return format!("queued Stop #{id}");
    }

    drive_start_input(world)
}

/// Top-of-dispatcher injections whose contradiction is visible in the log.
fn dispatcher_inject_bug(config: &SimConfig, world: &mut WorldState) -> Option<String> {
    match config.bug_injection {
        Some(InjectedBug::WaitOnRetiredAutoMerge) => {
            let name = event_names::RETIRED_AUTO_MERGE;
            world.task.awaited_event = Some(name.to_string());
            world.record_meta(SimEvent::TaskWaitStarted {
                task_id: world.task.task_id,
                awaited_event: name.to_string(),
            });
            Some("bug: dispatcher waits on retired `auto_merge` producer".to_string())
        }
        Some(InjectedBug::TreatMissingObservationAsIdle)
            if world.task.latest_observed_seq.unwrap_or(0) < world.task.latest_fact_seq =>
        {
            let observed = world.task.latest_observed_seq.unwrap_or(0);
            let latest = world.task.latest_fact_seq;
            let tid = world.task.task_id;
            world.record_meta(SimEvent::TaskInferredIdle {
                task_id: tid,
                observed_seq: observed,
                latest_fact_seq: latest,
            });
            Some(format!(
                "bug: inferred idle for task {tid} with observation watermark {observed} < fact watermark {latest}"
            ))
        }
        _ => None,
    }
}

/// Emit a legal idle inference when the latest observation covers all facts.
fn maybe_infer_idle(rng: &mut SimRng, world: &mut WorldState) {
    let covered = world
        .task
        .latest_observed_seq
        .is_some_and(|observed| observed >= world.task.latest_fact_seq);
    if covered && rng.chance(20) {
        let observed = world.task.latest_observed_seq.unwrap_or(0);
        let latest = world.task.latest_fact_seq;
        let tid = world.task.task_id;
        world.record_meta(SimEvent::TaskInferredIdle {
            task_id: tid,
            observed_seq: observed,
            latest_fact_seq: latest,
        });
    }
}

/// Fold the outcome of the latest Stop command from the queue (never the call).
fn process_stop_outcome(config: &SimConfig, world: &mut WorldState) -> Option<String> {
    if world.task.stop_status != StopLifecycle::Requested {
        return None;
    }
    let stop_id = world.task.last_stop_cmd_id?;
    let cmd = world.commands.iter().find(|c| c.id == stop_id).cloned()?;
    match cmd.status {
        CommandStatus::Queued => Some(format!("waiting on queued Stop #{stop_id}")),
        CommandStatus::Succeeded => {
            world.task.stop_status = StopLifecycle::Confirmed;
            world.task.awaited_event = None;
            Some(format!(
                "Stop #{stop_id} confirmed from successful CommandFinished"
            ))
        }
        CommandStatus::Failed => {
            if config.bug_injection == Some(InjectedBug::CountFailedStopAsDone) {
                world.task.stop_status = StopLifecycle::Confirmed;
                Some(format!("bug: counted failed Stop #{stop_id} as Confirmed"))
            } else {
                let new_id = issue_command(world, CommandKind::Stop);
                world.task.last_stop_cmd_id = Some(new_id);
                world.stop_retries += 1;
                Some(format!("Stop #{stop_id} failed; retried as #{new_id}"))
            }
        }
    }
}

/// Drive the Start → Input command lifecycle with failure retries.
fn drive_start_input(world: &mut WorldState) -> String {
    match world.task.start_cmd_id {
        None => {
            let id = issue_command(world, CommandKind::Start);
            world.task.start_cmd_id = Some(id);
            format!("queued Start #{id} for task {}", world.task.task_id)
        }
        Some(start_id) => {
            let Some(start_cmd) = world.commands.iter().find(|c| c.id == start_id).cloned() else {
                return format!("Start #{start_id} missing from command queue");
            };
            match start_cmd.status {
                CommandStatus::Queued => format!("waiting on queued Start #{start_id}"),
                CommandStatus::Failed => {
                    world.start_retries += 1;
                    let id = issue_command(world, CommandKind::Start);
                    world.task.start_cmd_id = Some(id);
                    format!("Start #{start_id} failed; retried as #{id}")
                }
                CommandStatus::Succeeded => {
                    world.task.start_confirmed = true;
                    drive_input(world, start_id)
                }
            }
        }
    }
}

/// Drive Input issuance and its failure retries after Start is confirmed.
fn drive_input(world: &mut WorldState, start_id: u64) -> String {
    match world.task.input_cmd_id {
        None => {
            let id = issue_command(world, CommandKind::Input);
            world.task.input_cmd_id = Some(id);
            format!("Start #{start_id} confirmed; queued Input #{id}")
        }
        Some(input_id) => {
            let Some(input_cmd) = world.commands.iter().find(|c| c.id == input_id).cloned() else {
                return format!("Input #{input_id} missing from command queue");
            };
            match input_cmd.status {
                CommandStatus::Queued => format!("waiting on queued Input #{input_id}"),
                CommandStatus::Failed => {
                    world.input_retries += 1;
                    let id = issue_command(world, CommandKind::Input);
                    world.task.input_cmd_id = Some(id);
                    format!("Input #{input_id} failed; retried as #{id}")
                }
                CommandStatus::Succeeded => {
                    world.task.input_confirmed = true;
                    format!("Input #{input_id} delivered and confirmed")
                }
            }
        }
    }
}

fn step_integrator(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    // 1. Crash recovery for an already-pushed CAS landing before TaskLanded.
    if let Some(landing) = world.unlogged_cas_landing.take() {
        return recover_unlogged_landing(step, config, world, fault_log, landing);
    }
    if world.task.landed || world.task.report_revision == 0 {
        return "integrator idle: no gated report pending".to_string();
    }
    // 2. Gate the current report (or emit the invalid zero-seq verdict bug).
    if world.task.gated.is_none() {
        return gate_current_report(config, world);
    }
    // 3. CAS landing.
    land_gated(step, config, rng, world, fault_log)
}

/// Reconcile a crash-window CAS landing: correct recovery records
/// `TaskLanded` from DAG evidence; the injected bug drops it into a
/// superseded task.
fn recover_unlogged_landing(
    step: usize,
    config: &SimConfig,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
    landing: CasLanding,
) -> String {
    // Ownership guard FIRST, before any bug branch: a pending slot belongs
    // to exactly one task window. If the active projection has already moved
    // to another task (a stale slot surviving a lost transition), recovery —
    // including the deliberate `DropLandedRecovery` injection — must not
    // mutate the active task's landed flag or id, must not log
    // `TaskSuperseded`/`TaskLanded` under the stale id, and must not call
    // `start_next_task` (which would advance the active window again).
    // Restore the slot as evidence; the LatestState invariant checker
    // rejects the cross-window contradiction after this step.
    if landing.task_id != world.task.task_id {
        let stale_task_id = landing.task_id;
        let active_task_id = world.task.task_id;
        world.unlogged_cas_landing = Some(landing);
        fault_log.push(FaultEvent {
            step,
            detail: format!(
                "recovery: stale unlogged CAS landing for task {stale_task_id} while active task is {active_task_id}; active projection untouched"
            ),
        });
        return format!(
            "recovery: stale pending landing for task {stale_task_id} ignored while active task is {active_task_id}; evidence retained"
        );
    }
    if config.bug_injection == Some(InjectedBug::DropLandedRecovery) {
        world.dropped_landings += 1;
        world.forgotten_cas_landings.push(landing.clone());
        world.record_fact(SimEvent::TaskSuperseded {
            task_id: landing.task_id,
            reason: "unlogged_cas_landing_dropped_by_buggy_recovery".to_string(),
            commit: landing.commit.clone(),
        });
        let tid = landing.task_id;
        world.start_next_task();
        return format!(
            "bug: dropped unlogged CAS landing `{}` for task {tid}; task superseded",
            landing.commit
        );
    }
    if world.git.is_ancestor(&landing.commit, &world.git.main_sha) {
        world.task.landed = true;
        world.landings_completed += 1;
        world.crash_recoveries += 1;
        world.record_fact(SimEvent::TaskLanded {
            task_id: landing.task_id,
            revision: landing.revision,
            main_commit: landing.commit.clone(),
        });
        world.start_next_task();
        return format!(
            "crash recovery recorded TaskLanded for `{}` (task {})",
            landing.commit, landing.task_id
        );
    }
    // The pushed commit is not reachable from main: retain the pending record
    // and retry rather than silently dropping it.
    world.unlogged_cas_landing = Some(landing);
    fault_log.push(FaultEvent {
        step,
        detail: "recovery: unlogged CAS commit not in main DAG; retained pending".to_string(),
    });
    "recovery: unlogged CAS commit not in main DAG; keeping pending".to_string()
}

/// A pre-checkpoint report reference found in the log.
struct PreReport {
    revision: u32,
    commit: String,
}

/// Find the latest `turn_seq == 0` report for `task_id` (the GateWithout
/// CheckpointSeq injection target).
fn latest_pre_checkpoint_report(world: &WorldState, task_id: u64) -> Option<PreReport> {
    world.log.iter().rev().find_map(|ev| match ev {
        SimEvent::ReportWritten {
            task_id: t,
            revision,
            turn_seq: 0,
            commit,
        } if *t == task_id => Some(PreReport {
            revision: *revision,
            commit: commit.clone(),
        }),
        _ => None,
    })
}

/// Record the gate verdict for the active report. The injected bug emits an
/// accepted `TaskGated` with `checkpoint_seq == 0` so the log checker catches
/// it directly.
fn gate_current_report(config: &SimConfig, world: &mut WorldState) -> String {
    let tid = world.task.task_id;
    if config.bug_injection == Some(InjectedBug::GateWithoutCheckpointSeq)
        && let Some(pre) = latest_pre_checkpoint_report(world, tid)
    {
        world.task.gated = Some(GateRecord {
            revision: pre.revision,
            checkpoint_seq: 0,
            commit: pre.commit.clone(),
            accepted: true,
        });
        world.record_fact(SimEvent::TaskGated {
            task_id: tid,
            revision: pre.revision,
            checkpoint_seq: 0,
            commit: pre.commit.clone(),
            accepted: true,
        });
        return format!(
            "bug: gated pre-checkpoint report rev={} on `{}` with checkpoint_seq=0",
            pre.revision, pre.commit
        );
    }

    let revision = world.task.report_revision;
    let checkpoint_seq = world.task.report_checkpoint_seq;
    let commit = world.task.report_commit.clone().unwrap_or_default();
    if checkpoint_seq == 0 {
        return "waiting for turn checkpoint before gating".to_string();
    }
    world.task.gated = Some(GateRecord {
        revision,
        checkpoint_seq,
        commit: commit.clone(),
        accepted: true,
    });
    world.record_fact(SimEvent::TaskGated {
        task_id: tid,
        revision,
        checkpoint_seq,
        commit: commit.clone(),
        accepted: true,
    });
    format!("gated rev={revision} checkpoint_seq={checkpoint_seq} commit=`{commit}`")
}

/// Execute the landing step: stale-verdict guard, optional CAS-skip bug,
/// compare-and-swap push, crash window, or `TaskLanded` record.
fn land_gated(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    let Some(gate) = world.task.gated.clone() else {
        return "integrator: gate record vanished".to_string();
    };
    if !gate.accepted {
        world.task.gated = None;
        return "gate rejected; no landing".to_string();
    }
    if world.task.report_revision != gate.revision {
        world.task.gated = None;
        return format!(
            "stale gate rev {} invalidated by report rev {}",
            gate.revision, world.task.report_revision
        );
    }

    if config.bug_injection == Some(InjectedBug::SkipCasMainCheck)
        && world.git.main_sha != world.git.worker_base
    {
        world.git.blind_overwrite_main(&gate.commit);
        return format!(
            "bug: SkipCasMainCheck blind-overwrote main with `{}` (main was `{}`, worker base `{}`)",
            gate.commit, world.git.main_sha, world.git.worker_base
        );
    }

    if !world
        .git
        .cas_push(&world.git.worker_base.clone(), &gate.commit)
    {
        // `main` moved concurrently (Owner push): rebase the worker onto the
        // new main and discard the stale verdict; a fresh checkpoint follows.
        world.task.gated = None;
        world.task.latest_checkpoint_commit = None;
        world.task.latest_checkpoint_seq = 0;
        world.task.report_revision = 0;
        world.task.report_commit = None;
        world.task.report_checkpoint_seq = 0;
        world.git.worker_base = world.git.main_sha.clone();
        world.git.worker_head = world.git.main_sha.clone();
        return "CAS rejected stale worker base; reset worker onto new main".to_string();
    }

    if rng.chance(config.faults.crash_after_cas_pct) {
        world.unlogged_cas_landing = Some(CasLanding {
            task_id: world.task.task_id,
            revision: gate.revision,
            commit: gate.commit.clone(),
        });
        fault_log.push(FaultEvent {
            step,
            detail: format!(
                "integrator crashed after CAS push of `{}` before TaskLanded",
                gate.commit
            ),
        });
        return format!(
            "crashed after CAS push `{}`; landing pending recovery",
            gate.commit
        );
    }

    let tid = world.task.task_id;
    world.task.landed = true;
    world.landings_completed += 1;
    world.record_fact(SimEvent::TaskLanded {
        task_id: tid,
        revision: gate.revision,
        main_commit: gate.commit.clone(),
    });
    world.start_next_task();
    format!("landed task #{tid} at `{}`", gate.commit)
}

fn step_owner(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    if rng.chance(config.faults.concurrent_owner_push_pct) {
        let expected = world.git.main_sha.clone();
        let new_main = world.git.mint_commit(expected.clone());
        if world.git.cas_push(&expected, &new_main) {
            world.record_fact(SimEvent::OwnerMoved {
                new_main: new_main.clone(),
                parent: expected,
            });
            fault_log.push(FaultEvent {
                step,
                detail: format!("owner concurrently pushed main -> `{new_main}`"),
            });
            return format!("owner pushed main -> `{new_main}`");
        }
    }
    "owner idle".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faults::FaultConfig;
    use crate::invariants::{InvariantId, check_all_invariants};
    use crate::world::{CasLanding, GateRecord, SimEvent, WorldState};

    fn recovery_config() -> SimConfig {
        SimConfig {
            seed: 1,
            max_steps: 1,
            faults: FaultConfig::default(),
            bug_injection: None,
        }
    }

    /// R2 finding 3 (runner side): a stale pending slot owned by task 1 while
    /// the active projection is task 2 must not mark task 2 landed, must not
    /// log task 1's `TaskLanded` through the active projection, and must not
    /// advance the active task id. The retained evidence is then caught by the
    /// LatestState invariant checker.
    #[test]
    fn stale_pending_recovery_does_not_mutate_active_task() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        // The active projection already moved to task 2 without a landing.
        world.task.task_id = 2;
        let landing = CasLanding {
            task_id: 1,
            revision: 1,
            commit: c1,
        };
        let mut fault_log = Vec::new();

        let summary = recover_unlogged_landing(
            0,
            &recovery_config(),
            &mut world,
            &mut fault_log,
            landing.clone(),
        );

        assert!(
            summary.contains("stale"),
            "stale ownership must be reported, got: {summary}"
        );
        // The active task-2 projection is untouched.
        assert_eq!(world.task.task_id, 2);
        assert!(!world.task.landed);
        assert_eq!(world.landings_completed, 0);
        assert_eq!(world.crash_recoveries, 0);
        // No cross-task TaskLanded record was appended.
        assert!(
            !world
                .log
                .iter()
                .any(|e| matches!(e, SimEvent::TaskLanded { .. })),
            "stale recovery must not log a TaskLanded for the prior task"
        );
        // The stale slot is retained as evidence for the invariant checker.
        assert_eq!(world.unlogged_cas_landing.as_ref(), Some(&landing));
        assert_eq!(
            check_all_invariants(0, &world).map(|v| v.invariant),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }

    /// The legitimate crash-window shape (pending owned by the active task)
    /// still reconciles exactly one `TaskLanded` and advances to the next task.
    #[test]
    fn owned_pending_recovery_still_records_landing_and_advances() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        // The crash happened after the full checkpoint/report/gate chain.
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
            commit: c1.clone(),
            accepted: true,
        });
        world.task.task_id = 1;
        world.task.gated = Some(GateRecord {
            revision: 1,
            checkpoint_seq: 1,
            commit: c1.clone(),
            accepted: true,
        });
        let landing = CasLanding {
            task_id: 1,
            revision: 1,
            commit: c1.clone(),
        };
        let mut fault_log = Vec::new();

        let summary =
            recover_unlogged_landing(0, &recovery_config(), &mut world, &mut fault_log, landing);

        assert!(summary.contains("TaskLanded"), "summary: {summary}");
        // start_next_task replaces the projection with task 2 (landed=false
        // for the fresh task); the landing evidence is in the log/counters.
        assert_eq!(world.task.task_id, 2);
        assert_eq!(world.landings_completed, 1);
        assert_eq!(world.crash_recoveries, 1);
        assert!(
            world
                .log
                .iter()
                .any(|e| matches!(e, SimEvent::TaskLanded { task_id: 1, .. }))
        );
        assert_eq!(world.unlogged_cas_landing, None);
        assert_eq!(check_all_invariants(0, &world), None);
    }

    /// R3 P1 finding 2: the cross-task ownership guard in
    /// `recover_unlogged_landing` must run BEFORE the
    /// `DropLandedRecovery` injection branch. With the bug enabled and a
    /// stale task-1 pending landing while the active projection is task 2,
    /// the buggy branch must not fire: task 2 stays at `task_id == 2`, no
    /// `TaskSuperseded`/`TaskLanded` is appended for task 1, the task-1
    /// pending slot is restored as evidence, and the invariant checker flags
    /// `LatestStateIsNotEvidence`.
    #[test]
    fn drop_landed_recovery_stale_landing_ownership_guard_precedes_bug() {
        let mut world = WorldState::default();
        let c1 = world.git.mint_commit("c0");
        assert!(world.git.cas_push("c0", &c1));
        // Task 1's checkpoint commit is on main ancestry with no TaskLanded.
        world.log.push(SimEvent::TurnCheckpoint {
            task_id: 1,
            seq: 1,
            commit: c1.clone(),
        });
        // The active projection has already moved to task 2.
        world.task.task_id = 2;
        let landing = CasLanding {
            task_id: 1,
            revision: 1,
            commit: c1,
        };
        let config = SimConfig {
            seed: 3,
            max_steps: 1,
            faults: FaultConfig::default(),
            bug_injection: Some(InjectedBug::DropLandedRecovery),
        };
        let mut fault_log = Vec::new();

        let summary =
            recover_unlogged_landing(7, &config, &mut world, &mut fault_log, landing.clone());

        assert!(
            summary.contains("stale"),
            "ownership guard must report the stale landing, got: {summary}"
        );
        // The active task-2 projection is untouched by the buggy recovery.
        assert_eq!(world.task.task_id, 2);
        assert!(!world.task.landed);
        assert_eq!(world.dropped_landings, 0);
        assert!(world.forgotten_cas_landings.is_empty());
        assert_eq!(world.landings_completed, 0);
        assert_eq!(world.crash_recoveries, 0);
        // The DropLandedRecovery branch must not have logged a terminal
        // record for the stale task-1 landing (nor any TaskLanded).
        assert!(
            !world.log.iter().any(|e| matches!(
                e,
                SimEvent::TaskSuperseded { task_id: 1, .. } | SimEvent::TaskLanded { .. }
            )),
            "ownership guard must precede the bug branch: no \
             TaskSuperseded/TaskLanded may be appended for the stale landing"
        );
        // The stale task-1 pending slot is preserved as checker evidence.
        assert_eq!(world.unlogged_cas_landing.as_ref(), Some(&landing));
        assert_eq!(fault_log.len(), 1);
        assert!(
            fault_log[0].detail.contains("stale unlogged CAS landing"),
            "expected the stale-recovery fault note, got: {}",
            fault_log[0].detail
        );
        // The retained cross-window contradiction is caught as LatestState.
        assert_eq!(
            check_all_invariants(7, &world).map(|v| v.invariant),
            Some(InvariantId::LatestStateIsNotEvidence)
        );
    }
}
