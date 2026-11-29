//! The ids an agy transcript names: a backgrounded command's task, a
//! subagent, a system message's sender, and how a message body is found.

use super::jobs::MAX_JOB_ID;

/// What one agy transcript line opens a job with: the `task id:` a
/// backgrounded command's step names (`<conversation>/task-<n>`).
pub(super) fn agy_task_id(text: &str) -> Option<&str> {
    let at = text.find("task id: ")? + "task id: ".len();
    let id = text[at..].split_whitespace().next()?;
    agy_job_id(id).filter(|id| {
        id.rsplit_once("/task-").is_some_and(|(_, number)| {
            !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

/// An agy job or subagent id: letters, digits, `-`, `_` and `/`, at most
/// [`MAX_JOB_ID`] + 64 characters (a conversation id and a task number).
pub(super) fn agy_job_id(id: &str) -> Option<&str> {
    (!id.is_empty()
        && id.len() <= MAX_JOB_ID + 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/')))
    .then_some(id)
}

/// The message body inside a `SYSTEM_MESSAGE` (`content=…` after `sender=…`,
/// stripping outer `<SYSTEM_MESSAGE>` tags when present).
pub(super) fn agy_message_body(text: &str) -> &str {
    let mut body = text.trim();
    if let Some(rest) = body.strip_prefix("<SYSTEM_MESSAGE>") {
        body = rest
            .strip_suffix("</SYSTEM_MESSAGE>")
            .unwrap_or(rest)
            .trim();
    }
    if let Some(at) = body.find("content=") {
        let head = &body[..at];
        if head.contains("sender=") || head.trim_start().starts_with("[Message]") {
            return body[at + "content=".len()..].trim();
        }
    }
    body
}

fn is_agy_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/')
}

/// Whether `text` contains `id` on identifier token boundaries (so `task-2`
/// never matches `task-20`).
pub(super) fn agy_contains_id(text: &str, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = text[start..].find(id) {
        let idx = start + rel;
        let before_ok = text[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !is_agy_id_char(c));
        let after = idx + id.len();
        let after_ok = text[after..]
            .chars()
            .next()
            .is_none_or(|c| !is_agy_id_char(c));
        if before_ok && after_ok {
            return true;
        }
        let step = text[idx..].chars().next().map_or(1, char::len_utf8);
        start = idx + step;
    }
    false
}

/// The sender a `SYSTEM_MESSAGE` names (`sender=<id>`): a job or a subagent
/// that reported back. A system message with none (a reminder of the
/// engine's own) ends nothing.
pub(super) fn agy_sender(text: &str) -> Option<&str> {
    let at = text.find("sender=")? + "sender=".len();
    agy_job_id(text[at..].split_whitespace().next()?)
}

/// The subagent a step created: `Created the following subagent:` and the
/// JSON after it, whose `conversationId` names it.
pub(super) fn agy_subagent(text: &str) -> Option<String> {
    let at = text.find("Created the following subagent:")?;
    let rest = &text[at..];
    let key = rest.find("\"conversationId\"")? + "\"conversationId\"".len();
    let rest = rest[key..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let id = &rest[..rest.find('"')?];
    agy_job_id(id).map(str::to_string)
}
