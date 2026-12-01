//! Randomized tick interleaving and chaos execution engine.

use serde::{Deserialize, Serialize};

use crate::faults::{FaultConfig, FaultEvent};
use crate::invariants::{InvariantViolation, check_all_invariants};
use crate::rng::SimRng;
use crate::world::{
    CommandKind, CommandStatus, LoopRole, SimCommand, SimEvent, StopLifecycle, WorldState,
};

/// Deliberate §14 anti-pattern injections used to verify simulator fault-finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectedBug {
    /// Dispatcher marks stop confirmed even when `Stop` command fails.
    CountFailedStopAsDone,
    /// Integrator gates a pre-checkpoint report instead of waiting for checkpoint.
    GateWithoutCheckpointSeq,
    /// Dispatcher assumes idle/ready when no observation covers latest facts.
    TreatMissingObservationAsIdle,
    /// Integrator skips CAS check against `main` when landing.
    SkipCasMainCheck,
    /// Integrator ignores unlogged CAS push in `main` history after crash.
    DropLandedRecovery,
    /// Dispatcher blocks waiting for retired `auto_merge` producer.
    WaitOnRetiredAutoMerge,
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
    /// Unlogged CAS pushes reconciled from `main` history after crash.
    pub crash_recoveries: usize,
    /// Total injected faults.
    pub faults_injected: usize,
    /// First invariant violation found, if any.
    pub violation: Option<InvariantViolation>,
    /// Chronological trace of steps executed.
    pub trace: Vec<TraceStep>,
    /// Injected fault events.
    pub faults: Vec<FaultEvent>,
}

/// Deterministic cross-loop chaos simulator.
pub struct Simulation;

impl Simulation {
    /// Execute a deterministic chaos run from `config`.
    pub fn run(config: &SimConfig) -> SimReport {
        let mut rng = SimRng::new(config.seed);
        let mut world = WorldState::default();
        world.task.task_id = 1;

        let mut trace = Vec::new();
        let mut fault_log = Vec::new();
        let roles = [
            LoopRole::Bridge,
            LoopRole::Observer,
            LoopRole::Dispatcher,
            LoopRole::Integrator,
            LoopRole::Owner,
        ];

        for step in 0..config.max_steps {
            world.db_clock_ms += 250;
            if config.faults.max_clock_skew_ms > 0 {
                let raw = (rng.next_u64() % (config.faults.max_clock_skew_ms.unsigned_abs() + 1))
                    .cast_signed();
                world.wall_clock_skew_ms = if rng.chance(50) { raw } else { -raw };
            }

            let actor = roles[rng.gen_index(roles.len())];
            let summary = step_actor(step, actor, config, &mut rng, &mut world, &mut fault_log);
            trace.push(TraceStep {
                step,
                actor,
                summary,
            });

            if let Some(violation) = check_all_invariants(step, &world) {
                return SimReport {
                    seed: config.seed,
                    steps_executed: step + 1,
                    events_recorded: world.log.len(),
                    landings_completed: world.landings_completed,
                    stop_retries: world.stop_retries,
                    crash_recoveries: world.crash_recoveries,
                    faults_injected: fault_log.len(),
                    violation: Some(violation),
                    trace,
                    faults: fault_log,
                };
            }
        }

        SimReport {
            seed: config.seed,
            steps_executed: config.max_steps,
            events_recorded: world.log.len(),
            landings_completed: world.landings_completed,
            stop_retries: world.stop_retries,
            crash_recoveries: world.crash_recoveries,
            faults_injected: fault_log.len(),
            violation: None,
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

fn step_bridge(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    // 1. Complete any queued command.
    if let Some(pos) = world
        .commands
        .iter()
        .position(|c| c.status == CommandStatus::Queued)
    {
        let failed = rng.chance(config.faults.failed_command_pct);
        world.commands[pos].status = if failed {
            CommandStatus::Failed
        } else {
            CommandStatus::Succeeded
        };
        let cmd_id = world.commands[pos].id;
        let kind = world.commands[pos].kind;
        world.append_event(SimEvent::CommandFinished {
            cmd_id,
            succeeded: !failed,
        });
        if failed {
            fault_log.push(FaultEvent {
                step,
                detail: format!("command #{cmd_id} ({kind:?}) failed"),
            });
            return format!("command #{cmd_id} ({kind:?}) failed");
        }
        if kind == CommandKind::Start {
            let tid = world.task.task_id;
            world.append_event(SimEvent::ExecutionStarted { task_id: tid });
        }
        return format!("command #{cmd_id} ({kind:?}) succeeded");
    }

    // 2. Otherwise advance execution: either pre-checkpoint report fault or turn checkpoint + report.
    if world.task.latest_checkpoint_commit.is_none() && !world.task.landed {
        if rng.chance(config.faults.pre_checkpoint_report_pct) && world.task.report_revision == 0 {
            let tid = world.task.task_id;
            let stale_commit = world.git.worker_base.clone();
            world.task.report_revision = 1;
            world.task.report_commit = Some(stale_commit.clone());
            world.task.report_checkpoint_seq = 0;
            world.append_event(SimEvent::ReportWritten {
                task_id: tid,
                revision: 1,
                turn_seq: 0,
                commit: stale_commit.clone(),
            });
            fault_log.push(FaultEvent {
                step,
                detail: format!("pre-checkpoint report written on {stale_commit}"),
            });
            return format!("injected pre-checkpoint report rev=1 on {stale_commit}");
        }

        let commit = world.git.mint_commit();
        world.git.worker_head.clone_from(&commit);
        let seq = world.append_event(SimEvent::TurnCheckpoint {
            seq: (world.log.len() + 1) as u64,
            commit: commit.clone(),
        });
        world.task.latest_checkpoint_seq = seq;
        world.task.latest_checkpoint_commit = Some(commit.clone());
        let next_rev = world.task.report_revision + 1;
        world.task.report_revision = next_rev;
        world.task.report_commit = Some(commit.clone());
        world.task.report_checkpoint_seq = seq;
        let tid = world.task.task_id;
        world.append_event(SimEvent::ReportWritten {
            task_id: tid,
            revision: next_rev,
            turn_seq: seq,
            commit: commit.clone(),
        });
        return format!("turn checkpoint seq={seq} commit={commit} report rev={next_rev}");
    }

    "bridge idle".to_string()
}

fn step_observer(world: &mut WorldState) -> String {
    let latest = world.task.latest_fact_seq;
    if world.task.latest_observed_seq == Some(latest) {
        return "observer caught up".to_string();
    }
    let tid = world.task.task_id;
    world.task.latest_observed_seq = Some(latest);
    world.append_event(SimEvent::ObservationRecorded {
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
    if config.bug_injection == Some(InjectedBug::WaitOnRetiredAutoMerge) {
        world.task.waiting_on_retired_producer = true;
        return "bug: waiting on retired auto_merge".to_string();
    }

    if config.bug_injection == Some(InjectedBug::TreatMissingObservationAsIdle)
        && world.task.latest_observed_seq.unwrap_or(0) < world.task.latest_fact_seq
    {
        world.task.inferred_idle_without_obs = true;
        return "bug: inferred idle without current observation".to_string();
    }

    if rng.chance(config.faults.dropped_notify_pct) {
        fault_log.push(FaultEvent {
            step,
            detail: "NOTIFY wakeup dropped; Dispatcher falls back to poll".to_string(),
        });
    }

    // Handle stop retry invariant: check recorded command outcome, never assume intent=done.
    if let Some(stop_id) = world.task.last_stop_cmd_id
        && let Some(cmd) = world.commands.iter().find(|c| c.id == stop_id).cloned()
    {
        match cmd.status {
            CommandStatus::Queued => return format!("waiting on queued stop #{stop_id}"),
            CommandStatus::Succeeded => {
                world.task.stop_status = StopLifecycle::Confirmed;
                return format!("stop #{stop_id} confirmed succeeded");
            }
            CommandStatus::Failed => {
                if config.bug_injection == Some(InjectedBug::CountFailedStopAsDone) {
                    world.task.stop_status = StopLifecycle::Confirmed;
                    return format!("bug: counted failed stop #{stop_id} as done");
                }
                world.next_cmd_id += 1;
                let new_id = world.next_cmd_id;
                let tid = world.task.task_id;
                world.commands.push(SimCommand {
                    id: new_id,
                    task_id: tid,
                    kind: CommandKind::Stop,
                    status: CommandStatus::Queued,
                });
                world.task.last_stop_cmd_id = Some(new_id);
                world.stop_retries += 1;
                return format!("retried failed stop #{stop_id} with #{new_id}");
            }
        }
    }

    // Issue a Stop request periodically to exercise the stop retry loop.
    if world.task.stop_status == StopLifecycle::Idle && rng.chance(30) {
        world.next_cmd_id += 1;
        let id = world.next_cmd_id;
        let tid = world.task.task_id;
        world.commands.push(SimCommand {
            id,
            task_id: tid,
            kind: CommandKind::Stop,
            status: CommandStatus::Queued,
        });
        world.task.stop_status = StopLifecycle::Requested;
        world.task.last_stop_cmd_id = Some(id);
        return format!("queued Stop #{id}");
    }

    "dispatcher idle".to_string()
}

fn step_integrator(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    // 1. Crash recovery for an already-pushed CAS commit before `TaskLanded` was logged.
    if let Some((tid, rev, commit)) = world.unlogged_cas_landing.take() {
        if config.bug_injection == Some(InjectedBug::DropLandedRecovery) {
            world.dropped_unlogged_cas = true;
            return format!("bug: dropped unlogged CAS landing {commit}");
        }
        if world.git.main_history.contains(&commit) {
            world.task.landed = true;
            world.landings_completed += 1;
            world.crash_recoveries += 1;
            world.append_event(SimEvent::TaskLanded {
                task_id: tid,
                revision: rev,
                main_commit: commit.clone(),
            });
            world.start_next_task();
            return format!("crash recovery recorded TaskLanded for {commit}");
        }
    }

    if world.task.landed || world.task.report_revision == 0 {
        return "integrator idle".to_string();
    }

    // 2. Gate check: wait for turn checkpoint unless buggy.
    if world.task.gated.is_none() {
        let rev = world.task.report_revision;
        let report_ckpt = world.task.report_checkpoint_seq;
        let report_commit = world.task.report_commit.clone().unwrap_or_default();

        if report_ckpt == 0 {
            if config.bug_injection == Some(InjectedBug::GateWithoutCheckpointSeq) {
                world.task.gated = Some((rev, 0, report_commit.clone(), true));
                return format!("bug: gated pre-checkpoint report rev={rev}");
            }
            return "waiting for turn checkpoint before gating".to_string();
        }

        let tid = world.task.task_id;
        world.task.gated = Some((rev, report_ckpt, report_commit.clone(), true));
        world.append_event(SimEvent::TaskGated {
            task_id: tid,
            revision: rev,
            checkpoint_seq: report_ckpt,
            commit: report_commit.clone(),
            accepted: true,
        });
        return format!("gated rev={rev} commit={report_commit}");
    }

    // 3. Landing step: compare-and-swap push from `worker_base` -> `gated_commit`.
    if let Some((rev, _ckpt, commit, true)) = world.task.gated.clone() {
        if world.task.report_revision != rev {
            world.task.gated = None;
            return "stale gate verdict invalidated by newer report revision".to_string();
        }
        if config.bug_injection == Some(InjectedBug::SkipCasMainCheck)
            && world.git.main_sha != world.git.worker_base
        {
            world.git.blind_overwrite_main(&commit);
            world.main_overwritten_stale = true;
            return format!("bug: blind overwrite main with {commit}");
        }
        if !world.git.cas_push(&world.git.worker_base.clone(), &commit) {
            // `main` moved (e.g., concurrent Owner landing): reset and rebase next task!
            world.task.gated = None;
            world.task.latest_checkpoint_commit = None;
            world.task.latest_checkpoint_seq = 0;
            world.task.report_revision = 0;
            world.task.report_commit = None;
            world.task.report_checkpoint_seq = 0;
            world.git.worker_base = world.git.main_sha.clone();
            world.git.worker_head = world.git.main_sha.clone();
            return "CAS rejected stale base; reset worker onto new main".to_string();
        }

        // Simulate crash immediately after CAS push, before `TaskLanded` hits event log!
        if rng.chance(config.faults.crash_after_cas_pct) {
            world.unlogged_cas_landing = Some((world.task.task_id, rev, commit.clone()));
            fault_log.push(FaultEvent {
                step,
                detail: format!("integrator crashed after CAS push of {commit}"),
            });
            return format!("crashed after CAS push {commit} before logging TaskLanded");
        }

        let tid = world.task.task_id;
        world.task.landed = true;
        world.landings_completed += 1;
        world.append_event(SimEvent::TaskLanded {
            task_id: tid,
            revision: rev,
            main_commit: commit.clone(),
        });
        world.start_next_task();
        return format!("landed task #{tid} at {commit}");
    }

    "integrator waiting".to_string()
}

fn step_owner(
    step: usize,
    config: &SimConfig,
    rng: &mut SimRng,
    world: &mut WorldState,
    fault_log: &mut Vec<FaultEvent>,
) -> String {
    if rng.chance(config.faults.concurrent_owner_push_pct) {
        let new_main = world.git.mint_commit();
        let expected = world.git.main_sha.clone();
        if world.git.cas_push(&expected, &new_main) {
            world.append_event(SimEvent::OwnerMoved {
                new_main: new_main.clone(),
            });
            fault_log.push(FaultEvent {
                step,
                detail: format!("owner concurrently pushed main -> {new_main}"),
            });
            return format!("owner pushed main -> {new_main}");
        }
    }
    "owner idle".to_string()
}
