//! What delivery did and does about one waiting task, for its stall
//! ([`delivery_status`]), and why a due delivery is held.

use spawn_core::observation::Ambiguity;

use super::attempts::{Attempts, attempts, delivery_attempts};
use super::orders::last_delivery_closed;
use super::prompts::one_line;
use super::rows::TaskRow;
use super::waits::not_ready_streak_diagnostic;
use super::work::{Work, duplicate_in_flight};
use crate::dispatch::Facts;

/// Why a delivery due now is not sent, if it is held: what `orders::delivery`
/// waits for on the worker. `settled`: as there.
fn held(task: &TaskRow, found: Option<&Facts>, settled: bool) -> Option<String> {
    let facts = found?;
    if facts.has_open_command() {
        return Some("a command is in flight in its session".to_string());
    }
    if facts.stopping() {
        return Some("its worker's stop is under way".to_string());
    }
    if !facts.live {
        // Started or resumed with the task: nothing to wait for.
        return None;
    }
    let ready = if task.is_revision() {
        facts.turn_stopped_idle()
    } else {
        facts.idle_at_prompt() || (settled && facts.turn_stopped_idle())
    };
    if ready {
        return None;
    }
    Some(
        match (facts.current_observation(), facts.observation.as_ref()) {
            (None, Some(latest)) => format!(
                "its worker has no judgement covering its latest fact (the latest, {}, is older)",
                latest.state.key()
            ),
            (None, None) => "its worker has no judgement yet".to_string(),
            (Some(current), _) if current.waits_on_own_job() => {
                "its worker waits on a background job of its own and the task it last got is \
                 still open"
                    .to_string()
            }
            (Some(current), _) if current.ambiguity != Some(Ambiguity::TurnStoppedIdle) => format!(
                "its worker is not idle at its prompt (judged {})",
                current.state.key()
            ),
            (Some(current), _) => format!(
                "its worker stopped at its prompt judged {} and the task it last got is still open",
                current.state.key()
            ),
        },
    )
}

/// What delivery did and does about one waiting task, for its stall
/// ([`crate::dispatch`](mod@crate::dispatch)'s `stall`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryStatus {
    /// Its retries are spent: it is re-issued, or [`Why::DeliveryFailed`](crate::dispatch::Why::DeliveryFailed)
    /// was its escalation.
    pub(crate) given_up: bool,
    /// Every attempt with its key and outcome (a failed one with its
    /// error), then what comes next: a retry due, or due and held and why,
    /// or none.
    pub(crate) line: String,
}

/// Where `task`'s delivery stands, at `now_ms` (the database's clock).
pub(crate) fn delivery_status(
    work: &Work,
    task: &TaskRow,
    found: Option<&Facts>,
    now_ms: i64,
) -> DeliveryStatus {
    let sent = found
        .map(|facts| delivery_attempts(task, facts))
        .unwrap_or_default();
    let mut parts = Vec::new();
    let mut last_error: Option<&str> = None;
    for attempt in &sent {
        parts.push(match attempt.succeeded {
            None => format!("`{}` in flight", attempt.key),
            Some(true) => format!("`{}` succeeded", attempt.key),
            Some(false) => {
                let error = attempt.error.as_deref().unwrap_or("no error recorded");
                let said = if last_error == Some(error) {
                    "the same error".to_string()
                } else {
                    one_line(error, 200)
                };
                last_error = Some(error);
                format!("`{}` failed ({said})", attempt.key)
            }
        });
    }
    let tried = if parts.is_empty() {
        "nothing sent yet".to_string()
    } else {
        format!("attempts: {}", parts.join("; "))
    };
    if let Some(existing) = duplicate_in_flight(work, task) {
        return DeliveryStatus {
            given_up: true,
            line: format!(
                "{tried}; held: duplicate brief already delivered and in flight on task #{} ({})",
                existing.id, existing.session_id
            ),
        };
    }
    let settled = found.is_some_and(|facts| last_delivery_closed(work, facts));
    let mut given_up = false;
    let attempts = found.map_or(Attempts::None, |facts| attempts(&work.waits, task, facts));
    let next = match attempts {
        Attempts::None => held(task, found, settled).map_or_else(
            || "its first attempt goes on the next pass".to_string(),
            |why| format!("its first attempt is held: {why}"),
        ),
        Attempts::Open => "an attempt is in flight".to_string(),
        Attempts::Delivered(_) => {
            "the last attempt succeeded; the task is marked delivered on the next pass".to_string()
        }
        Attempts::Retry { number, due_ms } => {
            let key = format!("{}-retry-{number}", task.delivery_key());
            if now_ms < due_ms {
                format!(
                    "retry `{key}` due in {}s",
                    (due_ms - now_ms).saturating_add(999) / 1000
                )
            } else {
                held(task, found, settled).map_or_else(
                    || format!("retry `{key}` due now"),
                    |why| format!("retry `{key}` due and held: {why}"),
                )
            }
        }
        // A first delivery spent without typing is re-issued, not escalated.
        Attempts::Failed {
            spent: true,
            last_ms,
            ..
        } if task.reissuable() => {
            given_up = true;
            let due = last_ms.saturating_add(work.waits.reissue_after_ms);
            let when = if now_ms < due {
                format!("in {}s", (due - now_ms).saturating_add(999) / 1000)
            } else {
                "now".to_string()
            };
            format!(
                "not tried again: its retries are spent and nothing was typed; it is re-issued \
                 (cancelled and assigned again) {when}"
            )
        }
        Attempts::Failed { why, spent, .. } => {
            given_up = spent;
            format!("not tried again: it {why} (escalated as delivery failed)")
        }
    };
    let mut line = format!("{tried}; {next}");
    if !given_up && let Some(diag) = not_ready_streak_diagnostic(&task.session_id, &sent) {
        line.push_str("; ");
        line.push_str(&diag);
    }
    DeliveryStatus { given_up, line }
}
