//! An agy `GENERIC` step: a call's result, a cancel's resolution, and the

use serde_json::Value;

use super::agy_end::{agy_exit_code_end, agy_generic_body_indicates_failure};
use super::agy_ids::{agy_subagent, agy_task_id};
use super::agy_pending::agy_completed;
use super::agy_tracked::{agy_close_tracked_id, agy_explicit_named_ends, agy_tracked_ids_in};
use super::normalized::{Normalized, keyed, output_preview_str};
use crate::event::{BackgroundJobKind, EventKind, JobEnd};

fn close_tracked(
    native: &str,
    step: u64,
    ids: impl IntoIterator<Item = (String, JobEnd)>,
    cursor: &mut crate::driver::LineCursor,
    events: &mut Vec<Normalized>,
) {
    events.extend(
        ids.into_iter()
            .filter_map(|(id, how)| agy_close_tracked_id(native, step, &id, how, cursor)),
    );
}

fn push_started(
    events: &mut Vec<Normalized>,
    native: &str,
    step: u64,
    id: String,
    kind: BackgroundJobKind,
    closed: &mut std::collections::BTreeSet<String>,
) {
    closed.remove(&id);
    let key = format!("{native}:{step}:job:{id}:started");
    events.push(keyed(EventKind::JobStarted { job_id: id, kind }, key));
}

pub(super) fn agy_generic(
    value: &Value,
    step: u64,
    cursor: &mut crate::driver::LineCursor,
) -> Vec<Normalized> {
    let native = cursor.native.clone();
    let str_field = |k: &str| value.get(k).and_then(Value::as_str);
    let status = str_field("status");
    let (error, content) = (
        str_field("error").unwrap_or_default(),
        str_field("content").unwrap_or_default(),
    );
    let mut events = Vec::new();
    let cancel_intent = (!cursor.pending_tools.is_empty())
        .then(|| {
            let (made, index) = cursor.pending_tools.remove(0);
            let preview = output_preview_str(content).or_else(|| output_preview_str(error));
            events.push(agy_completed(&native, made, index, preview));
            cursor.pending_cancels.remove(&(made, index))
        })
        .flatten();
    if let Some(intent) = cancel_intent {
        if matches!(status, Some("DONE" | "COMPLETED"))
            && error.trim().is_empty()
            && !agy_generic_body_indicates_failure(content)
        {
            match intent {
                crate::driver::PendingCancel::Task { job_id, how } => {
                    close_tracked(&native, step, [(job_id, how)], cursor, &mut events);
                }
                crate::driver::PendingCancel::Subagents { ids, how } => {
                    close_tracked(
                        &native,
                        step,
                        ids.into_iter().map(|i| (i, how)),
                        cursor,
                        &mut events,
                    );
                }
                crate::driver::PendingCancel::AllSubagents { how } => {
                    let all = std::mem::take(&mut cursor.open_subagents);
                    cursor.closed_jobs.extend(all.iter().cloned());
                    events.extend(all.into_iter().map(|id| {
                        let key = format!("{native}:{step}:job:{id}:ended");
                        keyed(EventKind::JobEnded { job_id: id, how }, key)
                    }));
                }
            }
        }
        return events;
    }
    if status == Some("RUNNING")
        && let Some(id) = agy_task_id(content)
        && cursor.open_jobs.insert(id.to_string())
    {
        push_started(
            &mut events,
            &native,
            step,
            id.to_string(),
            BackgroundJobKind::Bash,
            &mut cursor.closed_jobs,
        );
    }
    if !matches!(
        status,
        Some("ERROR" | "FAILED" | "INVALID" | "CANCELLED" | "CANCELED" | "KILLED" | "STOPPED")
    ) && error.trim().is_empty()
        && let Some(id) = agy_subagent(content)
        && cursor.open_subagents.insert(id.clone())
    {
        push_started(
            &mut events,
            &native,
            step,
            id,
            BackgroundJobKind::Agent,
            &mut cursor.closed_jobs,
        );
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
        let ids = agy_tracked_ids_in(&haystack, cursor)
            .into_iter()
            .map(|id| (id, how));
        return close_tracked(native, step, ids, cursor, events);
    }
    if !matches!(status, Some("ERROR" | "FAILED" | "DONE" | "COMPLETED")) {
        return;
    }
    if let Some(reported) = content.lines().map(str::trim).find_map(|line| {
        line.to_ascii_lowercase()
            .strip_prefix("status:")
            .map(|rest| rest.trim().to_string())
    }) {
        let how = match reported.as_str() {
            "killed" => Some(JobEnd::Killed),
            "cancelled" | "canceled" | "stopped" => Some(JobEnd::Stopped),
            "expired" | "timed_out" | "timed out" | "timeout" => Some(JobEnd::Expired),
            "failed" | "error" => Some(JobEnd::Failed),
            "done" | "completed" => Some(agy_exit_code_end(content).unwrap_or(JobEnd::Completed)),
            _ => None,
        };
        if let Some(how) = how {
            let ids = agy_tracked_ids_in(content, cursor)
                .into_iter()
                .map(|id| (id, how));
            close_tracked(native, step, ids, cursor, events);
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
    let ends = agy_explicit_named_ends(content, error, status, cursor);
    close_tracked(native, step, ends, cursor, events);
}
