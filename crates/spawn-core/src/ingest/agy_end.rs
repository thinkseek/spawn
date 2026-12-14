//! How an agy job or subagent ended ([`JobEnd`]), read from the words of

use super::agy_ids::agy_message_body;
use crate::event::JobEnd;

fn body_lines(body: &str) -> impl Iterator<Item = &str> {
    body.lines().map(str::trim).filter(|line| {
        !line.is_empty() && !line.starts_with("Created At:") && !line.starts_with("Completed At:")
    })
}

pub(super) fn agy_is_still_running_notice(text: &str) -> bool {
    agy_message_body(text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .is_some_and(|line| {
            let lower = line.to_ascii_lowercase();
            [
                "background command is still running",
                "command is still running",
                "task is still running",
            ]
            .iter()
            .any(|p| lower.starts_with(p))
        })
}

pub(super) fn agy_is_explicit_task_end(text: &str, sender: &str) -> bool {
    let Some(first) = body_lines(agy_message_body(text)).next() else {
        return false;
    };
    let lower = first.to_ascii_lowercase();
    let prefix = format!("task id \"{}\" ", sender.to_ascii_lowercase());
    let Some(rest) = lower.strip_prefix(&prefix) else {
        return false;
    };
    !rest.contains("still running")
        && (rest.starts_with("finished with result")
            || rest.starts_with("exited with code ")
            || agy_end_from_phrase(rest).is_some())
}

pub(super) fn agy_stops_all_work(text: &str) -> Option<JobEnd> {
    let lower = agy_message_body(text).to_ascii_lowercase();
    let global_stop = [
        "all your subagents and background tasks have been stopped",
        "all background tasks and subagents have been stopped",
        "all background tasks have been cancelled",
        "all background tasks have been canceled",
        "all background tasks have been killed",
    ]
    .iter()
    .any(|p| lower.contains(p));
    global_stop.then(|| {
        if lower.contains("force cancellation") || lower.contains("killed") {
            JobEnd::Killed
        } else {
            JobEnd::Stopped
        }
    })
}

pub(super) fn agy_end_from_phrase(lower: &str) -> Option<JobEnd> {
    const RULES: &[(JobEnd, &[&str])] = &[
        (
            JobEnd::Killed,
            &[
                "killed",
                "force cancellation",
                "sigkill",
                "terminated by signal",
            ],
        ),
        (
            JobEnd::Stopped,
            &["cancelled", "canceled", "stopped", "aborted", "interrupted"],
        ),
        (
            JobEnd::Expired,
            &["timed out", "timed_out", "timeout", "expired"],
        ),
        (JobEnd::Failed, &["failed", "encountered error", "error:"]),
        (JobEnd::Completed, &["completed", "succeeded"]),
    ];
    RULES
        .iter()
        .find_map(|&(end, pats)| pats.iter().any(|p| lower.contains(p)).then_some(end))
}

pub(super) fn agy_exit_code_end(text: &str) -> Option<JobEnd> {
    let marker = "Command exited with code ";
    let at = text.find(marker)?;
    let code: String = text[at + marker.len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    Some(match code.parse::<i64>() {
        Ok(0) => JobEnd::Completed,
        Ok(_) => JobEnd::Failed,
        Err(_) => JobEnd::Ended,
    })
}

pub(super) fn agy_job_end(text: &str) -> JobEnd {
    let body = agy_message_body(text);
    let mut lines = body_lines(body);
    if let Some(first) = lines.next() {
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
    let first_raw = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    for line in body_lines(body).take(3) {
        let lower = line.to_ascii_lowercase();
        if line == first_raw && lower.contains("finished with result") {
            continue;
        }
        if let Some(how) = agy_end_from_phrase(&lower) {
            return how;
        }
    }
    JobEnd::Ended
}

pub(super) fn agy_subagent_end(text: &str) -> JobEnd {
    let Some(first) = agy_message_body(text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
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

pub(super) fn agy_generic_body_indicates_failure(content: &str) -> bool {
    let lines: Vec<String> = body_lines(content).map(str::to_ascii_lowercase).collect();
    if lines.iter().any(|line| {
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
    let joined = lines.join("\n");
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
