//! An agy `PLANNER_RESPONSE` step: its model call's usage and the tools it
//! starts.

use std::borrow::Cow;

use serde_json::Value;

use super::agy_pending::{agy_cancel_intent, agy_finish_pending};
use super::normalized::{Normalized, keyed};
use super::summary::{sanitize_words_summary, tool_summary, tool_summary_whole};
use super::utc::utc_ms;
use crate::event::EventKind;

/// The summary of an agy tool call: `run_command` mapped to `Bash`, other
/// file/search/web/subagent tools delegated to [`tool_summary`], and `mcp_*`
/// calls with a `toolSummary` field sanitized through leading plain words.
fn agy_summary(name: &str, args: Option<&Value>) -> (Option<String>, bool) {
    let decoded: Option<Cow<'_, Value>> = match args {
        Some(v @ Value::Object(_)) => Some(Cow::Borrowed(v)),
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .map(Cow::Owned),
        _ => None,
    };
    let Some(args) = decoded.as_deref() else {
        return (None, false);
    };
    if name == "run_command"
        && let Some(command) = args.get("CommandLine").and_then(Value::as_str)
    {
        let input = serde_json::json!({ "command": command });
        return (
            tool_summary("Bash", Some(&input)),
            tool_summary_whole("Bash", Some(&input)),
        );
    }
    if let Some(summary) = tool_summary(name, Some(args)) {
        return (Some(summary), tool_summary_whole(name, Some(args)));
    }
    if let Some(ts) = args.get("toolSummary").and_then(Value::as_str) {
        return (sanitize_words_summary(ts), false);
    }
    (None, false)
}

/// An agy `PLANNER_RESPONSE` step ([`agy_line`](super::agy::agy_line)): its model call's usage,
/// then a tool started per call, or, with no call, the turn's end unless
/// background work is open.
pub(super) fn agy_planner(
    value: &Value,
    step: u64,
    cursor: &mut crate::driver::LineCursor,
) -> Vec<Normalized> {
    let native = cursor.native.clone();
    let key = |rest: &str| format!("{native}:{step}:{rest}");
    let field = |name: &str| value.get(name).and_then(Value::as_str);
    let mut events = Vec::new();
    let count = |name: &str| value.get(name).and_then(Value::as_u64).unwrap_or(0);
    let (input, output, cache_read) = (
        count("input_tokens"),
        count("output_tokens"),
        count("cache_read_tokens"),
    );
    if (input, output, cache_read) != (0, 0, 0)
        && let Some(at_ms) = field("created_at").and_then(utc_ms)
    {
        let model = field("model")
            .filter(|model| !model.is_empty())
            .unwrap_or("unknown");
        events.push(keyed(
            EventKind::ModelUsage {
                message_id: format!("{native}:{step}"),
                model: model.to_string(),
                at_ms,
                input_tokens: input,
                output_tokens: output,
                cache_write_tokens: 0,
                cache_read_tokens: cache_read,
            },
            key("usage"),
        ));
    }
    let status = field("status");
    if matches!(status, Some("ERROR" | "FAILED")) {
        events.extend(agy_finish_pending(cursor));
        return events;
    }
    if matches!(
        status,
        Some("CANCELLED" | "CANCELED" | "ABORTED" | "INTERRUPTED")
    ) {
        events.extend(agy_finish_pending(cursor));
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
    let calls = value
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if calls.is_empty() {
        events.extend(agy_finish_pending(cursor));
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
    for (index, call) in calls.iter().enumerate() {
        let name = call
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or("unknown");
        let (summary, summary_whole) = agy_summary(name, call.get("args"));
        events.push(keyed(
            EventKind::ToolStarted {
                tool_name: name.to_string(),
                tool_use_id: format!("{native}:{step}:{index}"),
                summary,
                summary_whole,
            },
            key(&format!("{index}:started")),
        ));
        cursor.pending_tools.push((step, index));
        if let Some(intent) = agy_cancel_intent(name, call.get("args")) {
            cursor.pending_cancels.insert((step, index), intent);
        }
    }
    events
}
