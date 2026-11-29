//! Background jobs in a Claude Code transcript: the tool results that start
//! or stop one, and the engine's `<task-notification>` that ends one.

use serde_json::Value;

use super::normalized::{Normalized, block_type, keyed, whole_text};
use crate::event::{BackgroundJobKind, EventKind, JobEnd};

/// Opens every notification the engine gives the agent about a background
/// job (and the line that carries it must start with it).
const NOTIFICATION: &str = "<task-notification>";

/// The longest job id kept; the engine's are 9 characters (an Agent's 17).
pub(super) const MAX_JOB_ID: usize = 64;

/// How a background Agent's notification ends its summary when the agent
/// only paused: it stopped with background work of its own still running,
/// may resume on its own, and notifies again under the same id. That is no
/// end of the job.
const AGENT_PAUSED: &str = "is waiting on its own background work";

/// A job id as the engine writes it (`b8w03og7k`): letters, digits, `_` and
/// `-`, not starting with `_` (the engine's own markers, such as
/// `__orphan_summary__:shell`, are no job). Anything else is no id.
fn job_id(text: &str) -> Option<&str> {
    let id = text.trim();
    (!id.is_empty()
        && id.len() <= MAX_JOB_ID
        && !id.starts_with('_')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
    .then_some(id)
}

/// The leading id-like run of `text` (`b8w03og7k. Output is…` gives
/// `b8w03og7k`).
fn leading_id(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(text.len());
    job_id(&text[..end])
}

/// A start of job `id`, keyed by the tool call whose result started it
/// (`by`, its `tool_use_id`): a background Agent resumed under its id runs
/// again, and that run's start is a record of its own.
fn job_started(id: &str, kind: BackgroundJobKind, by: &str) -> Normalized {
    keyed(
        EventKind::JobStarted {
            job_id: id.to_string(),
            kind,
        },
        format!("job:{id}:started:{by}"),
    )
}

/// An end of job `id`, keyed by `what` ended it: the notification
/// ([`notification_key`]) or the `TaskStop` call.
fn job_ended(id: &str, how: JobEnd, what: &str) -> Normalized {
    keyed(
        EventKind::JobEnded {
            job_id: id.to_string(),
            how,
        },
        format!("job:{id}:{what}"),
    )
}

/// The key of the end a notification records: a digest of the whole
/// notification (FNV-1a, the same across builds and hosts). A copy of one
/// notification (mid-turn and as a prompt, byte for byte the same) records
/// one end; a later run of the same Agent ends with another notification
/// (its own result and usage), so with an end of its own.
fn notification_key(body: &str) -> String {
    let digest = body.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("ended:{digest:016x}")
}

/// Whether a notification's `<summary>` says a background Agent only paused
/// ([`AGENT_PAUSED`]). The agent's description is quoted in the summary, so
/// only the summary's end is read.
fn agent_paused(body: &str) -> bool {
    element(body, "summary").is_some_and(|summary| {
        let summary = summary.trim();
        summary.starts_with("Agent \"") && summary.ends_with(AGENT_PAUSED)
    })
}

/// The jobs a `<task-notification>` (or several) says ended. Its head (up
/// to its `<summary>` or `<event>`, which quote the job's own output and
/// may hold anything) names the jobs (`<task-id>`, one or more) and, when
/// the job ended, how (`<status>`). With no status it is a Monitor's event,
/// which ends nothing, unless the event is the Monitor's expiry
/// (`[Monitor expired after …]`). A background Agent that only paused
/// ([`agent_paused`]) ends nothing either, whatever its status. The text
/// must open with the notification: a prompt that quotes one is no
/// notification.
pub(super) fn job_ends(text: &str) -> Vec<Normalized> {
    let mut ended = Vec::new();
    if !text.trim_start().starts_with(NOTIFICATION) {
        return ended;
    }
    for body in text.split(NOTIFICATION).skip(1) {
        let body = body.split("</task-notification>").next().unwrap_or(body);
        let cut = ["<summary>", "<event>"]
            .iter()
            .filter_map(|tag| body.find(tag))
            .min()
            .unwrap_or(body.len());
        let head = &body[..cut];
        let how = match element(head, "status") {
            Some(_) if agent_paused(body) => continue,
            Some(status) => JobEnd::from_status(status),
            None if element(body, "event")
                .is_some_and(|event| event.trim_start().starts_with("[Monitor expired")) =>
            {
                JobEnd::Expired
            }
            None => continue,
        };
        let key = notification_key(body);
        ended.extend(
            elements(head, "task-id")
                .filter_map(job_id)
                .map(|id| job_ended(id, how, &key)),
        );
    }
    ended
}

/// The text of the first `<name>…</name>` in `text`.
fn element<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    elements(text, name).next()
}

/// The text of every `<name>…</name>` in `text`, in order.
fn elements<'a>(text: &'a str, name: &str) -> impl Iterator<Item = &'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let mut rest = text;
    std::iter::from_fn(move || {
        let start = rest.find(&open)? + open.len();
        let length = rest[start..].find(&close)?;
        let found = &rest[start..start + length];
        rest = &rest[start + length + close.len()..];
        Some(found)
    })
}

/// The job one tool result (of the call `by`) started or stopped, if any.
///
/// The engine keeps a structured copy of a tool's result on the line
/// (`toolUseResult`), which only a tool writes: a background Bash names
/// its `backgroundTaskId` (also one moved to the background), a Monitor
/// its `taskId` with its `timeoutMs`, a background Agent its `agentId`
/// (`isAsync`, `status` `async_launched`; or a Skill forked to run in the
/// background, `status` `forked`, `background`), a `SendMessage` that resumed a
/// finished Agent its `resumedAgentId` (`success`), and a `TaskStop` that
/// succeeded the `task_id` it stopped ("Successfully stopped task: …"). A
/// failed stop stops nothing: the job's own notification ends it. A message
/// only queued for a running Agent starts nothing. The result's text (what
/// the model reads) is the fallback only for a line with no structured
/// copy, and only where it opens with the engine's own words: a command's
/// output that quotes them is no job.
fn tool_job(structured: Option<&Value>, text: &str, by: &str) -> Option<Normalized> {
    if let Some(result) = structured.filter(|result| result.is_object()) {
        let field = |name: &str| result.get(name).and_then(Value::as_str).and_then(job_id);
        let flag = |name: &str| result.get(name).and_then(Value::as_bool) == Some(true);
        if let Some(id) = field("backgroundTaskId") {
            return Some(job_started(id, BackgroundJobKind::Bash, by));
        }
        if result.get("timeoutMs").is_some()
            && let Some(id) = field("taskId")
        {
            return Some(job_started(id, BackgroundJobKind::Monitor, by));
        }
        let status = result.get("status").and_then(Value::as_str);
        if (flag("isAsync") && status == Some("async_launched")
            || flag("background") && status == Some("forked"))
            && let Some(id) = field("agentId")
        {
            return Some(job_started(id, BackgroundJobKind::Agent, by));
        }
        if flag("success")
            && let Some(id) = field("resumedAgentId")
        {
            return Some(job_started(id, BackgroundJobKind::Agent, by));
        }
        let stopped = result
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| message.starts_with("Successfully stopped task"));
        return stopped
            .then(|| field("task_id").or_else(|| field("shell_id")))
            .flatten()
            .map(|id| job_ended(id, JobEnd::Stopped, &format!("stopped:{by}")));
    }
    // A line without the structured copy: the engine's words, at the start
    // of the result (after the notes it may put first).
    let text = text
        .trim_start()
        .lines()
        .skip_while(|line| line.starts_with("Shell cwd was reset to "))
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(rest) = text
        .strip_prefix("Command running in background with ID: ")
        .or_else(|| text.strip_prefix("Command was moved to the background (ID: "))
    {
        return leading_id(rest).map(|id| job_started(id, BackgroundJobKind::Bash, by));
    }
    if let Some(rest) = text.strip_prefix("Monitor started (task ") {
        return leading_id(rest).map(|id| job_started(id, BackgroundJobKind::Monitor, by));
    }
    if text.starts_with("Async agent launched successfully") {
        return text
            .lines()
            .find_map(|line| line.strip_prefix("agentId: "))
            .and_then(leading_id)
            .map(|id| job_started(id, BackgroundJobKind::Agent, by));
    }
    if text.starts_with('{') {
        let parsed = serde_json::from_str::<Value>(&text).ok()?;
        return tool_job(Some(&parsed), "", by);
    }
    None
}

/// The jobs a user line's tool results started or stopped. The structured
/// copy (`toolUseResult`) belongs to the line's one result: a line with
/// several results is read from their texts.
pub(super) fn tool_jobs(value: &Value, blocks: &[Value]) -> Vec<Normalized> {
    let results: Vec<&Value> = blocks
        .iter()
        .filter(|block| block_type(block) == Some("tool_result"))
        .collect();
    let structured = (results.len() == 1)
        .then(|| value.get("toolUseResult"))
        .flatten();
    results
        .into_iter()
        .filter(|block| block.get("is_error").and_then(Value::as_bool) != Some(true))
        .filter_map(|block| {
            let by = block.get("tool_use_id").and_then(Value::as_str)?;
            let text = whole_text(block.get("content").unwrap_or(&Value::Null));
            tool_job(structured, &text, by)
        })
        .collect()
}
