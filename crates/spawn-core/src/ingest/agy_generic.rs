//! An agy `GENERIC` step: a call's result, a cancel's resolution, and the
//! background work it starts or ends.

use serde_json::Value;

use super::agy_end::{agy_exit_code_end, agy_generic_body_indicates_failure};
use super::agy_ids::{agy_subagent, agy_task_id};
use super::agy_pending::agy_completed;
use super::agy_tracked::{agy_close_tracked_id, agy_explicit_named_ends, agy_tracked_ids_in};
use super::normalized::{Normalized, keyed, output_preview_str};
use crate::event::{BackgroundJobKind, EventKind, JobEnd};

/// An agy `GENERIC` step ([`agy_line`](super::agy::agy_line)): the result of the oldest call
/// waiting for one, cancel/kill resolution, newly started background work,
/// and terminal closures naming tracked jobs or subagents.
pub(super) fn agy_generic(
    value: &Value,
    step: u64,
    cursor: &mut crate::driver::LineCursor,
) -> Vec<Normalized> {
    let native = cursor.native.clone();
    let key = |rest: &str| format!("{native}:{step}:{rest}");
    let status = value.get("status").and_then(Value::as_str);
    let error = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let content = value
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut events = Vec::new();
    let mut cancel_intent = None;
    if !cursor.pending_tools.is_empty() {
        let (made, index) = cursor.pending_tools.remove(0);
        let output_preview = output_preview_str(content).or_else(|| output_preview_str(error));
        events.push(agy_completed(&native, made, index, output_preview));
        cancel_intent = cursor.pending_cancels.remove(&(made, index));
    }
    if let Some(intent) = cancel_intent {
        let succeeded = matches!(status, Some("DONE" | "COMPLETED"))
            && error.trim().is_empty()
            && !agy_generic_body_indicates_failure(content);
        if succeeded {
            match intent {
                crate::driver::PendingCancel::Task { job_id, how } => {
                    if let Some(ev) = agy_close_tracked_id(&native, step, &job_id, how, cursor) {
                        events.push(ev);
                    }
                }
                crate::driver::PendingCancel::Subagents { ids, how } => {
                    for id in ids {
                        if let Some(ev) = agy_close_tracked_id(&native, step, &id, how, cursor) {
                            events.push(ev);
                        }
                    }
                }
                crate::driver::PendingCancel::AllSubagents { how } => {
                    let all = std::mem::take(&mut cursor.open_subagents);
                    cursor.closed_jobs.extend(all.iter().cloned());
                    for id in all {
                        events.push(keyed(
                            EventKind::JobEnded {
                                job_id: id.clone(),
                                how,
                            },
                            format!("{native}:{step}:job:{id}:ended"),
                        ));
                    }
                }
            }
        }
        return events;
    }
    if status == Some("RUNNING")
        && let Some(id) = agy_task_id(content)
        && cursor.open_jobs.insert(id.to_string())
    {
        cursor.closed_jobs.remove(id);
        events.push(keyed(
            EventKind::JobStarted {
                job_id: id.to_string(),
                kind: BackgroundJobKind::Bash,
            },
            key(&format!("job:{id}:started")),
        ));
    }
    if !matches!(
        status,
        Some("ERROR" | "FAILED" | "INVALID" | "CANCELLED" | "CANCELED" | "KILLED" | "STOPPED")
    ) && error.trim().is_empty()
        && let Some(id) = agy_subagent(content)
        && cursor.open_subagents.insert(id.clone())
    {
        cursor.closed_jobs.remove(&id);
        events.push(keyed(
            EventKind::JobStarted {
                job_id: id.clone(),
                kind: BackgroundJobKind::Agent,
            },
            key(&format!("job:{id}:started")),
        ));
    }
    if cursor.work_open() {
        agy_generic_close_tracked(content, error, status, &native, step, cursor, &mut events);
    }
    events
}

fn agy_generic_close_tracked(
    content: &str,
    error: &str,
    status: Option<&str>,
    native: &str,
    step: u64,
    cursor: &mut crate::driver::LineCursor,
    events: &mut Vec<Normalized>,
) {
    if matches!(
        status,
        Some("CANCELLED" | "CANCELED" | "STOPPED" | "KILLED")
    ) {
        let how = if status == Some("KILLED") {
            JobEnd::Killed
        } else {
            JobEnd::Stopped
        };
        let haystack = if error.is_empty() {
            content.to_string()
        } else {
            format!("{content}\n{error}")
        };
        for id in agy_tracked_ids_in(&haystack, cursor) {
            if let Some(ev) = agy_close_tracked_id(native, step, &id, how, cursor) {
                events.push(ev);
            }
        }
        return;
    }
    if !matches!(status, Some("ERROR" | "FAILED" | "DONE" | "COMPLETED")) {
        return;
    }
    if let Some(reported) = content.lines().map(str::trim).find_map(|line| {
        line.to_ascii_lowercase()
            .strip_prefix("status:")
            .map(|rest| rest.trim().to_string())
    }) {
        if matches!(
            reported.as_str(),
            "running" | "pending" | "queued" | "active" | "working"
        ) {
            return;
        }
        let how = match reported.as_str() {
            "killed" => Some(JobEnd::Killed),
            "cancelled" | "canceled" | "stopped" => Some(JobEnd::Stopped),
            "expired" | "timed_out" | "timed out" | "timeout" => Some(JobEnd::Expired),
            "failed" | "error" => Some(JobEnd::Failed),
            "done" | "completed" => Some(agy_exit_code_end(content).unwrap_or(JobEnd::Completed)),
            _ => None,
        };
        if let Some(how) = how {
            for id in agy_tracked_ids_in(content, cursor) {
                if let Some(ev) = agy_close_tracked_id(native, step, &id, how, cursor) {
                    events.push(ev);
                }
            }
        }
        return;
    }
    let content_lower = content.to_ascii_lowercase();
    if matches!(status, Some("DONE" | "COMPLETED"))
        && error.trim().is_empty()
        && (content_lower.contains("currently running")
            || content_lower.contains("active subagent"))
    {
        return;
    }
    for (id, how) in agy_explicit_named_ends(content, error, status, cursor) {
        if let Some(ev) = agy_close_tracked_id(native, step, &id, how, cursor) {
            events.push(ev);
        }
    }
}
