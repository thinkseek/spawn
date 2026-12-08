//! How an agy job or subagent ended ([`JobEnd`]), read from the words of
//! its report, a system notice or a kill response.

use super::agy_ids::agy_message_body;
use crate::event::JobEnd;

/// Progress notice for a background command still running after `NotificationTimeoutSeconds`:
/// keeps the job open in `cursor.open_jobs`.
pub(super) fn agy_is_still_running_notice(text: &str) -> bool {
    agy_message_body(text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .is_some_and(|line| {
            let lower = line.to_ascii_lowercase();
            lower.starts_with("background command is still running")
                || lower.starts_with("command is still running")
                || lower.starts_with("task is still running")
        })
}

/// Whether a `SYSTEM_MESSAGE` from `sender` explicitly announces that
/// background task `sender` ended (`Task id "<sender>" finished with result:`,
/// `failed`, `was canceled`, `stopped`, `was killed`, `timed out`, etc.).
/// Used when `cursor.open_jobs` is cold after a restart so terminal
/// `JobEnded` events are not dropped while unrelated notices stay ignored.
pub(super) fn agy_is_explicit_task_end(text: &str, sender: &str) -> bool {
    let body = agy_message_body(text);
    let Some(first) = body.lines().map(str::trim).find(|line| {
        !line.is_empty() && !line.starts_with("Created At:") && !line.starts_with("Completed At:")
    }) else {
        return false;
    };
    let lower = first.to_ascii_lowercase();
    let prefix = format!("task id \"{}\" ", sender.to_ascii_lowercase());
    let Some(rest) = lower.strip_prefix(&prefix) else {
        return false;
    };
    if rest.contains("still running") {
        return false;
    }
    rest.starts_with("finished with result")
        || rest.starts_with("exited with code ")
        || agy_end_from_phrase(rest).is_some()
}

/// System-wide stop/force-cancellation notice closing all open tasks and subagents.
pub(super) fn agy_stops_all_work(text: &str) -> Option<JobEnd> {
    let lower = agy_message_body(text).to_ascii_lowercase();
    let global_stop = lower.contains("all your subagents and background tasks have been stopped")
        || lower.contains("all background tasks and subagents have been stopped")
        || lower.contains("all background tasks have been cancelled")
        || lower.contains("all background tasks have been canceled")
        || lower.contains("all background tasks have been killed");
    if !global_stop {
        return None;
    }
    if lower.contains("force cancellation") || lower.contains("killed") {
        Some(JobEnd::Killed)
    } else {
        Some(JobEnd::Stopped)
    }
}

/// Map lowercased termination/status wording to [`JobEnd`].
pub(super) fn agy_end_from_phrase(lower: &str) -> Option<JobEnd> {
    if [
        "was killed",
        "killed",
        "force cancellation",
        "sigkill",
        "terminated by signal",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
    {
        return Some(JobEnd::Killed);
    }
    if [
        "tool execution was canceled",
        "tool execution was cancelled",
        "was canceled",
        "was cancelled",
        "cancelled",
        "canceled",
        "was stopped",
        "stopped",
        "aborted",
        "interrupted",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
    {
        return Some(JobEnd::Stopped);
    }
    if ["timed out", "timed_out", "timeout", "expired"]
        .iter()
        .any(|pat| lower.contains(pat))
    {
        return Some(JobEnd::Expired);
    }
    if ["failed", "encountered error", "error:"]
        .iter()
        .any(|pat| lower.contains(pat))
    {
        return Some(JobEnd::Failed);
    }
    if ["completed", "succeeded"]
        .iter()
        .any(|pat| lower.contains(pat))
    {
        return Some(JobEnd::Completed);
    }
    None
}

pub(super) fn agy_exit_code_end(text: &str) -> Option<JobEnd> {
    let at = text.find("Command exited with code ")?;
    let code: String = text[at + "Command exited with code ".len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    Some(match code.parse::<i64>() {
        Ok(0) => JobEnd::Completed,
        Ok(_) => JobEnd::Failed,
        Err(_) => JobEnd::Ended,
    })
}

/// How a job's report says it finished: explicit cancel/kill/timeout/fail
/// framing on the header line, `Command exited with code N`, or the leading
/// result lines. Checking `Command exited with code ` before scanning body
/// lines keeps a passing test whose stdout says `cancelled` as `Completed`.
pub(super) fn agy_job_end(text: &str) -> JobEnd {
    let body = agy_message_body(text);
    let mut non_empty = body.lines().map(str::trim).filter(|line| {
        !line.is_empty() && !line.starts_with("Created At:") && !line.starts_with("Completed At:")
    });
    if let Some(first) = non_empty.next() {
        let first_lower = first.to_ascii_lowercase();
        if !first_lower.contains("finished with result")
            && let Some(how) = agy_end_from_phrase(&first_lower)
        {
            return how;
        }
    }
    if let Some(how) = agy_exit_code_end(body) {
        return how;
    }
    for line in body
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("Created At:")
                && !line.starts_with("Completed At:")
        })
        .take(3)
    {
        let lower = line.to_ascii_lowercase();
        if line
            == body
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
            && lower.contains("finished with result")
        {
            continue;
        }
        if let Some(how) = agy_end_from_phrase(&lower) {
            return how;
        }
    }
    JobEnd::Ended
}

/// How a subagent `SYSTEM_MESSAGE` ended: only explicit status/notice framing
/// maps to `Killed`/`Stopped`/`Expired`/`Failed`; normal subagent prose
/// defaults to `Completed`.
pub(super) fn agy_subagent_end(text: &str) -> JobEnd {
    let body = agy_message_body(text);
    let Some(first) = body.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return JobEnd::Completed;
    };
    let lower = first.to_ascii_lowercase();
    let explicit = matches!(
        lower.as_str(),
        "killed"
            | "stopped"
            | "cancelled"
            | "canceled"
            | "failed"
            | "expired"
            | "timed out"
            | "timeout"
    ) || [
        "subagent ",
        "task id ",
        "[notice]",
        "error:",
        "encountered error",
        "tool execution was cancel",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix));
    if explicit {
        agy_end_from_phrase(&lower).unwrap_or(JobEnd::Completed)
    } else {
        JobEnd::Completed
    }
}

/// Whether a `GENERIC` kill response body actually reports failure despite `status: "DONE"`.
pub(super) fn agy_generic_body_indicates_failure(content: &str) -> bool {
    let body_lines: Vec<String> = content
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("Created At:")
                && !line.starts_with("Completed At:")
        })
        .map(str::to_ascii_lowercase)
        .collect();
    if body_lines.iter().any(|line| {
        [
            "encountered error",
            "error:",
            "error invalid tool call",
            "cannot kill",
            "could not kill",
            "unable to kill",
            "failed to ",
            "not found",
            "no such ",
            "permission denied",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
    }) {
        return true;
    }
    let joined = body_lines.join("\n");
    [
        "cannot kill task",
        "task is not running",
        "belongs to a different conversation",
        "failed to kill",
        "failed to cancel",
        "failed to stop",
    ]
    .iter()
    .any(|phrase| joined.contains(phrase))
}
