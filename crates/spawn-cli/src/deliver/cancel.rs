//! A resident whose latest delivered task is cancelled: its row, who
//! cancelled it, the notice it is told, and the order that stops or tells it.

use serde::Deserialize;
use spawn_core::command::CommandAction;

use super::prompts::one_line;
use super::rows::reassign_stop_key;
use super::waits::retry_wait_ms;
use crate::dispatch::{Facts, Order};

/// A resident whose latest delivered task is cancelled, from
/// `cancelled_deliveries`: it is stopped, its work set aside, and it is told.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Cancelled {
    /// The cancelled task.
    pub(crate) id: i64,
    pub(crate) mission_id: i64,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    /// The checkpoint the task started from; `None`: the branch's fork from
    /// `main`.
    #[serde(default)]
    pub(crate) start: Option<String>,
    /// The set-aside already recorded for the task.
    #[serde(default)]
    pub(crate) set_aside: Option<String>,
    /// The notice reached the worker.
    #[serde(default)]
    pub(crate) told: bool,
    /// The task's last control record (`task.cancelled`, `task.aborted`).
    #[serde(default)]
    pub(crate) closed_by: Option<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    /// That record yielded the task's objective's slot
    /// (`objectives::yields`).
    #[serde(default)]
    pub(crate) yielded: bool,
    /// An abort's reason for yielding as well (`yield_reason`).
    #[serde(default)]
    pub(crate) yield_reason: Option<String>,
    /// The task it was reassigned as (`spawn_task_reassign`): its worker is
    /// stopped under the reassign's key ([`reassign_stop_key`]).
    #[serde(default)]
    pub(crate) reassigned_as: Option<i64>,
    /// The session of the worker of that task.
    #[serde(default)]
    pub(crate) reassigned_to_session: Option<String>,
}

/// Who cancelled a [`Cancelled`] task, as its notice tells it: the loose
/// fields of its last control record (`closed_by`, `reason`, `yielded`,
/// `yield_reason`) and its reassign, read once. `yielded` is written by
/// the integrator alone: on the `task.cancelled` of a yield
/// (`objectives::yields`, always with its `reason`), and on a budget
/// abort's `task.aborted`, with its `yield_reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelledBy<'a> {
    /// The integrator aborted it (`task.aborted`), for `reason`; with
    /// `yield_reason` when the abort yielded its objective's slot as well.
    Abort {
        reason: Option<&'a str>,
        yield_reason: Option<&'a str>,
    },
    /// The integrator cancelled it to yield its objective's slot
    /// (`task.cancelled` with `yielded`), for `reason`.
    Yield { reason: &'a str },
    /// Anyone else (a person, the supervisor), whose reason the notice
    /// does not give; reassigned to a fresh worker as task `reassigned_as`,
    /// or not.
    Other { reassigned_as: Option<i64> },
}

impl Cancelled {
    /// Who cancelled it ([`CancelledBy`]).
    pub(crate) fn cancelled_by(&self) -> CancelledBy<'_> {
        match (self.closed_by.as_deref(), self.reason.as_deref()) {
            (Some("task.aborted"), reason) => CancelledBy::Abort {
                reason,
                yield_reason: self.yield_reason.as_deref().filter(|_| self.yielded),
            },
            (Some("task.cancelled"), Some(reason)) if self.yielded => CancelledBy::Yield { reason },
            _ => CancelledBy::Other {
                reassigned_as: self.reassigned_as,
            },
        }
    }

    /// Key prefix of the notice's attempts: `cancel-notice-<task>-<n>`.
    pub(super) fn notice_prefix(&self) -> String {
        format!("cancel-notice-{}-", self.id)
    }

    fn command(&self, key: String, action: CommandAction) -> Order {
        Order {
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            key,
            action,
            task: None,
        }
    }
}

/// The task a cancel notice's key (`cancel-notice-<task>-<n>`) is about.
pub(crate) fn notice_task(key: &str) -> Option<i64> {
    key.strip_prefix("cancel-notice-")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// What a resident is told when its latest task was cancelled: the task,
/// that it is cancelled, and what to do now. Where its work went is added
/// when the work is set aside ([`crate::set_aside::note`]).
pub(crate) fn cancel_notice(cancelled: &Cancelled) -> String {
    let by = match cancelled.cancelled_by() {
        CancelledBy::Abort {
            reason,
            yield_reason,
        } => {
            let why = reason.map_or_else(String::new, |reason| {
                format!(" ({})", one_line(reason, 300))
            });
            let also = yield_reason.map_or_else(String::new, |why| {
                format!(
                    "; it also yields its objective's slot ({})",
                    one_line(why, 400)
                )
            });
            format!(" by the integrator{why}{also}")
        }
        CancelledBy::Yield { reason } => format!(
            " by the integrator, to yield its objective's slot ({})",
            one_line(reason, 400)
        ),
        CancelledBy::Other {
            reassigned_as: Some(new),
        } => format!(", and reassigned to a fresh worker as task #{new}"),
        CancelledBy::Other {
            reassigned_as: None,
        } => String::new(),
    };
    format!(
        "[Task #{id} was cancelled — this is not a new task]\nTask #{id} of mission #{mission} \
was cancelled{by}. Stop working on it: do not continue it and do not write a report for it; \
nothing written for it is collected. Wait for your next task.",
        id = cancelled.id,
        mission = cancelled.mission_id,
    )
}

/// The next step for a resident not yet told that its latest task was
/// cancelled (`!told`: no `cancel-notice-<task>-<n>` command is recorded).
/// Nothing while a command of the session is in flight or a Stop is under
/// way ([`crate::dispatch`](mod@crate::dispatch) pursues a Stop that failed). A live one is
/// stopped once for the task: it counts as stopped when a Stop for the task
/// did not fail, the cancel's own (`cancel-stop-<task>-<execution>`), the
/// reassign's ([`reassign_stop_key`]), or the dispatcher's retry of a cancel
/// stop that failed (`stop-<execution>-retry-<n>`, [`retried_cancel_stop`]).
/// Once stopped, a live one gets the notice typed in, only when its turn
/// stopped idle at its prompt; one that no longer runs is resumed with the
/// notice, its work set aside first ([`crate::dispatch::step`]). Any
/// recorded notice counts as told whatever its outcome (FM-18,
/// `CANCELLED_DELIVERIES`), so one a busy pane refused is not sent again:
/// the wait after a failed attempt ([`retry_wait_ms`]) and the next unused
/// number only guard a pass whose task row predates a notice the commands
/// already hold.
pub(super) fn cancel_order(cancelled: &Cancelled, facts: &Facts, now_ms: i64) -> Option<Order> {
    if facts.has_open_command() || facts.stopping() {
        return None;
    }
    let prefix = cancelled.notice_prefix();
    let attempts: Vec<&crate::dispatch::Sent> = facts
        .dispatched
        .iter()
        .filter(|sent| sent.key.starts_with(&prefix))
        .collect();
    let due = match attempts.last() {
        None => true,
        // Under way, or told (the log says so by the next pass): a worker
        // its notice resumed is not stopped again.
        Some(last) if last.succeeded != Some(false) => return None,
        Some(last) => {
            let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
            now_ms >= finished.saturating_add(retry_wait_ms(attempts.len()))
        }
    };
    // The next number after every one seen, not the count seen: a key
    // already used would be refused as a duplicate, and nothing sent.
    let next = attempts
        .iter()
        .filter_map(|sent| sent.key.strip_prefix(&prefix)?.parse::<usize>().ok())
        .max()
        .map_or(0, |last| last.saturating_add(1))
        .max(attempts.len());
    if facts.live {
        // Its turn was stopped for this task already (a cancel's stop, or a
        // reassign's) and something resumed it since: typing the notice is
        // the step after. Stopping again on every revival kept a resident
        // from ever working (GitHub #76, 2026-11-18: stopped seconds after
        // each recovery resume, and its notice never came). A notice a busy
        // pane refused waits its turn like any retry, never once a pass
        // (#76, 2026-11-20: 129 notices in two minutes).
        let stop_prefix = format!("cancel-stop-{}-", cancelled.id);
        let reassign_stop = reassign_stop_key(cancelled.id);
        let stopped_for_task = facts.dispatched.iter().any(|sent| {
            (sent.key.starts_with(&stop_prefix)
                || sent.key == reassign_stop
                || retried_cancel_stop(&sent.key, &stop_prefix, facts))
                && sent.succeeded != Some(false)
        });
        if stopped_for_task {
            // Typed only at its prompt: a busy pane refuses input, and a
            // refused notice is recorded all the same, which counts as told
            // (`CANCELLED_DELIVERIES`).
            if !due || !facts.turn_stopped_idle() {
                return None;
            }
            return Some(cancelled.command(
                format!("{prefix}{next}"),
                CommandAction::Input {
                    text: cancel_notice(cancelled),
                    tags: Vec::new(),
                },
            ));
        }
        let execution = facts.execution_id.as_deref().unwrap_or("none");
        let key = match cancelled.reassigned_as {
            Some(_) if facts.sent(&reassign_stop).is_none() => reassign_stop,
            _ => format!("{stop_prefix}{execution}"),
        };
        return Some(cancelled.command(key, CommandAction::Stop {}));
    }
    if !due {
        return None;
    }
    facts.execution_id.as_ref()?;
    Some(cancelled.command(
        format!("{prefix}{next}"),
        CommandAction::Resume {
            prompt: Some(cancel_notice(cancelled)),
            model: None,
        },
    ))
}

/// Whether `key` is the dispatcher's retry of a cancel stop for the task
/// (`stop-<execution>-retry-<n>`, [`crate::dispatch`](mod@crate::dispatch)'s pursuit of a Stop
/// that failed) of an execution the task's own stop
/// (`<stop_prefix><execution>`) was sent into: a retry that reached the
/// worker stopped it for the task as the first stop would have, so it is
/// not stopped again (the recovery reads it the same way, `recover`'s
/// `dispatchers_stop`).
fn retried_cancel_stop(key: &str, stop_prefix: &str, facts: &Facts) -> bool {
    let Some((execution, number)) = key
        .strip_prefix("stop-")
        .and_then(|rest| rest.rsplit_once("-retry-"))
    else {
        return false;
    };
    !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && facts
            .dispatched
            .iter()
            .any(|sent| sent.key.strip_prefix(stop_prefix) == Some(execution))
}
