//! Automatic re-dispatch of unattended remote `revise` tasks.
//!
//! A remote task sent back by its judging (a conflict, a failed check) is
//! normally re-delivered only when an operator runs `spawn task remote`
//! again. On a host running many concurrent Seed benchmarks, unattended
//! remote revisions must make progress on their own: every integrator pass
//! reads the tasks that are `revise` with a completed, unattended agent job
//! and no open return lock ([`PostgresStore::remote_agent_revisions_waiting`])
//! and re-dispatches them through the same [`crate::agent_jobs::dispatch`]
//! path a CLI call uses, preserving the prior engine, model and timeout.
//!
//! The per-`(task, revisions)` state here bounds the retries:
//!
//! - `SPAWN_REMOTE_AGENT_AUTO_REDISPATCH` set (case-insensitive) to
//!   `0`, `false`, `off` or `no` switches the whole mechanism off; it is on
//!   by default, but only while a remote results spool is configured
//!   ([`crate::integrate::AgentResults::configured`]) — without one there is
//!   nowhere for the returns to be collected.
//! - `SPAWN_REMOTE_AGENT_MAX_REVISIONS` (default
//!   [`MAX_AUTO_REMOTE_REVISIONS`]) caps how many revision rounds are
//!   auto-dispatched; a task past the cap is logged once per key and left
//!   for a person.
//! - A dispatch error (the ledger, the mirror, the merge push) is logged
//!   and retried with a 30 s / 60 s / 120 s capped backoff per key; it
//!   never crashes or blocks the pass. A successful dispatch clears the
//!   key's backoff; a new revision number is a new key.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use spawn_postgres::{PostgresStore, RemoteAgentRevision};

use crate::agent_jobs::{self, Remote};
use crate::integrate::AgentResults;

/// Default cap on a task's revision rounds the automatic re-dispatch
/// drives (the initial delivery is not a revision). Past it the task waits
/// for an operator.
pub(crate) const MAX_AUTO_REMOTE_REVISIONS: i32 = 6;

/// Kill-switch environment variable: a falsy value disables automatic
/// re-dispatch.
const KILL_SWITCH_ENV: &str = "SPAWN_REMOTE_AGENT_AUTO_REDISPATCH";

/// Cap environment variable for [`MAX_AUTO_REMOTE_REVISIONS`].
const MAX_REVISIONS_ENV: &str = "SPAWN_REMOTE_AGENT_MAX_REVISIONS";

/// The state key: a task and the revision round it is waiting in.
type RedispatchKey = (i64, i32);

/// Per-key retry bookkeeping kept on the long-lived [`crate::integrate::Integrator`].
#[derive(Debug, Default)]
pub(crate) struct RedispatchState {
    /// Consecutive failed dispatch attempts and the earliest next retry.
    retries: HashMap<RedispatchKey, Retry>,
    /// Keys already reported as past the cap, so the log line fires once.
    exhausted_logged: HashSet<RedispatchKey>,
}

#[derive(Debug, Clone)]
struct Retry {
    failures: u32,
    next_retry: Instant,
}

impl RedispatchState {
    /// Whether `key` may be attempted at `now`: never attempted yet, or its
    /// backoff has elapsed.
    fn is_due(&self, key: RedispatchKey, now: Instant) -> bool {
        match self.retries.get(&key) {
            None => true,
            Some(retry) => retry.next_retry <= now,
        }
    }

    /// Record one failed attempt; returns the new consecutive failure count.
    fn record_failure(&mut self, key: RedispatchKey, now: Instant) -> u32 {
        let failures = self.retries.get(&key).map_or(0, |retry| retry.failures) + 1;
        self.retries.insert(
            key,
            Retry {
                failures,
                next_retry: now + backoff_delay(failures),
            },
        );
        failures
    }

    /// A dispatch was accepted: the key's backoff is cleared.
    fn record_success(&mut self, key: RedispatchKey) {
        self.retries.remove(&key);
    }

    /// Mark `key` as cap-exhausted; `true` only on the first mark, so the
    /// caller logs the skip once per key.
    fn mark_exhausted(&mut self, key: RedispatchKey) -> bool {
        self.exhausted_logged.insert(key)
    }
}

/// The backoff after `failure_count` consecutive failed dispatches
/// (1-based): 30 s, 60 s, then a 120 s cap. A zero count (a first due
/// check) uses the first delay.
fn backoff_delay(failure_count: u32) -> Duration {
    match failure_count {
        0 | 1 => Duration::from_secs(30),
        2 => Duration::from_mins(1),
        _ => Duration::from_mins(2),
    }
}

/// Whether the kill switch is enabled given the environment lookup: absent
/// means enabled; a trimmed, case-insensitive `0`/`false`/`off`/`no`
/// disables; every other value enables.
fn auto_redispatch_enabled(lookup: &impl Fn(&str) -> Option<String>) -> bool {
    match lookup(KILL_SWITCH_ENV) {
        None => true,
        Some(value) => !is_falsy(&value),
    }
}

/// The revision cap from the environment, falling back to
/// [`MAX_AUTO_REMOTE_REVISIONS`] for an unset, unparseable or negative
/// value. Zero is a valid cap (every revision is past it).
fn max_revisions(lookup: &impl Fn(&str) -> Option<String>) -> i32 {
    parse_max_revisions(lookup(MAX_REVISIONS_ENV).as_deref())
}

fn parse_max_revisions(raw: Option<&str>) -> i32 {
    raw.and_then(|value| value.trim().parse::<i32>().ok())
        .filter(|value| *value >= 0)
        .unwrap_or(MAX_AUTO_REMOTE_REVISIONS)
}

fn is_falsy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// The pure-ish core of one redispatch pass over the waiting rows: applies
/// the kill switch and cap, the per-key backoff and the state transitions,
/// and returns the log lines the caller prints. `dispatch_one` performs the
/// actual delivery and returns its error (already formatted) on failure.
pub(crate) fn redispatch_revisions<F>(
    rows: &[RemoteAgentRevision],
    enabled: bool,
    max_revisions: i32,
    now: Instant,
    state: &mut RedispatchState,
    mut dispatch_one: F,
) -> Vec<String>
where
    F: FnMut(&RemoteAgentRevision) -> Result<(), String>,
{
    let mut lines = Vec::new();
    if !enabled {
        return lines;
    }
    for row in rows {
        let key = (row.task_id, row.revisions);
        if row.revisions > max_revisions {
            if state.mark_exhausted(key) {
                lines.push(format!(
                    "remote-redispatch: task {} is at revision {} beyond the automatic cap \
                     {max_revisions}; leaving it for a person (set {MAX_REVISIONS_ENV} to \
                     raise the cap)",
                    row.task_id, row.revisions
                ));
            }
            continue;
        }
        if !state.is_due(key, now) {
            continue;
        }
        match dispatch_one(row) {
            Ok(()) => state.record_success(key),
            Err(error) => {
                let failures = state.record_failure(key, now);
                let delay = backoff_delay(failures);
                lines.push(format!(
                    "remote-redispatch: task {} revision {} dispatch failed (consecutive \
                     failure {failures}); next try after {}s: {error}",
                    row.task_id,
                    row.revisions,
                    delay.as_secs()
                ));
            }
        }
    }
    lines
}

/// Read the waiting revise rows from `store` and run one automatic
/// re-dispatch pass, logging every skip and failure. Never returns an
/// error: the integrator pass must continue regardless of this mechanism.
pub(crate) fn redispatch_revisions_from_env(
    store: &PostgresStore,
    root: &Path,
    state: &mut RedispatchState,
) {
    // The dispatch publishes a baseline bundle through the configured
    // remote spool and the collection reads returns from it; with no spool
    // configured there is no remote delivery path to drive.
    let configured = match AgentResults::configured(root, &crate::config::env_value) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(error) => {
            eprintln!("remote-redispatch: the remote results spool is misconfigured: {error}");
            return;
        }
    };
    if !configured {
        return;
    }
    let rows = match store.remote_agent_revisions_waiting() {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("remote-redispatch: read waiting revisions: {error}");
            return;
        }
    };
    let enabled = auto_redispatch_enabled(&crate::config::env_value);
    let cap = max_revisions(&crate::config::env_value);
    let now = Instant::now();
    let lines = redispatch_revisions(&rows, enabled, cap, now, state, |row| {
        // Preserve the prior job's engine/model/timeout; the query already
        // read them from the completed job's spec. The re-dispatch is
        // unattended (`attended_on: None`), as the waiting query selects
        // only unattended jobs.
        let remote = Remote {
            task: row.task_id,
            engine: row
                .engine
                .clone()
                .unwrap_or_else(|| agent_jobs::DEFAULT_ENGINE.to_string()),
            model: row.model.clone(),
            attended_on: None,
            timeout_s: row
                .timeout_s
                .unwrap_or(agent_jobs::DEFAULT_TIMEOUT.as_secs()),
        };
        agent_jobs::dispatch(
            store,
            root,
            &remote,
            &crate::config::env_value,
            agent_jobs::DispatchMode::Auto,
        )
        .map(|_| ())
    });
    for line in lines {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(task_id: i64, revisions: i32) -> RemoteAgentRevision {
        RemoteAgentRevision {
            task_id,
            mission_id: 3,
            revisions,
            updated_at_ms: 1_700_000_000_000 + task_id,
            engine: Some("claude".to_string()),
            model: Some("claude-sonnet".to_string()),
            timeout_s: Some(14_400),
        }
    }

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'static {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |name: &str| {
            owned
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn backoff_sequence_is_30_60_then_120_cap() {
        assert_eq!(backoff_delay(0), Duration::from_secs(30));
        assert_eq!(backoff_delay(1), Duration::from_secs(30));
        assert_eq!(backoff_delay(2), Duration::from_mins(1));
        assert_eq!(backoff_delay(3), Duration::from_mins(2));
        assert_eq!(backoff_delay(99), Duration::from_mins(2));
    }

    #[test]
    fn kill_switch_parses_the_falsy_words_case_insensitively() {
        let enabled = |raw: Option<&str>| {
            let pairs = raw
                .map(|value| vec![(KILL_SWITCH_ENV, value)])
                .unwrap_or_default();
            auto_redispatch_enabled(&lookup_from(&pairs))
        };
        assert!(enabled(None), "absent means enabled");
        for falsy in ["0", "false", "FALSE", "Off", "no", "  false  "] {
            assert!(!enabled(Some(falsy)), "{falsy} must disable");
        }
        for truthy in ["1", "true", "yes", "on", "enabled", ""] {
            assert!(enabled(Some(truthy)), "{truthy:?} must stay enabled");
        }
    }

    #[test]
    fn max_revisions_parses_and_falls_back() {
        let cap = |raw: Option<&str>| {
            let pairs = raw
                .map(|value| vec![(MAX_REVISIONS_ENV, value)])
                .unwrap_or_default();
            max_revisions(&lookup_from(&pairs))
        };
        assert_eq!(cap(None), MAX_AUTO_REMOTE_REVISIONS);
        assert_eq!(cap(Some("3")), 3);
        assert_eq!(cap(Some(" 4 ")), 4);
        assert_eq!(cap(Some("0")), 0);
        assert_eq!(cap(Some("garbage")), MAX_AUTO_REMOTE_REVISIONS);
        assert_eq!(cap(Some("-2")), MAX_AUTO_REMOTE_REVISIONS);
    }

    #[test]
    fn core_retries_with_backoff_then_clears_on_success() {
        let rows = vec![row(10, 1), row(11, 2)];
        let mut state = RedispatchState::default();
        let t0 = Instant::now();
        let attempted = std::cell::RefCell::new(Vec::new());
        let dispatch = |r: &RemoteAgentRevision| -> Result<(), String> {
            attempted.borrow_mut().push(r.task_id);
            if r.task_id == 10 {
                Err("ledger busy".to_string())
            } else {
                Ok(())
            }
        };

        let lines = redispatch_revisions(&rows, true, 6, t0, &mut state, dispatch);
        assert_eq!(*attempted.borrow(), vec![10, 11]);
        assert_eq!(lines.len(), 1, "one failure line: {lines:?}");
        assert!(lines[0].contains("task 10"), "{lines:?}");
        assert!(lines[0].contains("next try after 30s"), "{lines:?}");
        // Task 11 succeeded: its key is gone. Task 10 is in backoff.
        assert!(!state.is_due((10, 1), t0));
        assert!(!state.is_due((10, 1), t0 + Duration::from_secs(29)));
        assert!(state.is_due((10, 1), t0 + Duration::from_secs(30)));

        // Before the backoff elapses, task 10 is not attempted again even
        // though the closure would now succeed.
        attempted.borrow_mut().clear();
        let only_failing = vec![row(10, 1)];
        let lines = redispatch_revisions(
            &only_failing,
            true,
            6,
            t0 + Duration::from_secs(10),
            &mut state,
            |_| Ok(()),
        );
        assert!(lines.is_empty());
        assert!(attempted.borrow().is_empty());

        // After the delay it is due and a success clears the key.
        let lines = redispatch_revisions(
            &only_failing,
            true,
            6,
            t0 + Duration::from_secs(31),
            &mut state,
            |r| {
                assert_eq!(r.task_id, 10);
                Ok(())
            },
        );
        assert!(lines.is_empty());
        assert!(state.is_due((10, 1), t0 + Duration::from_secs(31)));
        // A further pass has no retry state left (a fresh attempt is due,
        // but the key was cleared by the success).
        assert!(state.is_due((10, 1), t0 + Duration::from_secs(32)));
    }

    #[test]
    fn core_escalates_backoff_and_logs_cap_exhaustion_once() {
        let rows = vec![row(12, 7), row(13, 1)];
        let mut state = RedispatchState::default();
        let t0 = Instant::now();
        let calls = std::cell::RefCell::new(0u32);
        let dispatch = |_: &RemoteAgentRevision| -> Result<(), String> {
            *calls.borrow_mut() += 1;
            Err("push failed".to_string())
        };

        // Revision 7 is past the default cap 6: skipped and logged once.
        let lines = redispatch_revisions(&rows, true, 6, t0, &mut state, dispatch);
        assert_eq!(*calls.borrow(), 1, "only the in-cap row is dispatched");
        assert_eq!(lines.len(), 2, "exhausted line + failure line: {lines:?}");
        assert!(lines[0].contains("task 12"), "{lines:?}");
        assert!(lines[1].contains("next try after 30s"), "{lines:?}");

        // The exhausted key stays quiet on later passes; the failing key
        // escalates to 60s on its second failure.
        let lines = redispatch_revisions(
            &rows,
            true,
            6,
            t0 + Duration::from_secs(31),
            &mut state,
            dispatch,
        );
        assert_eq!(lines.len(), 1, "only the second failure line: {lines:?}");
        assert!(
            lines[0].contains("failure 2") && lines[0].contains("after 60s"),
            "{lines:?}"
        );

        let lines = redispatch_revisions(
            &rows,
            true,
            6,
            t0 + Duration::from_secs(92),
            &mut state,
            dispatch,
        );
        assert!(
            lines[0].contains("failure 3") && lines[0].contains("after 120s"),
            "{lines:?}"
        );

        // A lower cap (0) exhausts every positive revision.
        let mut fresh = RedispatchState::default();
        let lines = redispatch_revisions(&rows, true, 0, t0, &mut fresh, |_| Ok(()));
        assert_eq!(lines.len(), 2);
        assert!(
            lines
                .iter()
                .all(|line| line.contains("beyond the automatic cap 0"))
        );
    }

    #[test]
    fn disabled_core_does_nothing() {
        let rows = vec![row(10, 1)];
        let mut state = RedispatchState::default();
        let called = std::cell::Cell::new(false);
        let lines = redispatch_revisions(&rows, false, 6, Instant::now(), &mut state, |_| {
            called.set(true);
            Ok(())
        });
        assert!(lines.is_empty());
        assert!(!called.get());
        assert!(state.is_due((10, 1), Instant::now()));
    }
}
