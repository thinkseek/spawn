//! Where a delivery stands from its recorded attempts: retries, spent
//! deliveries, re-issues and a deploy's extra attempt.

use spawn_core::bridge::{MAY_HAVE_TYPED, PANE_NOT_READY};
use spawn_core::mission::TaskState;

use super::rows::{Attempt, Reissue, TaskRow};
use super::waits::{DELIVERY_RETRIES, NOT_READY_FREE, Waits};
use super::work::Work;
use crate::dispatch::Facts;

/// The attempts at a task's current delivery into its session: the
/// delivery's own command, then its retries (`<key>-retry-<n>`) and the
/// extra attempts deploys gave it once spent (`<key>-moved-<event>`), in
/// order.
pub(super) fn delivery_attempts<'a>(
    task: &TaskRow,
    facts: &'a Facts,
) -> Vec<&'a crate::dispatch::Sent> {
    let key = task.delivery_key();
    let retry = format!("{key}-retry-");
    let moved = format!("{key}-moved-");
    facts
        .dispatched
        .iter()
        .filter(|sent| {
            sent.key == key || sent.key.starts_with(&retry) || sent.key.starts_with(&moved)
        })
        .collect()
}

/// Every attempt at `task`'s current delivery, as a re-issue's
/// cancellation names them.
pub(super) fn attempt_records(task: &TaskRow, facts: &Facts) -> Vec<Attempt> {
    delivery_attempts(task, facts)
        .into_iter()
        .map(|sent| Attempt {
            command: sent.id,
            key: sent.key.clone(),
            error: sent.error.clone(),
        })
        .collect()
}

/// Where a waiting task's current delivery stands, from its attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempts {
    /// Nothing sent for it yet.
    None,
    /// The latest attempt has not finished.
    Open,
    /// The latest attempt (this command) succeeded: the task reached its
    /// worker.
    Delivered(i64),
    /// The latest attempt failed, having typed nothing; attempt `number`
    /// goes at `due_ms`.
    Retry { number: usize, due_ms: i64 },
    /// The latest attempt failed and is not tried again: why, for the
    /// supervisor, whether its retries are spent (`false`: an attempt may
    /// have typed the task, so it is never tried again), and when the
    /// latest attempt finished. A spent one is re-issued if it is a first
    /// delivery ([`reissues`]), and tried once more after a deploy
    /// ([`moved_attempt`]).
    Failed {
        why: &'static str,
        spent: bool,
        last_ms: i64,
    },
}

/// Where `task`'s current delivery into `facts`' session stands. A failure
/// that typed nothing is tried again under a key of its own, with a wait
/// that doubles each time ([`Waits::retry_ms`] first), [`DELIVERY_RETRIES`]
/// times. One that may have typed the task ([`MAY_HAVE_TYPED`]) is not, and
/// neither is a delivery any of whose attempts may have. A refusal because
/// the pane was not ready ([`PANE_NOT_READY`]) is no failed attempt:
/// nothing was tried on the worker, so it goes again after
/// [`NOT_READY_RETRY_MS`](super::waits::NOT_READY_RETRY_MS), once the worker is ready by the delivery rules,
/// and counts only past [`NOT_READY_FREE`] of them. A deploy's extra
/// attempt (`-moved-`) is no retry: one that succeeds delivers the task,
/// one that fails leaves the delivery as spent as it was.
pub(super) fn attempts(waits: &Waits, task: &TaskRow, facts: &Facts) -> Attempts {
    judge_attempts(waits, &delivery_attempts(task, facts))
}

/// Whether a delivery's retries are spent, from its attempts (its own
/// command, then its retries, oldest first), judged as [`attempts`] judges
/// them: the latest failed, typed nothing that may have arrived, and the
/// failures past the free refusals for a pane not ready are more than
/// [`DELIVERY_RETRIES`]. The scorecard counts each such delivery as a
/// failure of the machinery (docs/design.md §15). The waits say when a
/// retry is due, never whether the retries are spent: the defaults do.
pub(crate) fn delivery_spent(sent: &[&crate::dispatch::Sent]) -> bool {
    matches!(
        judge_attempts(&Waits::default(), sent),
        Attempts::Failed { spent: true, .. }
    )
}

/// The task and the delivery a delivery command's key names: `deliver-<task>-
/// <revision>` (the delivery itself) or `<that>-retry-<n>` (a retry of it).
/// A deploy's extra attempt at a spent delivery (`<that>-moved-<event>`) is
/// none: the delivery was spent before it, and the scorecard counts the
/// spend.
pub(crate) fn delivery_of(key: &str) -> Option<(i64, &str)> {
    let (delivery, retry) = match key.split_once("-retry-") {
        Some((delivery, number)) => (delivery, Some(number)),
        None => (key, None),
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if retry.is_some_and(|number| !digits(number)) {
        return None;
    }
    let (task, revision) = delivery.strip_prefix("deliver-")?.split_once('-')?;
    if !digits(task) || !digits(revision) {
        return None;
    }
    Some((task.parse().ok()?, delivery))
}

/// Where a delivery stands from its attempts, oldest first ([`attempts`]),
/// with `waits`.
pub(super) fn judge_attempts(waits: &Waits, sent: &[&crate::dispatch::Sent]) -> Attempts {
    let Some(latest) = sent.last() else {
        return Attempts::None;
    };
    match latest.succeeded {
        None => return Attempts::Open,
        Some(true) => return latest.id.map_or(Attempts::Open, Attempts::Delivered),
        Some(false) => {}
    }
    let last_ms = latest.finished_at_ms.unwrap_or(latest.created_at_ms);
    if sent.iter().any(|sent| {
        sent.error
            .as_deref()
            .is_some_and(|error| error.contains(MAY_HAVE_TYPED))
    }) {
        return Attempts::Failed {
            why: "may or may not have reached its worker; ask the worker before assigning it again",
            spent: false,
            last_ms,
        };
    }
    // A deploy's extra attempts count for nothing below.
    let sent: Vec<&crate::dispatch::Sent> = sent
        .iter()
        .copied()
        .filter(|sent| !sent.key.contains("-moved-"))
        .collect();
    let Some(last) = sent.last() else {
        return Attempts::None;
    };
    let not_ready = |sent: &&crate::dispatch::Sent| {
        sent.succeeded == Some(false)
            && sent
                .error
                .as_deref()
                .is_some_and(|error| error.contains(PANE_NOT_READY))
    };
    let refusals = sent.iter().filter(|sent| not_ready(sent)).count();
    // Failed attempts: every failure but the refusals still free.
    let failures = sent.len() - refusals.min(NOT_READY_FREE);
    let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
    if not_ready(last) && refusals <= NOT_READY_FREE {
        return Attempts::Retry {
            number: sent.len(),
            due_ms: finished.saturating_add(waits.not_ready_wait_ms(refusals)),
        };
    }
    if failures > DELIVERY_RETRIES {
        return Attempts::Failed {
            why: "never reached its worker; cancel it and assign it again",
            spent: true,
            last_ms,
        };
    }
    Attempts::Retry {
        number: sent.len(),
        due_ms: finished.saturating_add(waits.retry_wait_ms(failures)),
    }
}

/// Whether `task`'s spent delivery is re-issued now: a first delivery
/// ([`TaskRow::reissuable`]) whose retries are spent and none of whose
/// attempts may have typed, [`Waits::reissue_after_ms`] after its latest
/// attempt finished (the database's clock, as `now_ms`).
pub(super) fn reissue_due(work: &Work, task: &TaskRow, attempts: Attempts, now_ms: i64) -> bool {
    matches!(attempts, Attempts::Failed { spent: true, last_ms, .. }
        if task.reissuable() && now_ms >= last_ms.saturating_add(work.waits.reissue_after_ms))
}

/// The key of the one more attempt a deploy gives `task`'s spent delivery,
/// if it is due: the latest `source.moved` record came after the
/// delivery's latest attempt finished, and no attempt was made for it yet
/// (`<key>-moved-<its event id>`). Rests on that record and the recorded
/// attempts, never on time alone.
pub(super) fn moved_attempt(
    work: &Work,
    task: &TaskRow,
    facts: &Facts,
    last_ms: i64,
) -> Option<String> {
    let moved = work.moved?;
    if moved.at_ms < last_ms {
        return None;
    }
    let key = format!("{}-moved-{}", task.delivery_key(), moved.id);
    (!facts.dispatched.iter().any(|sent| sent.key == key)).then_some(key)
}

/// Where each waiting task's delivery stands, with the task and its
/// session's facts.
pub(super) fn waiting_attempts<'a, 'r>(
    work: &'a Work,
    rows: &'r [Facts],
) -> Vec<(&'a TaskRow, &'r Facts, Attempts)> {
    work.tasks
        .iter()
        .filter(|task| matches!(task.state, TaskState::Assigned | TaskState::Revise))
        .filter_map(|task| {
            let facts = rows
                .iter()
                .find(|facts| facts.session_id == task.session_id)?;
            Some((task, facts, attempts(&work.waits, task, facts)))
        })
        .collect()
}

/// Waiting tasks whose delivery command succeeded, as (task, command): the
/// task is marked delivered now, not when the command was submitted.
pub(crate) fn delivered(work: &Work, rows: &[Facts]) -> Vec<(i64, i64)> {
    waiting_attempts(work, rows)
        .into_iter()
        .filter_map(|(task, _, attempts)| match attempts {
            Attempts::Delivered(command) => Some((task.id, command)),
            _ => None,
        })
        .collect()
}

/// The tasks to re-issue now, at `now_ms` (the database's clock): first
/// deliveries whose retries are spent, none of whose attempts may have
/// typed, [`Waits::reissue_after_ms`] after their latest attempt finished
/// ([`reissue_due`]), each with every attempt of its delivery. Rests on the
/// recorded attempts and their outcomes; the re-issue (one cancellation and
/// one assignment naming each other) is itself recorded.
pub(crate) fn reissues(work: &Work, rows: &[Facts], now_ms: i64) -> Vec<Reissue> {
    waiting_attempts(work, rows)
        .into_iter()
        .filter(|(task, _, attempts)| reissue_due(work, task, *attempts, now_ms))
        .map(|(task, facts, _)| Reissue {
            task: task.id,
            attempts: attempt_records(task, facts),
        })
        .collect()
}
