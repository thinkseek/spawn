//! The next fact of an execution that no interruption explains, and the
//! failed turn a refused request's end is told from.

use super::facts::{End, Stop, ToolFailure, Turn};
use super::records::{Interrupted, Recorded, Sent};
use super::rows::Execution;
use super::schedule::key;
use super::{Cause, Path};

/// The fact an interruption is told from.
pub(super) enum Fact {
    Turn { turn: Turn, cause: Cause },
    Tool { tool: ToolFailure, cause: Cause },
    End(End),
}

/// The failed turn an execution's end is told from when the model refused
/// it for good: the latest failed turn after `after` (the fact of the latest
/// interruption) and before the end (`end_event_id`, when known), if it is
/// a model error ([`Turn::model_error`]) and nothing made progress after it
/// (`progress_event_id`: the latest tool call or turn end).
pub(crate) fn refused(
    turns: &[Turn],
    progress_event_id: i64,
    after: i64,
    end_event_id: Option<i64>,
) -> Option<&Turn> {
    let turn = turns
        .iter()
        .rev()
        .find(|turn| turn.event_id > after && end_event_id.is_none_or(|end| turn.event_id < end))?;
    (turn.model_error() && progress_event_id < turn.event_id).then_some(turn)
}

/// The next fact of `execution` that no interruption explains, in log
/// order: the first failed turn or failed tool call after the latest one
/// recorded, or the end.
///
/// While a wait is open its execution's end is no interruption of its own —
/// the wait's revival resumes it — unless a Stop ended it: a person's
/// decision outranks the wait. A handoff's own Stop is no interruption
/// either: that end is the revival's. A restarted loop reads the same
/// records and so finds nothing to record twice.
pub(super) fn pending(
    records: &[Recorded],
    turns: &[Turn],
    tools: &[ToolFailure],
    execution: &Execution,
    stops: &[Stop],
    commands: &[Sent],
) -> Option<Fact> {
    let interruptions: Vec<&Interrupted> = records
        .iter()
        .filter_map(|record| match record {
            Recorded::Interrupted(interrupted) => Some(interrupted),
            Recorded::Cleared { .. } => None,
        })
        .collect();
    let last = interruptions.last().copied();
    let after = last.map_or(0, |record| record.fact_event_id);
    let cleared = |record: &Interrupted| {
        records.iter().any(|later| {
            matches!(later, Recorded::Cleared { event_id, .. } if *event_id > record.event_id)
        })
    };
    let open_wait =
        last.is_some_and(|record| record.explicit_path() == Some(Path::Wait) && !cleared(record));
    let turn = turns.iter().find_map(|turn| {
        turn.cause()
            .filter(|_| turn.event_id > after)
            .map(|cause| (turn, cause))
    });
    let tool = tools.iter().find_map(|tool| {
        tool.cause()
            .filter(|_| tool.event_id > after)
            .map(|cause| (tool, cause))
    });
    match (turn, tool) {
        // The first of the two in the log: a disk's tool failure and a
        // model's turn failure can sit in the same stretch of work.
        (Some((turn, _)), Some((tool, tool_cause))) if tool.event_id < turn.event_id => {
            return Some(Fact::Tool {
                tool: tool.clone(),
                cause: tool_cause,
            });
        }
        (Some((turn, turn_cause)), _) => {
            return Some(Fact::Turn {
                turn: turn.clone(),
                cause: turn_cause,
            });
        }
        (None, Some((tool, tool_cause))) => {
            return Some(Fact::Tool {
                tool: tool.clone(),
                cause: tool_cause,
            });
        }
        (None, None) => {}
    }
    // A handoff ends the execution with its own Stop.
    if last.is_some_and(|record| {
        record.explicit_path() == Some(Path::Handoff)
            && commands
                .iter()
                .any(|sent| sent.key == format!("{}-stop", key(&execution.id, record.attempt)))
    }) {
        return None;
    }
    let end = execution.end()?;
    if end.event_id <= after {
        return None;
    }
    let stopped = stops
        .iter()
        .rev()
        .any(|stop| !stop.ours() && stop.reached());
    if open_wait && !stopped {
        return None;
    }
    Some(Fact::End(end.clone()))
}
