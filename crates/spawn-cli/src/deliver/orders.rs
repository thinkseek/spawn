//! The delivery orders for the current facts ([`orders`], pure): a
//! task's delivery or its retry, restarts, and when the next step is due.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::command::CommandAction;
use spawn_core::mission::TaskState;

use super::attempts::{Attempts, attempts, moved_attempt, reissue_due};
use super::cancel::cancel_order;
use super::engines::{Engines, Runs, delivery_runs, switches_engine};
use super::pause::pause_orders;
use super::prompts::{restart_prompt, resume_prompt, task_prompt, typed};
use super::rows::{
    Predecessor, Restart, TaskPlacement, TaskRow, reassign_stop_key, restart_key, restart_stop_key,
};
use super::unfinished_note::notes;
use super::waits::{NOT_READY_FREE, retry_wait_ms};
use super::work::{Work, duplicate_in_flight};
use crate::dispatch::{Facts, Order};

/// Which waiting task of each session gets its one delivery: a task sent
/// back goes first (it is the one the worker has in mind), then the oldest
/// new task. Tasks are offered in row order.
struct Turns<'a> {
    /// Sessions with a revision not offered yet.
    revisions: BTreeSet<&'a str>,
    /// Sessions whose turn is taken, by a revision or a new task.
    taken: BTreeSet<&'a str>,
}

impl<'a> Turns<'a> {
    fn new(work: &'a Work) -> Self {
        let revisions = work.sessions_in(&[TaskState::Revise]);
        Self {
            taken: revisions.clone(),
            revisions,
        }
    }

    /// Whether `task` is the one its session delivers now.
    fn take(&mut self, task: &'a TaskRow) -> bool {
        let session = task.session_id.as_str();
        if task.is_revision() {
            self.revisions.remove(session)
        } else {
            self.taken.insert(session)
        }
    }
}

/// Whether the last task typed into `facts`' session is closed. A question
/// the worker asked at the end of it (judged BLOCKED) is then settled by
/// the close, and new work may be typed in. The last task typed in is the
/// last delivery that reached the worker or may have
/// ([`Facts::last_delivery`]): a delivery refused before typing, such as a
/// waiting task's own first attempt, told the worker nothing, so it neither
/// is the question nor holds back its own retry.
pub(super) fn last_delivery_closed(work: &Work, facts: &Facts) -> bool {
    // Not `dispatched`, which holds only the last day: a worker blocked
    // over a quiet weekend would never take new work.
    facts
        .last_delivery
        .as_deref()
        .and_then(|key| key.split('-').nth(1)?.parse::<i64>().ok())
        // Open tasks are always among the rows; a closed resident task is not.
        .is_some_and(|id| {
            !work
                .tasks
                .iter()
                .any(|task| task.id == id && !task.is_finished())
        })
}

/// How a waiting task reaches its worker, given the worker's facts.
/// `settled`: the worker's last task is closed (see [`last_delivery_closed`]).
fn delivery(
    task: &TaskRow,
    found: Option<&Facts>,
    settled: bool,
    key: String,
    engines: &Engines,
) -> Option<Order> {
    let model = Some(task.model);
    // An engine this host cannot run makes no command at all (the task
    // waits; `engine_unavailable` says why), never one on Claude Code.
    let Runs::On(engine, model_label) = delivery_runs(task, found, engines) else {
        return None;
    };
    match found {
        // A worker whose stop is under way (a model switch's included) gets
        // nothing typed: the stop is pursued, and escalated if it keeps
        // failing ([`crate::dispatch`]), whatever its judgement says.
        Some(facts) if facts.has_open_command() || facts.stopping() => None,
        // A revision answers the worker's own report, which may have asked
        // a question (judged BLOCKED): a stopped turn is enough. New work
        // waits for a worker that is not blocked, unless what it asked about
        // is a task that has closed since.
        Some(facts) if facts.live => {
            let ready = if task.is_revision() {
                facts.turn_stopped_idle()
            } else {
                facts.idle_at_prompt() || (settled && facts.turn_stopped_idle())
            };
            if !ready {
                return None;
            }
            if facts.model != task.model {
                // Stopped at the same moment typing would be safe. The stop
                // does not carry the task, which stays waiting: once the
                // stop has finished the worker is no longer live, and a
                // later pass resumes it, context kept, on the task's models,
                // with the resume that delivers the task.
                let key = format!("switch-model-{}-{}", task.id, task.revisions);
                return Some(task.command(key, CommandAction::Stop {}));
            }
            if switches_engine(task, found, engines) {
                // An ephemeral worker on another engine: stopped, then
                // started afresh on the task's, which a later pass does
                // once it no longer runs (a resume would keep the old one).
                let key = format!("switch-engine-{}-{}", task.id, task.revisions);
                return Some(task.command(key, CommandAction::Stop {}));
            }
            Some(task.delivery(
                key,
                CommandAction::Input {
                    text: typed(task),
                    tags: Vec::new(),
                },
            ))
        }
        // Ran before: resume, so a resident keeps its context (and its
        // engine).
        Some(facts) if facts.execution_id.is_some() && !switches_engine(task, found, engines) => {
            Some(task.delivery(
                key,
                CommandAction::Resume {
                    prompt: Some(resume_prompt(task)),
                    model,
                },
            ))
        }
        _ => Some(task.delivery(
            key,
            CommandAction::Start {
                engine,
                prompt: task_prompt(task),
                parent_session_id: None,
                from: None,
                model,
                charter: None,
                model_label,
            },
        )),
    }
}

/// When the mission layer's next step is due, from the rows and facts this
/// pass decided with: the earliest retry that is not due yet
/// ([`Attempts::Retry`]), a cancelled resident's notice after its wait
/// ([`cancel_order`]), or a report note refused before typing
/// ([`note_retry`](super::unfinished_note::note_retry)). On this host's clock, the one those waits are compared
/// against. `None`: nothing here waits for a clock.
pub(crate) fn next_due(work: &Work, rows: &[Facts], now_ms: i64) -> Option<i64> {
    let facts: BTreeMap<&str, &Facts> = rows
        .iter()
        .map(|facts| (facts.session_id.as_str(), facts))
        .collect();
    let mut due: Option<i64> = None;
    // A time already reached is not a wait: this pass either acted on it or
    // found the worker not ready for it, and either way the records that
    // change that are what moves the watermark.
    let mut soon = |at: i64| {
        if at > now_ms {
            due = Some(due.map_or(at, |known: i64| known.min(at)));
        }
    };
    let next = next_up(work);
    for task in &work.tasks {
        if !matches!(task.state, TaskState::Assigned | TaskState::Revise)
            || !next.contains(&task.id)
            || duplicate_in_flight(work, task).is_some()
        {
            continue;
        }
        let Some(found) = facts.get(task.session_id.as_str()).copied() else {
            continue;
        };
        if let Attempts::Retry { due_ms, .. } = attempts(&work.waits, task, found) {
            soon(due_ms);
        }
    }
    for cancelled in work.cancelled.iter().filter(|cancelled| !cancelled.told) {
        let Some(found) = facts.get(cancelled.session_id.as_str()).copied() else {
            continue;
        };
        if found.has_open_command() || found.stopping() || found.live {
            continue;
        }
        let prefix = cancelled.notice_prefix();
        let tries: Vec<&crate::dispatch::Sent> = found
            .dispatched
            .iter()
            .filter(|sent| sent.key.starts_with(&prefix))
            .collect();
        if let Some(last) = tries.last()
            && last.succeeded == Some(false)
        {
            let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
            soon(finished.saturating_add(retry_wait_ms(tries.len())));
        }
    }
    for found in rows {
        for tries in notes(&found.dispatched).into_values() {
            let Some(last) = tries.last() else {
                continue;
            };
            if crate::dispatch::reached_with(last.succeeded, last.error.as_deref())
                || tries.len() > NOT_READY_FREE
            {
                continue;
            }
            let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
            soon(finished.saturating_add(work.waits.not_ready_wait_ms(tries.len())));
        }
    }
    due
}

/// The waiting tasks (assigned, or sent back) that are their session's
/// turn ([`Turns`]: a revision first, then the oldest new task) with no
/// open task of the session holding it ([`Work::blocked`]): the ones
/// delivery tries now. Every other waiting task is queued behind one. A
/// task a node works is none of them: its mission places it on one
/// (Phase 3), or its revision is a node's ([`TaskRow::is_a_nodes_work`]),
/// and either way it is delivered to a node, never here.
pub(crate) fn next_up(work: &Work) -> BTreeSet<i64> {
    let blocked = work.blocked();
    let mut turns = Turns::new(work);
    let mut eligible: BTreeSet<i64> = work
        .tasks
        .iter()
        .filter(|task| matches!(task.state, TaskState::Assigned | TaskState::Revise))
        // Placed on a node by its mission (Phase 3): its first delivery is
        // a node's, dispatched by the integrator, never one of these.
        .filter(|task| task.placement == TaskPlacement::Local)
        // Sent back from a node's work (AR-5C): its revision is a node's
        // too, delivered by `spawn task remote`, never here.
        .filter(|task| !(task.state == TaskState::Revise && task.remote_job.is_some()))
        .filter(|task| turns.take(task) && !blocked.contains(task.session_id.as_str()))
        // A paused mission's task waits for the owner's resume.
        .filter(|task| !work.paused(task.mission_id))
        .map(|task| task.id)
        .collect();

    filter_contracted_wave_frontier(work, &mut eligible);
    eligible
}

/// Gate ready `Assigned` contracted tasks through `coord_store::dag::wave_ready_assigned`
/// so only conflict-free wave-0 tasks enter delivery together per source.
fn filter_contracted_wave_frontier(work: &Work, eligible: &mut BTreeSet<i64>) {
    let mut active_and_waiting: Vec<(&TaskRow, Vec<spawn_core::coord::FileLockLease>, bool, bool)> =
        Vec::new();
    let mut has_assigned_candidate = false;

    for task in &work.tasks {
        let Some(held) = &task.contract else {
            continue;
        };
        if task.is_finished() {
            continue;
        }
        let in_flight = task.state != TaskState::Assigned;
        let candidate_assigned = task.state == TaskState::Assigned && eligible.contains(&task.id);
        if !in_flight && !candidate_assigned {
            continue;
        }
        if candidate_assigned {
            has_assigned_candidate = true;
        }
        let leases = held.contract.leases.iter().cloned().collect();
        active_and_waiting.push((task, leases, in_flight, candidate_assigned));
    }

    if !has_assigned_candidate {
        return;
    }

    let wave_items: Vec<crate::coord_store::dag::WaveCandidate<'_>> = active_and_waiting
        .iter()
        .filter_map(|(task, leases, in_flight, candidate_assigned)| {
            let held = task.contract.as_ref()?;
            Some(crate::coord_store::dag::WaveCandidate {
                id: task.id,
                source: held.contract.source.as_str(),
                base_commit: &held.contract.base.commit,
                leases,
                in_flight: *in_flight,
                candidate_assigned: *candidate_assigned,
            })
        })
        .collect();
    let allowed = crate::coord_store::dag::wave_ready_assigned(&wave_items);
    for (task, _, _, candidate_assigned) in &active_and_waiting {
        if *candidate_assigned && !allowed.contains(&task.id) {
            eligible.remove(&task.id);
        }
    }
}

/// Delivery orders for the current facts: a task's delivery, its retry
/// once due ([`attempts`]), or the one more attempt a deploy gives a spent
/// delivery ([`moved_attempt`]) unless it is re-issued now ([`reissues`](super::attempts::reissues)).
pub(crate) fn orders(work: &Work, rows: &[Facts], now_ms: i64) -> Vec<Order> {
    let facts: BTreeMap<&str, &Facts> = rows
        .iter()
        .map(|facts| (facts.session_id.as_str(), facts))
        .collect();
    let next = next_up(work);
    let mut orders = Vec::new();
    for task in &work.tasks {
        let session = task.session_id.as_str();
        let found = facts.get(session).copied();
        match task.state {
            TaskState::Assigned | TaskState::Revise => {
                if !next.contains(&task.id)
                    || reassign_held(task, &facts)
                    || duplicate_in_flight(work, task).is_some()
                {
                    continue;
                }
                let attempts =
                    found.map_or(Attempts::None, |facts| attempts(&work.waits, task, facts));
                let key = match attempts {
                    Attempts::None => task.delivery_key(),
                    Attempts::Retry { number, due_ms } if now_ms >= due_ms => {
                        format!("{}-retry-{number}", task.delivery_key())
                    }
                    // Spent: after a deploy, tried once more, at once.
                    Attempts::Failed {
                        spent: true,
                        last_ms,
                        ..
                    } if !reissue_due(work, task, attempts, now_ms) => {
                        match found.and_then(|facts| moved_attempt(work, task, facts, last_ms)) {
                            Some(key) => key,
                            None => continue,
                        }
                    }
                    Attempts::Retry { .. }
                    | Attempts::Open
                    | Attempts::Delivered(_)
                    | Attempts::Failed { .. } => continue,
                };
                let settled = found.is_some_and(|facts| last_delivery_closed(work, facts));
                orders.extend(delivery(task, found, settled, key, &work.engines));
            }
            TaskState::Delivered => {
                // A paused mission's worker is not resumed by a restart.
                if let (Some(restart), Some(facts)) = (&task.restart, found)
                    && !work.paused(task.mission_id)
                {
                    orders.extend(restart_order(task, restart, facts));
                }
            }
            // A finished ephemeral worker is stopped, once: a stop that
            // fails is pursued from then on ([`crate::dispatch`]). A
            // reassigned task's worker is stopped under the reassign's key,
            // so the recovery records its end `reassigned`. One delivered to
            // a node had no worker here (AR-5C).
            _ if task.retires_its_worker_here()
                && found.is_some_and(|facts| facts.live_and_free() && !facts.stopping()) =>
            {
                let key = match task.reassigned_as {
                    Some(_) => reassign_stop_key(task.id),
                    None => format!("retire-task-{}", task.id),
                };
                orders.push(task.command(key, CommandAction::Stop {}));
            }
            TaskState::Accepted
            | TaskState::Cancelled
            | TaskState::Reported
            | TaskState::Landing
            | TaskState::Landed => {}
        }
    }
    for cancelled in work.cancelled.iter().filter(|cancelled| !cancelled.told) {
        if let Some(facts) = facts.get(cancelled.session_id.as_str()) {
            // A paused mission's resident is stopped, and told only once
            // the mission is resumed.
            orders.extend(cancel_order(cancelled, facts, now_ms).filter(|order| {
                !work.paused(cancelled.mission_id) || order.action == CommandAction::Stop {}
            }));
        }
    }
    for (agent, session) in &work.retired {
        if let Some(facts) = facts.get(session.as_str())
            && facts.live_and_free()
            && !facts.stopping()
        {
            orders.push(Order {
                agent_id: agent.clone(),
                session_id: session.clone(),
                key: format!(
                    "retire-{session}-{}",
                    facts.execution_id.as_deref().unwrap_or("none")
                ),
                action: CommandAction::Stop {},
                task: None,
            });
        }
    }
    let ordered: BTreeSet<String> = orders
        .iter()
        .map(|order| order.session_id.clone())
        .collect();
    orders.extend(
        pause_orders(work, &facts)
            .into_iter()
            .filter(|order| !ordered.contains(&order.session_id)),
    );
    orders
}

/// Whether the reassigned task `task` waits for the worker of the task it
/// takes over: that worker still runs, and its Stop is not spent (a Stop
/// pursued and escalated after its retries, `dispatch::stops`, holds the
/// new task no longer: it starts from the old worker's last recorded
/// checkpoint, so the task is never left with nobody carrying it). A task
/// taken over from a node's work (AR-5C) waits for nothing here: no worker
/// here ran it, and none is stopped for it.
pub(super) fn reassign_held(task: &TaskRow, facts: &BTreeMap<&str, &Facts>) -> bool {
    if task.reassign_from_job.is_some() {
        return false;
    }
    let Ok(Some(Predecessor::Reassign {
        from_session: Some(old),
        ..
    })) = task.predecessor()
    else {
        return false;
    };
    facts
        .get(old)
        .is_some_and(|old| old.live && !crate::dispatch::stop_spent(old))
}

/// The next step of a delivered task's latest restart ([`Restart`]), its
/// worker's facts given: the running execution is stopped
/// ([`restart_stop_key`], once; a Stop that fails is pursued and escalated
/// by `dispatch::stops`), and once it has ended and the recovery has
/// recorded that end, the same native session is resumed
/// ([`restart_key`], once) with a prompt naming the restart and its reason.
/// A worker that no longer ran when the restart was asked for is resumed at
/// once. A task a node works ([`TaskRow::is_a_nodes_work`]) gets neither,
/// whatever restart it records: no session here runs it.
fn restart_order(task: &TaskRow, restart: &Restart, facts: &Facts) -> Option<Order> {
    let resume = restart_key(task.id, restart.n);
    if task.is_a_nodes_work() || facts.sent(&resume).is_some() || facts.has_open_command() {
        return None;
    }
    if facts.live {
        let stop = restart_stop_key(task.id, restart.n);
        // Under way (pursued if it failed), or done and the worker runs
        // again by someone else's command: nothing more here.
        if facts.stopping() || facts.sent(&stop).is_some() {
            return None;
        }
        // An execution that started after the restart was asked for (a
        // worker that did not run then, resumed since) is not stopped.
        restart.execution_id.as_ref()?;
        return Some(task.command(stop, CommandAction::Stop {}));
    }
    // The stopped execution's end is the recovery's to record first: it
    // reads only a session's latest execution.
    if restart.execution_id.is_some()
        && restart.execution_id == facts.execution_id
        && facts.recovered.is_none()
    {
        return None;
    }
    facts.execution_id.as_ref()?;
    Some(task.command(
        resume,
        CommandAction::Resume {
            prompt: Some(restart_prompt(task, restart)),
            model: Some(task.model),
        },
    ))
}
