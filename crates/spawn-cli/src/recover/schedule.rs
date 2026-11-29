//! The path and its schedule, pure functions of the facts and the time:
//! the backoffs, the revival keys, the way back and its bounds.

use serde_json::{Map, Value, json};

use super::config::Config;
use super::names::CauseExt;
use super::rows::Executed;
use super::{Cause, KEY_PREFIX, MODEL_CAP, Path, RESUME_ATTEMPTS, RESUME_CAP, YOUNG_MS};
use crate::disk;

/// When the next resume of a session is due, `failures` consecutive failed
/// resumes behind it (`last_failure_ms`: when the latest of them ended).
/// The first resume of a run is due at once; then the base doubles per
/// failure, at most [`RESUME_CAP`] times it (10, 20, 40, 80 … 640 s by
/// default).
pub(crate) fn resume_due(
    base_ms: i64,
    failures: u32,
    last_failure_ms: Option<i64>,
    now_ms: i64,
) -> i64 {
    if failures == 0 {
        return now_ms;
    }
    let exponent = failures.min(RESUME_CAP);
    let pause = base_ms
        .saturating_mul(1_i64 << exponent.min(20))
        .min(base_ms.saturating_mul(i64::from(RESUME_CAP)));
    match last_failure_ms {
        Some(failed) => failed.saturating_add(pause),
        None => now_ms,
    }
}

/// Whether a resume failed: its execution ended within [`YOUNG_MS`] of its
/// start before it made any progress (no tool call completed and no turn
/// ended after it started). A revival that made progress succeeded,
/// whatever ends it later.
pub(crate) fn resume_failed(ended_after_start_ms: Option<i64>, made_progress: bool) -> bool {
    ended_after_start_ms.is_some_and(|took| took < YOUNG_MS) && !made_progress
}

/// When the `j`-th failed turn in a row (`j` from 1) is retried: the base
/// doubling per failure up to [`MODEL_CAP`] times it, or `retry_at_ms` when
/// the text named a later time an account is available again.
pub(crate) fn model_due(base_ms: i64, j: u32, at_ms: i64, retry_at_ms: Option<i64>) -> i64 {
    let step = 1_u32 << (j.saturating_sub(1)).min(MODEL_CAP);
    let pause = base_ms.saturating_mul(i64::from(step.min(MODEL_CAP)));
    let due = at_ms.saturating_add(pause);
    retry_at_ms.map_or(due, |named| named.max(due))
}

/// How many resumes in a row the execution `current` stands at, each of an
/// execution that ended on a transient model error with no model answer in
/// between: from `current` back, every execution a revival started
/// ([`KEY_PREFIX`]) that made no progress, whose predecessor's latest
/// interruption was `model_unavailable`. A revived execution that made
/// progress, or one a person or the supervisor started, ends the run.
pub(crate) fn model_resumes(executions: &[Executed], current: &str) -> u32 {
    let Some(mut at) = executions
        .iter()
        .position(|execution| execution.id == current)
    else {
        return 0;
    };
    let mut resumes = 0_u32;
    while at > 0 {
        let execution = &executions[at];
        let before = &executions[at - 1];
        if !execution.key.starts_with(KEY_PREFIX)
            || execution.progress
            || before.last_cause != Some(Cause::ModelUnavailable)
        {
            break;
        }
        resumes = resumes.saturating_add(1);
        at -= 1;
    }
    resumes
}

/// Whether an open login wait may retry: only when the credentials file
/// still holds the modification time and size it had at the interruption
/// (a changed file is the clear, not a retry), and only every
/// [`Config::auth_retry`].
pub(crate) fn auth_retry_due(config: &Config, at_ms: i64, last_attempt_ms: Option<i64>) -> i64 {
    match last_attempt_ms {
        Some(tried) => tried.saturating_add(config.auth_retry),
        None => at_ms.saturating_add(config.auth_retry),
    }
}

/// The key of an interruption's revival: `recover-<execution>-<attempt>`.
/// The attempt names the interruption, so the key names this one and no
/// other, whatever an earlier loop recorded and whether or not it revived it.
pub(crate) fn key(execution: &str, attempt: u32) -> String {
    format!("{KEY_PREFIX}{execution}-{attempt}")
}

/// The way back from an end of `cause`, and what its record's evidence
/// gains: [`way`]'s, except that a cancelled task's Stop (`task_cancelled`,
/// [`Stop::cancelled_task`](super::facts::Stop::cancelled_task)) interrupts the turn and takes `resume` where
/// any other Stop is `final` (GitHub #76), under `way`'s bounds: with no
/// native session to resume, or after [`RESUME_ATTEMPTS`] failed resumes in
/// a row, it is a handoff, so a resume the Bridge refuses is not retried
/// without end. `final` left a resident dead for good when the notice's
/// resume did not follow, while the dispatcher went on assigning it work; a
/// `wait` would never clear, since a stop leaves nothing to observe.
pub(crate) fn stopped_path(
    cause: Cause,
    task_cancelled: bool,
    native_bound: bool,
    failed_resumes: u32,
) -> (Path, Map<String, Value>) {
    if cause == Cause::Stopped && task_cancelled {
        bounded(Path::Resume, native_bound, failed_resumes)
    } else {
        way(cause, native_bound, failed_resumes)
    }
}

/// The way back from `cause`, and what its record's evidence gains: a resume
/// path becomes a handoff after [`RESUME_ATTEMPTS`] failed resumes in a row,
/// or when there is no native session to resume. `final` is never revived.
pub(crate) fn way(
    cause: Cause,
    native_bound: bool,
    failed_resumes: u32,
) -> (Path, Map<String, Value>) {
    bounded(cause.path(), native_bound, failed_resumes)
}

/// `path`, made a handoff where a resume cannot work ([`way`]'s bounds), and
/// what the record's evidence gains then.
pub(super) fn bounded(
    path: Path,
    native_bound: bool,
    failed_resumes: u32,
) -> (Path, Map<String, Value>) {
    let mut evidence = Map::new();
    if path == Path::Resume && failed_resumes >= RESUME_ATTEMPTS {
        evidence.insert("resumes_failed".to_string(), json!(RESUME_ATTEMPTS));
        return (Path::Handoff, evidence);
    }
    if path == Path::Resume && !native_bound {
        evidence.insert("native".to_string(), json!("none"));
        return (Path::Handoff, evidence);
    }
    (path, evidence)
}

/// Effective execution-hold disk floor for a filesystem of `total_bytes`,
/// reusing [`disk::Thresholds::effective_for`] so thin hosts scale identically
/// to [`disk::Monitor`].
pub(crate) fn effective_floor_bytes(thresholds: disk::Thresholds, total_bytes: Option<u64>) -> u64 {
    thresholds.effective_for(total_bytes).floor
}

/// Whether a free-space reading clears a disk wait: at the effective floor or
/// above it ([`effective_floor_bytes`]).
pub(crate) fn disk_cleared(free: u64, floor: u64) -> bool {
    free >= floor
}

/// Whether a pass's failures count toward the loop's `MAX_FAILURES`: one
/// that failed only because the database could not be reached does not, so
/// an outage never ends the loop ([`crate::commands::loops`]).
pub(crate) fn counts_as_failure(errors: &[String]) -> bool {
    errors
        .iter()
        .any(|error| !spawn_core::port::is_unreachable(error))
}
