//! The classification, a pure function of the facts: who sent the Stop
//! that ended an execution, whether its terminal server is gone, and the
//! cause of its end.

use serde_json::{Map, Value, json};
use spawn_core::port::{ServerSeen, TerminalServer};

use super::Cause;
use super::facts::{Facts, RecordedEndCause, Stop, StopFact, StopKind};
use crate::deliver::Work;

/// The evidence of a `restarted` or `reassigned` end: the Stop that ended
/// it (its command, principal, action and key) and what moved the work
/// (the task and its `n`; the task, the new one and its worker's session,
/// `to_session`).
pub(super) fn moved_evidence(stop_fact: &StopFact<'_>, evidence: &mut Map<String, Value>) {
    let stop = stop_fact.stop;
    evidence.insert("command_id".to_string(), json!(stop.command_id));
    evidence.insert("principal".to_string(), json!(stop.principal));
    evidence.insert("command".to_string(), json!(stop.action));
    evidence.insert("key".to_string(), json!(stop.key));
    match &stop_fact.kind {
        StopKind::Restarted { task, n } => {
            evidence.insert("task".to_string(), json!(task));
            evidence.insert("n".to_string(), json!(n));
        }
        StopKind::Reassigned {
            task,
            to_task,
            to_session,
        } => {
            evidence.insert("task".to_string(), json!(task));
            evidence.insert("to_task".to_string(), json!(to_task));
            evidence.insert("to_session".to_string(), json!(to_session));
        }
        StopKind::Other | StopKind::CancelledTask => {}
    }
}

/// The dispatcher's original Stop when `last` (the latest Stop that may
/// have stopped the execution, excluding the recovery's own) was sent by
/// the dispatcher; a retry of the dispatcher's Stop
/// (`stop-<execution>-retry-<n>`) stands for the first non-retry Stop it
/// retries. `None` when `last` is anyone else's.
fn dispatchers_stop<'a>(stops: &'a [Stop], last: &'a Stop) -> Option<&'a Stop> {
    let dispatcher = crate::dispatch::DISPATCHER;
    if last.principal != dispatcher {
        return None;
    }
    if last.key.starts_with("stop-") {
        stops
            .iter()
            .find(|stop| stop.principal == dispatcher && !stop.key.starts_with("stop-"))
    } else {
        Some(last)
    }
}

fn moved_from_stop(stop: &Stop, session: &str, work: &Work) -> Option<StopKind> {
    if let Some((task, n)) = stop
        .key
        .strip_prefix("restart-")
        .and_then(|rest| rest.strip_suffix("-stop"))
        .and_then(|rest| rest.split_once('-'))
    {
        let (task, n) = (task.parse::<i64>().ok()?, n.parse::<i64>().ok()?);
        return work
            .tasks
            .iter()
            .any(|row| {
                row.id == task
                    && row.session_id == session
                    && row.restart.as_ref().is_some_and(|restart| restart.n == n)
            })
            .then_some(StopKind::Restarted { task, n });
    }
    let task = stop
        .key
        .strip_prefix("reassign-")
        .and_then(|rest| rest.strip_suffix("-stop"))?
        .parse::<i64>()
        .ok()?;
    let from_rows = work.tasks.iter().find_map(|row| {
        (row.id == task && row.session_id == session)
            .then(|| {
                row.reassigned_as
                    .zip(Some(row.reassigned_to_session.clone()))
            })
            .flatten()
    });
    let from_cancelled = || {
        work.cancelled.iter().find_map(|row| {
            (row.id == task && row.session_id == session)
                .then(|| {
                    row.reassigned_as
                        .zip(Some(row.reassigned_to_session.clone()))
                })
                .flatten()
        })
    };
    let (to_task, to_session) = from_rows.or_else(from_cancelled)?;
    Some(StopKind::Reassigned {
        task,
        to_task,
        to_session,
    })
}

/// The latest Stop or Discard that may have stopped an execution of
/// `session` (never the recovery's own), paired with its dispatcher
/// attribution (`cancel-stop-`, `restart-`, or `reassign-`) backed by the
/// mission rows when the dispatcher sent it.
pub(crate) fn stop_fact<'a>(stops: &'a [Stop], session: &str, work: &Work) -> Option<StopFact<'a>> {
    let last = stops
        .iter()
        .rev()
        .find(|stop| !stop.ours() && stop.reached())?;
    let kind = if let Some(origin) = dispatchers_stop(stops, last) {
        if origin.cancelled_task() {
            StopKind::CancelledTask
        } else {
            moved_from_stop(origin, session, work).unwrap_or(StopKind::Other)
        }
    } else {
        StopKind::Other
    };
    Some(StopFact { stop: last, kind })
}

/// Whether the terminal server that ran an execution is gone, `now` being
/// the server that answers (or none). A server is told as a process is, by
/// when it started, never by whether something answers: after a host
/// restart the first resume starts a new server, and an end processed after
/// it must read as the restart all the same, whatever the order of the ends.
///
/// - No server answers: gone.
/// - The execution's server was recorded when its terminal started
///   (`ran_on`): gone when the one that answers is another. Never the
///   execution's record time: its terminal's start may be what started the
///   server, a whole launch after the record.
/// - None was recorded (an execution started before it was kept, or whose
///   record failed): gone when the answering server started after the
///   execution's record (`recorded_at_ms`): that server is not the one it
///   ran on, which started before it (a host restart's survivors started
///   before the boot).
/// - A host that cannot tell which server answers: not gone (today's
///   rule), so an end reads as a crash, never as a restart it cannot show.
pub(crate) fn server_gone(
    ran_on: Option<&TerminalServer>,
    recorded_at_ms: i64,
    now: ServerSeen,
) -> bool {
    match now {
        ServerSeen::Gone => true,
        ServerSeen::Answers(None) => false,
        ServerSeen::Answers(Some(answers)) => match ran_on {
            Some(ran) => *ran != answers,
            None => answers.started_at_ms > recorded_at_ms,
        },
    }
}

/// The cause of an execution's end, its facts given. The first that holds
/// wins, in the contract's order: a person's Stop before the budget, a
/// memory kill before a host restart, a full disk before a database outage,
/// a signal before a clean exit.
pub(crate) fn classify(facts: &Facts<'_>) -> Cause {
    if let Some(stop) = &facts.stop {
        return match stop.kind {
            StopKind::Restarted { .. } => Cause::Restarted,
            StopKind::Reassigned { .. } => Cause::Reassigned,
            StopKind::Other | StopKind::CancelledTask => Cause::Stopped,
        };
    }
    if facts
        .end
        .is_some_and(|end| end.cause == RecordedEndCause::Stopped)
    {
        return Cause::Stopped;
    }
    if facts.over_budget.is_some() {
        return Cause::Budget;
    }
    if facts.memory.is_some() {
        return Cause::MemoryLimit;
    }
    if facts.terminal_server_gone {
        return Cause::HostRestart;
    }
    if facts.disk.is_some() {
        return Cause::DiskFull;
    }
    if facts.outage.is_some() {
        return Cause::DatabaseUnavailable;
    }
    // The engine's own end after a request the model will never accept:
    // resuming it sends the same request again.
    if facts.model_error.is_some()
        && facts
            .end
            .is_none_or(|end| end.cause != RecordedEndCause::Lost)
    {
        return Cause::ModelError;
    }
    // A signal, a non-zero code, or a terminal gone while its server lived:
    // the engine did not exit by itself.
    if facts.end.is_some_and(|end| {
        end.exit_code.is_some_and(|code| code != 0)
            || end.signal.is_some()
            || end.cause == RecordedEndCause::Lost
    }) {
        return Cause::Crashed;
    }
    Cause::Exited
}

/// The `retry_at_ms` a 429's text names, when it names one: Relay-style
/// quota messages end with "… available again at 22:00 UTC", and waiting
/// past that is what the owner asked for. `at_ms` is the record's own time
/// (the day the clock is on); a time already past is the next day's.
pub(crate) fn retry_at(text: &str, at_ms: i64) -> Option<i64> {
    let marker = "available again at ";
    let lower = text.to_lowercase();
    let start = lower.find(marker)? + marker.len();
    let rest = &lower[start..];
    let time = rest.split_whitespace().next()?;
    let (hour, minute) = time.split_once(':')?;
    let hour: i64 = hour
        .trim_end_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()?;
    let minute: i64 = minute
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    let day_ms = 86_400_000;
    let midnight = at_ms - at_ms.rem_euclid(day_ms);
    let mut at = midnight + (hour * 60 + minute) * 60_000;
    if at <= at_ms {
        at += day_ms;
    }
    Some(at)
}
