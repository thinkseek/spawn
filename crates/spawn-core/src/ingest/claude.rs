//! Claude Code's session transcript, one JSON object per line: its events
//! ([`claude_line`]), its model usage ([`claude_usage`]) and the engine
//! version it names ([`claude_version`]).

use serde_json::Value;

use super::jobs::{job_ends, tool_jobs};
use super::normalized::{Normalized, block_type, keyed, output_preview_of, text_of, whole_text};
use super::summary::{tool_summary, tool_summary_whole};
use super::utc::utc_ms;
use crate::event::EventKind;

/// The tool ends in a user line's `tool_result` blocks.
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

/// What a user line that is not a tool result means: a prompt, an
/// interrupt (which stops the turn), or a slash command (nothing). A
/// prompt that is the engine's notification about a background job also
/// ends the jobs it reports, before the turn it starts.
fn user_text(content: &Value, uuid: &str) -> Vec<Normalized> {
    let text = whole_text(content);
    let mut events = job_ends(&text);
    events.extend(user_turn(content, uuid));
    events.extend(taken(&text, uuid));
    events
}

/// The messages a user line took: one `message.taken` for each command
/// whose marker it holds ([`crate::message`]), keyed by the line and the
/// command, so a line read again records nothing and a line the engine
/// wrote twice (two lines) is taken twice.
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

/// The turn a user line that is not a tool result starts or stops.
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

/// The `session.compacted` of a `compact_boundary` line, keyed by the line:
/// what started it and the tokens before it, from its `compactMetadata`
/// when the line names them.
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
/// execution's is decided by where they are in the file (the Bridge reads
/// from the transcript's length when the execution started), never by the
/// time a line claims: that time is written by the engine.
///
/// - a prompt (a user line that is not a tool result) starts a turn; one
///   that holds a message's marker took that message (`message.taken`,
///   [`crate::message`]);
/// - an input typed while the agent works, which the engine gives it at its
///   next step and writes only as an `attachment` of type `queued_command`
///   with `commandMode` `prompt` (objective 214), takes the markers it holds
///   the same way and starts no turn; a `queued_command` of any other mode
///   is the engine's own text and takes nothing;
/// - each `tool_use` block of an assistant line starts a tool, and each
///   `tool_result` block of a user line ends one, failed when `is_error`;
/// - `system`/`turn_duration`, written when a turn ends, and an interrupt
///   stop the turn; an API error line fails it;
/// - `system`/`compact_boundary`, written when the engine compacts the
///   session's context, is `session.compacted` (`compacted`).
///
/// Sub-agent (`isSidechain`) lines are the sub-agent's, not the session's.
///
/// Background jobs ([`BackgroundJobKind`](crate::event::BackgroundJobKind)) are read from the same lines:
///
/// - a tool result that started one: a Bash's `backgroundTaskId`, a
///   Monitor's `taskId`, a background Agent's `agentId`, or a `SendMessage`
///   that resumed a finished Agent (`tool_job`), keyed by the job's id and
///   the call; one that stopped one: a `TaskStop` that succeeded;
/// - the engine's notification that one ended (`<task-notification>` with a
///   `<status>`, or a Monitor's expiry event; not an Agent's pause), as the
///   engine gave it to the agent: mid-turn (an `attachment` of type
///   `queued_command`) or as the prompt of a turn of its own (a user line).
///   Each is keyed by the job's id and a digest of the notification
///   (`notification_key`), so a second copy adds nothing.
///
/// The engine's queue (`queue-operation`) is not read. What it queues for
/// the agent comes back as one of those copies, after the tool result that
/// started the job; but it also queues the notifications of sub-agents'
/// jobs (then removes them and hands them to the sub-agent), and it can
/// queue a quick job's end before it writes the result that started it.
pub fn claude_line(line: &str) -> Vec<Normalized> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let field = |name: &str| value.get(name).and_then(Value::as_str);
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    // No line id: the engine's queue (`queue-operation`), which is not read.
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
                    // Claude Code 2.1 tags the line with the failed
                    // request's status and its own error class; older
                    // engines write neither, and the recovery reads the
                    // text (crate::bridge's `EndCause` note).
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
                // An input typed while the agent worked, given to it at its
                // next step (objective 214): its only transcript line. It
                // takes its markers as a user line does, and starts no turn.
                taken(&text, uuid)
            } else {
                // The engine's own text (a job's notification): it ends its
                // jobs and takes nothing, whatever it quotes.
                job_ends(&text)
            }
        }
        _ => Vec::new(),
    }
}

/// The model usage an assistant line of a Claude Code transcript carries:
/// a line of `type` `assistant` with `message.id`, `message.usage` and a
/// readable `timestamp` (the model `unknown` when `message.model` is
/// missing). Claude Code writes one line per content block, each repeating
/// the id, the model and the usage: the key is the message id with its four
/// counts, so an identical repeat appends nothing, and a line whose usage
/// grew is one more event, which the cost step folds into the same message
/// (crate spawn-cli's `cost`: once per message id, its largest usage, its
/// earliest time). A usage of four zeros (the engine's own synthetic
/// messages) costs nothing and gives none. A sub-agent's line
/// (`isSidechain`) is a model call too, and counts.
pub fn claude_usage(line: &str) -> Option<Normalized> {
    // Most lines carry no usage: skip them unparsed.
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

/// The engine version a Claude Code transcript line names (its `version`
/// field). Like [`claude_line`], the caller reads only the execution's part
/// of the file.
pub(crate) fn claude_version(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    let version = value.get("version").and_then(Value::as_str)?.trim();
    (!version.is_empty() && version.len() <= 64).then(|| version.to_string())
}
