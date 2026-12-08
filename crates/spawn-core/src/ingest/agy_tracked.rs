//! The background jobs and subagents a cursor tracks as open, and the
//! ends that close them.

use super::agy_end::{agy_end_from_phrase, agy_exit_code_end};
use super::agy_ids::{agy_contains_id, agy_message_body, agy_task_id};
use super::normalized::{Normalized, keyed};
use crate::event::{EventKind, JobEnd};

pub(super) fn agy_tracked_ids_in(text: &str, cursor: &crate::driver::LineCursor) -> Vec<String> {
    cursor
        .open_jobs
        .iter()
        .chain(cursor.open_subagents.iter())
        .filter(|id| agy_contains_id(text, id))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(super) fn agy_close_tracked_id(
    native: &str,
    step: u64,
    id: &str,
    how: JobEnd,
    cursor: &mut crate::driver::LineCursor,
) -> Option<Normalized> {
    let closed = cursor.open_jobs.remove(id) || cursor.open_subagents.remove(id);
    closed.then(|| {
        cursor.closed_jobs.insert(id.to_string());
        keyed(
            EventKind::JobEnded {
                job_id: id.to_string(),
                how,
            },
            format!("{native}:{step}:job:{id}:ended"),
        )
    })
}

pub(super) fn agy_drain_all_open_work(
    native: &str,
    step: u64,
    how: JobEnd,
    cursor: &mut crate::driver::LineCursor,
) -> Vec<Normalized> {
    let mut all: std::collections::BTreeSet<String> = std::mem::take(&mut cursor.open_jobs);
    all.extend(std::mem::take(&mut cursor.open_subagents));
    cursor.closed_jobs.extend(all.iter().cloned());
    all.into_iter()
        .map(|id| {
            keyed(
                EventKind::JobEnded {
                    job_id: id.clone(),
                    how,
                },
                format!("{native}:{step}:job:{id}:ended"),
            )
        })
        .collect()
}

/// Detect explicit termination wording in `content`/`error` naming tracked IDs.
pub(super) fn agy_explicit_named_ends(
    content: &str,
    error: &str,
    status: Option<&str>,
    cursor: &crate::driver::LineCursor,
) -> Vec<(String, JobEnd)> {
    let haystack = if error.is_empty() {
        content.to_string()
    } else {
        format!("{content}\n{error}")
    };
    let candidate_ids = agy_tracked_ids_in(&haystack, cursor);
    if candidate_ids.is_empty() {
        return Vec::new();
    }
    let body_lower = agy_message_body(content).to_ascii_lowercase();
    let error_step = matches!(status, Some("ERROR" | "FAILED"));
    let hay_lower = haystack.to_ascii_lowercase();
    let mut results = Vec::new();
    for id in candidate_ids {
        let line_how = haystack
            .lines()
            .map(str::trim)
            .filter(|line| agy_contains_id(line, &id))
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                if lower.contains("still running") || lower.contains("cannot kill") {
                    return None;
                }
                if error_step
                    || lower.contains("task ")
                    || lower.contains("subagent")
                    || lower.contains("job")
                {
                    if lower.contains("not running") || lower.contains("no longer running") {
                        return Some(
                            agy_end_from_phrase(&lower)
                                .filter(|how| *how != JobEnd::Failed)
                                .unwrap_or(JobEnd::Stopped),
                        );
                    }
                    return agy_end_from_phrase(&lower);
                }
                None
            });
        if let Some(how) = line_how {
            results.push((id, how));
            continue;
        }
        if matches!(status, Some("DONE" | "COMPLETED"))
            && agy_task_id(content) == Some(id.as_str())
            && let Some(how) = agy_exit_code_end(content)
        {
            results.push((id, how));
            continue;
        }
        if body_lower.contains("tool execution was canceled")
            || body_lower.contains("tool execution was cancelled")
        {
            results.push((id, JobEnd::Stopped));
            continue;
        }
        if error_step
            && [
                "killed",
                "cancelled",
                "canceled",
                "stopped",
                "terminated",
                "not running",
                "no longer running",
                "timed out",
                "timeout",
                "expired",
                "aborted",
                "interrupted",
                "exited",
                "failed",
                "error",
            ]
            .iter()
            .any(|cue| hay_lower.contains(cue))
        {
            let how =
                if hay_lower.contains("not running") || hay_lower.contains("no longer running") {
                    agy_end_from_phrase(&hay_lower)
                        .filter(|how| *how != JobEnd::Failed)
                        .unwrap_or(JobEnd::Stopped)
                } else {
                    agy_end_from_phrase(&hay_lower).unwrap_or(JobEnd::Failed)
                };
            results.push((id, how));
        }
    }
    results
}
