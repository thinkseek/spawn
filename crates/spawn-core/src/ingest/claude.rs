//! Claude Code's session transcript, one JSON object per line: its events

use serde_json::Value;

use super::jobs::{job_ends, tool_jobs};
use super::normalized::{Normalized, block_type, keyed, output_preview_of, text_of, whole_text};
use super::summary::{tool_summary, tool_summary_whole};
use super::utc::utc_ms;
use crate::event::EventKind;

fn tool_results(blocks: &[Value]) -> Vec<Normalized> {
    blocks
        .iter()
        .filter(|block| block_type(block) == Some("tool_result"))
        .filter_map(|block| {
            let id = block.get("tool_use_id").and_then(Value::as_str)?;
            Some(
                if block.get("is_error").and_then(Value::as_bool) == Some(true) {
                    keyed(
                        EventKind::ToolFailed {
                            tool_use_id: id.to_string(),
                            error: text_of(block.get("content").unwrap_or(&Value::Null)),
                        },
                        format!("{id}:failed"),
                    )
                } else {
                    keyed(
                        EventKind::ToolCompleted {
                            tool_use_id: id.to_string(),
                            duration_ms: None,
                            output_preview: block.get("content").and_then(output_preview_of),
                        },
                        format!("{id}:completed"),
                    )
                },
            )
        })
        .collect()
}

fn user_text(content: &Value, uuid: &str) -> Vec<Normalized> {
    let text = whole_text(content);
    let mut events = job_ends(&text);
    events.extend(user_turn(content, uuid));
    events.extend(taken(&text, uuid));
    events
}

fn taken(text: &str, uuid: &str) -> Vec<Normalized> {
    crate::message::markers(text)
        .into_iter()
        .map(|command_id| {
            keyed(
                EventKind::MessageTaken { command_id },
                format!("{uuid}:taken:{}", command_id.0),
            )
        })
        .collect()
}

fn user_turn(content: &Value, uuid: &str) -> Vec<Normalized> {
    let text = text_of(content);
    let text = text.trim_start();
    if text.starts_with("[Request interrupted") {
        vec![keyed(
            EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
            uuid.to_string(),
        )]
    } else if text.is_empty()
        || text.starts_with("<command-")
        || text.starts_with("<local-command-")
    {
        Vec::new()
    } else {
        vec![keyed(EventKind::MessageReceived {}, uuid.to_string())]
    }
}

fn compacted(value: &Value, uuid: &str) -> Normalized {
    let meta = value.get("compactMetadata");
    keyed(
        EventKind::SessionCompacted {
            trigger: meta
                .and_then(|meta| meta.get("trigger"))
                .and_then(Value::as_str)
                .map(str::to_string),
            pre_tokens: meta
                .and_then(|meta| meta.get("preTokens"))
                .and_then(Value::as_u64),
        },
        format!("{uuid}:compacted"),
    )
}

/// The events in one Claude Code transcript line. Which lines are an
pub fn claude_line(line: &str) -> Vec<Normalized> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let field = |name: &str| value.get(name).and_then(Value::as_str);
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let Some(uuid) = field("uuid") else {
        return Vec::new();
    };
    let content = value.pointer("/message/content").unwrap_or(&Value::Null);
    let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
    match field("type") {
        Some("system") if field("subtype") == Some("turn_duration") => vec![keyed(
            EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
            uuid.to_string(),
        )],
        Some("system") if field("subtype") == Some("compact_boundary") => {
            vec![compacted(&value, uuid)]
        }
        Some("assistant")
            if value.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) =>
        {
            vec![keyed(
                EventKind::TurnFailed {
                    error: text_of(content),
                    status: value.get("apiErrorStatus").and_then(Value::as_i64),
                    error_kind: field("error").map(str::to_string),
                },
                uuid.to_string(),
            )]
        }
        Some("assistant") => blocks
            .iter()
            .filter(|block| block_type(block) == Some("tool_use"))
            .filter_map(|block| {
                let id = block.get("id").and_then(Value::as_str)?;
                let name = block.get("name").and_then(Value::as_str)?;
                Some(keyed(
                    EventKind::ToolStarted {
                        tool_name: name.to_string(),
                        tool_use_id: id.to_string(),
                        summary: tool_summary(name, block.get("input")),
                        summary_whole: tool_summary_whole(name, block.get("input")),
                    },
                    format!("{id}:started"),
                ))
            })
            .collect(),
        Some("user")
            if blocks
                .iter()
                .any(|block| block_type(block) == Some("tool_result")) =>
        {
            let mut events = tool_results(blocks);
            events.extend(tool_jobs(&value, blocks));
            events
        }
        Some("user") if value.get("isMeta").and_then(Value::as_bool) != Some(true) => {
            user_text(content, uuid)
        }
        Some("attachment")
            if value.pointer("/attachment/type").and_then(Value::as_str)
                == Some("queued_command") =>
        {
            let Some(prompt) = value.pointer("/attachment/prompt") else {
                return Vec::new();
            };
            let text = whole_text(prompt);
            if value
                .pointer("/attachment/commandMode")
                .and_then(Value::as_str)
                == Some("prompt")
            {
                taken(&text, uuid)
            } else {
                job_ends(&text)
            }
        }
        _ => Vec::new(),
    }
}

/// The model usage an assistant line of a Claude Code transcript carries.
pub fn claude_usage(line: &str) -> Option<Normalized> {
    if !line.contains("\"usage\"") {
        return None;
    }
    let value = serde_json::from_str::<Value>(line).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let message = value.get("message")?;
    let id = message
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let usage = message.get("usage")?;
    let at_ms = utc_ms(value.get("timestamp").and_then(Value::as_str)?)?;
    let count = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    let (input, output, cache_write, cache_read) = (
        count("input_tokens"),
        count("output_tokens"),
        count("cache_creation_input_tokens"),
        count("cache_read_input_tokens"),
    );
    if input == 0 && output == 0 && cache_write == 0 && cache_read == 0 {
        return None;
    }
    let model = message
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .unwrap_or("unknown");
    Some(keyed(
        EventKind::ModelUsage {
            message_id: id.to_string(),
            model: model.to_string(),
            at_ms,
            input_tokens: input,
            output_tokens: output,
            cache_write_tokens: cache_write,
            cache_read_tokens: cache_read,
        },
        format!("usage:{id}:{input}:{output}:{cache_write}:{cache_read}"),
    ))
}

pub(crate) fn claude_version(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    let version = value.get("version").and_then(Value::as_str)?.trim();
    (!version.is_empty() && version.len() <= 64).then(|| version.to_string())
}
