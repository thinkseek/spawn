//! The Antigravity CLI's (`agy`) full transcript, one step per line, read

use serde_json::Value;

use super::agy_end::{
    agy_is_explicit_task_end, agy_is_still_running_notice, agy_job_end, agy_stops_all_work,
    agy_subagent_end,
};
use super::agy_generic::agy_generic;
use super::agy_ids::agy_sender;
use super::agy_pending::agy_finish_pending;
use super::agy_planner::agy_planner;
use super::agy_tracked::{agy_close_tracked_id, agy_drain_all_open_work, agy_explicit_named_ends};
use super::normalized::{Normalized, keyed};
use crate::event::EventKind;

/// The events in one line of agy's full transcript, read through `cursor`
pub fn agy_line(line: &str, cursor: &mut crate::driver::LineCursor) -> Vec<Normalized> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let Some(step) = value.get("step_index").and_then(Value::as_u64) else {
        return Vec::new();
    };
    if step == 0 && cursor.last_step.is_some_and(|prev| prev > 0) {
        cursor.pending_tools.clear();
        cursor.pending_cancels.clear();
        cursor.open_jobs.clear();
        cursor.open_subagents.clear();
        cursor.closed_jobs.clear();
    }
    let field = |name: &str| value.get(name).and_then(Value::as_str);
    let native = cursor.native.clone();
    let key = |rest: &str| format!("{native}:{step}:{rest}");
    cursor.last_step = Some(step);
    let content = field("content").unwrap_or_default();
    match field("type") {
        Some("USER_INPUT") => {
            let mut events = agy_finish_pending(cursor);
            let trimmed = content.trim_start();
            if trimmed.starts_with("[Request interrupted")
                || trimmed.starts_with("[User interrupted")
                || trimmed.starts_with("[Turn cancelled")
                || trimmed.starts_with("[Turn canceled")
            {
                if !cursor.work_open() {
                    events.push(keyed(
                        EventKind::TurnStopped {
                            input_tokens: None,
                            output_tokens: None,
                        },
                        key("stopped"),
                    ));
                }
                return events;
            }
            events.push(keyed(EventKind::MessageReceived {}, key("received")));
            events.extend(
                crate::message::markers(content)
                    .into_iter()
                    .map(|command_id| {
                        keyed(
                            EventKind::MessageTaken { command_id },
                            key(&format!("taken:{}", command_id.0)),
                        )
                    }),
            );
            events
        }
        Some("PLANNER_RESPONSE") => agy_planner(&value, step, cursor),
        Some("GENERIC") => agy_generic(&value, step, cursor),
        Some("SYSTEM_MESSAGE") => agy_system_message(content, &native, step, cursor),
        _ => Vec::new(),
    }
}

fn agy_system_message(
    content: &str,
    native: &str,
    step: u64,
    cursor: &mut crate::driver::LineCursor,
) -> Vec<Normalized> {
    if let Some(how) = agy_stops_all_work(content) {
        return agy_drain_all_open_work(native, step, how, cursor);
    }
    let key = |rest: &str| format!("{native}:{step}:{rest}");
    if let Some(sender) = agy_sender(content) {
        if agy_is_still_running_notice(content) {
            return Vec::new();
        }
        let how = if cursor.open_jobs.remove(sender) {
            Some(agy_job_end(content))
        } else if cursor.open_subagents.remove(sender) {
            Some(agy_subagent_end(content))
        } else if sender != "system" {
            (!cursor.closed_jobs.contains(sender) && agy_is_explicit_task_end(content, sender))
                .then(|| agy_job_end(content))
        } else {
            None
        };
        if let Some(how) = how {
            cursor.closed_jobs.insert(sender.to_string());
            return vec![keyed(
                EventKind::JobEnded {
                    job_id: sender.to_string(),
                    how,
                },
                key(&format!("job:{sender}:ended")),
            )];
        }
        if sender != "system" {
            return Vec::new();
        }
    }
    agy_explicit_named_ends(content, "", None, cursor)
        .into_iter()
        .filter_map(|(id, how)| agy_close_tracked_id(native, step, &id, how, cursor))
        .collect()
}
