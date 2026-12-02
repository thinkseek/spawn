//! The agy tool calls a cursor holds waiting for a result, and the
//! cancel or kill each may resolve.

use serde_json::Value;

use super::agy_ids::agy_job_id;
use super::normalized::{Normalized, keyed};
use crate::event::{EventKind, JobEnd};

/// Pending cancel/kill intent of an agy `manage_task` or `manage_subagents` call.
pub(super) fn agy_cancel_intent(
    name: &str,
    args: Option<&Value>,
) -> Option<crate::driver::PendingCancel> {
    let parsed_args;
    let obj = match args? {
        Value::Object(map) => map,
        Value::String(raw) => {
            parsed_args = serde_json::from_str::<Value>(raw).ok()?;
            parsed_args.as_object()?
        }
        _ => return None,
    };
    let action = obj
        .get("Action")
        .or_else(|| obj.get("action"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())?;
    match name {
        "manage_task" => {
            let how = match action.as_str() {
                "kill" => JobEnd::Killed,
                "cancel" | "stop" => JobEnd::Stopped,
                _ => return None,
            };
            let job_id = obj
                .get("TaskId")
                .or_else(|| obj.get("task_id"))
                .or_else(|| obj.get("taskId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .and_then(agy_job_id)?
                .to_string();
            Some(crate::driver::PendingCancel::Task { job_id, how })
        }
        "manage_subagents" => match action.as_str() {
            "kill" => {
                let ids: Vec<String> = obj
                    .get("ConversationIds")
                    .or_else(|| obj.get("conversation_ids"))
                    .or_else(|| obj.get("conversationIds"))
                    .and_then(Value::as_array)?
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter_map(agy_job_id)
                    .map(str::to_string)
                    .collect();
                (!ids.is_empty()).then_some(crate::driver::PendingCancel::Subagents {
                    ids,
                    how: JobEnd::Killed,
                })
            }
            "kill_all" => Some(crate::driver::PendingCancel::AllSubagents {
                how: JobEnd::Killed,
            }),
            _ => None,
        },
        _ => None,
    }
}

/// The calls of `cursor` still waiting for a result, ended now: a new
/// prompt, or an answer with no call, comes after them (an interrupt cut
/// them, and Esc writes no line).
pub(super) fn agy_finish_pending(cursor: &mut crate::driver::LineCursor) -> Vec<Normalized> {
    let native = cursor.native.clone();
    cursor.pending_cancels.clear();
    cursor
        .pending_tools
        .drain(..)
        .map(|(made, index)| agy_completed(&native, made, index, None))
        .collect()
}

/// The end of the agy tool call `index` of step `made`.
pub(super) fn agy_completed(
    native: &str,
    made: u64,
    index: usize,
    output_preview: Option<String>,
) -> Normalized {
    let id = format!("{native}:{made}:{index}");
    keyed(
        EventKind::ToolCompleted {
            tool_use_id: id.clone(),
            duration_ms: None,
            output_preview,
        },
        format!("{id}:completed"),
    )
}
