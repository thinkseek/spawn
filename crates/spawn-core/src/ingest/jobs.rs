//! Background jobs in a Claude Code transcript: the tool results that start

use serde_json::Value;

use super::normalized::{Normalized, block_type, keyed, whole_text};
use crate::event::{BackgroundJobKind, EventKind, JobEnd};

const NOTIFICATION: &str = "<task-notification>";

pub(super) const MAX_JOB_ID: usize = 64;

const AGENT_PAUSED: &str = "is waiting on its own background work";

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

fn leading_id(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(text.len());
    job_id(&text[..end])
}

fn job_started(id: &str, kind: BackgroundJobKind, by: &str) -> Normalized {
    keyed(
        EventKind::JobStarted {
            job_id: id.to_string(),
            kind,
        },
        format!("job:{id}:started:{by}"),
    )
}

fn job_ended(id: &str, how: JobEnd, what: &str) -> Normalized {
    keyed(
        EventKind::JobEnded {
            job_id: id.to_string(),
            how,
        },
        format!("job:{id}:{what}"),
    )
}

fn notification_key(body: &str) -> String {
    let digest = body.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("ended:{digest:016x}")
}

fn agent_paused(body: &str) -> bool {
    element(body, "summary").is_some_and(|summary| {
        let summary = summary.trim();
        summary.starts_with("Agent \"") && summary.ends_with(AGENT_PAUSED)
    })
}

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

fn element<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    elements(text, name).next()
}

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
