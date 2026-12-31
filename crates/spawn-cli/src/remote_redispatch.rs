//! Automatic dispatch of remote work no local session delivers: unattended
//! remote `revise` tasks (including bounded retries of terminal non-running
//! agent jobs after the `30s/60s/120s` grace/backoff ladder, capped at
//! `MAX_TERMINAL_JOB_RETRIES` per `(task, revision)`) and first deliveries of
//! `objectives.placement=remote` tasks, gated by `SPAWN_REMOTE_AGENT_AUTO_REDISPATCH`,
//! `SPAWN_REMOTE_AGENT_MAX_REVISIONS`, and per-key exponential backoff (30s/60s/120s).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(test)]
use spawn_postgres::{
    MAX_TERMINAL_JOB_RETRIES, RemoteJobState, RevisionPriorJob, terminal_job_backoff_ms,
};
use spawn_postgres::{PostgresStore, RemoteAgentRevision, RemotePlacementTask, TerminalRetryGate};

use crate::agent_jobs::{self, MAX_REVISIONS_ENV, Remote, max_auto_remote_revisions};
#[cfg(test)]
pub(crate) use crate::agent_jobs::{MAX_AUTO_REMOTE_REVISIONS, max_auto_remote_revisions_from};
use crate::integrate::AgentResults;

pub(crate) const FIRST_DELIVERY: i32 = 0;
const KILL_SWITCH_ENV: &str = "SPAWN_REMOTE_AGENT_AUTO_REDISPATCH";

type RedispatchKey = (i64, i32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureClass {
    Transient {},
    Permanent {},
}

fn classify_failure(error: &str) -> FailureClass {
    if error.to_ascii_lowercase().contains("unrelated histories") {
        FailureClass::Permanent {}
    } else {
        FailureClass::Transient {}
    }
}

fn dispatch_remote_row(
    store: &PostgresStore,
    root: &Path,
    row: &RemoteAgentRevision,
) -> Result<(), String> {
    let remote = Remote {
        task: row.task_id,
        engine: row
            .engine
            .clone()
            .unwrap_or_else(|| agent_jobs::DEFAULT_ENGINE.to_string()),
        model: row.model.clone(),
        execution_profile: None,
        attended_on: None,
        timeout_s: row
            .timeout_s
            .unwrap_or(agent_jobs::DEFAULT_TIMEOUT.as_secs()),
    };
    let revision = agent_jobs::Revision {
        mission: row.mission_id,
        revisions: row.revisions,
    };
    agent_jobs::dispatch_revision(store, root, &remote, &crate::config::env_value, revision)
        .map(drop)
}

fn dispatch_remote_placement(
    store: &PostgresStore,
    root: &Path,
    row: &RemotePlacementTask,
) -> Result<(), String> {
    let model = match row.model_label.as_deref().map(str::trim) {
        Some(label) if !label.is_empty() => Some(label.to_string()),
        _ => agent_jobs::resolve_model(&row.model, &crate::config::env_value)
            .map_err(|error| format!("task {}: {error}", row.task_id))?,
    };
    let remote = Remote {
        task: row.task_id,
        engine: row
            .engine
            .clone()
            .unwrap_or_else(|| agent_jobs::DEFAULT_ENGINE.to_string()),
        model,
        execution_profile: None,
        attended_on: None,
        timeout_s: agent_jobs::DEFAULT_TIMEOUT.as_secs(),
    };
    agent_jobs::dispatch(
        store,
        root,
        &remote,
        &crate::config::env_value,
        agent_jobs::DispatchMode::Auto,
    )
    .map(drop)
}

fn record_dispatch_error(
    state: &mut RedispatchState,
    key: RedispatchKey,
    now: Instant,
    subject: &str,
    error: &str,
) -> Option<String> {
    match classify_failure(error) {
        FailureClass::Permanent {} => state.record_permanent_failure(key).then(|| {
            format!(
                "remote-redispatch: {subject} failed permanently; halting automatic retries until \
                 a person intervenes: {error}"
            )
        }),
        FailureClass::Transient {} => {
            let failures = state.record_failure(key, now);
            let delay = backoff_delay(failures);
            Some(format!(
                "remote-redispatch: {subject} failed (consecutive failure {failures}); next try \
                 after {}s: {error}",
                delay.as_secs()
            ))
        }
    }
}

/// Per-key retry bookkeeping kept on the long-lived [`crate::integrate::Integrator`].
#[derive(Debug, Default)]
pub(crate) struct RedispatchState {
    retries: HashMap<RedispatchKey, Retry>,
    exhausted_logged: HashSet<RedispatchKey>,
    halted: HashSet<RedispatchKey>,
}

#[derive(Debug, Clone)]
struct Retry {
    failures: u32,
    next_retry: Instant,
}

impl RedispatchState {
    fn is_due(&self, key: RedispatchKey, now: Instant) -> bool {
        !self.halted.contains(&key) && self.retries.get(&key).is_none_or(|r| r.next_retry <= now)
    }

    fn record_failure(&mut self, key: RedispatchKey, now: Instant) -> u32 {
        let failures = self.retries.get(&key).map_or(0, |r| r.failures) + 1;
        self.retries.insert(
            key,
            Retry {
                failures,
                next_retry: now + backoff_delay(failures),
            },
        );
        failures
    }

    fn record_permanent_failure(&mut self, key: RedispatchKey) -> bool {
        self.retries.remove(&key);
        self.halted.insert(key)
    }

    fn record_success(&mut self, key: RedispatchKey) {
        self.retries.remove(&key);
        self.halted.remove(&key);
    }

    fn mark_exhausted(&mut self, key: RedispatchKey) -> bool {
        self.exhausted_logged.insert(key)
    }

    fn attempt(
        &mut self,
        key: RedispatchKey,
        now: Instant,
        subject: impl FnOnce() -> String,
        run: impl FnOnce() -> Result<(), String>,
        lines: &mut Vec<String>,
    ) {
        if !self.is_due(key, now) {
            return;
        }
        match run() {
            Ok(()) => self.record_success(key),
            Err(error) => {
                if let Some(line) = record_dispatch_error(self, key, now, &subject(), &error) {
                    lines.push(line);
                }
            }
        }
    }
}

fn backoff_delay(failure_count: u32) -> Duration {
    match failure_count {
        0 | 1 => Duration::from_secs(30),
        2 => Duration::from_mins(1),
        _ => Duration::from_mins(2),
    }
}

fn auto_redispatch_enabled(lookup: &impl Fn(&str) -> Option<String>) -> bool {
    lookup(KILL_SWITCH_ENV).is_none_or(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

pub(crate) fn dispatch_placements<F>(
    rows: &[RemotePlacementTask],
    enabled: bool,
    now: Instant,
    state: &mut RedispatchState,
    mut dispatch_one: F,
) -> Vec<String>
where
    F: FnMut(&RemotePlacementTask) -> Result<(), String>,
{
    let mut lines = Vec::new();
    if !enabled {
        return lines;
    }
    for row in rows {
        state.attempt(
            (row.task_id, FIRST_DELIVERY),
            now,
            || {
                format!(
                    "task {} is placed on a node and its first delivery",
                    row.task_id
                )
            },
            || dispatch_one(row),
            &mut lines,
        );
    }
    lines
}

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
        match row.prior_job.retry_gate(max_revisions) {
            TerminalRetryGate::Eligible => {}
            TerminalRetryGate::Cooling { .. } => continue,
            TerminalRetryGate::Exhausted { attempts, cap } => {
                if state.mark_exhausted(key) {
                    lines.push(format!(
                        "remote-redispatch: task {} revision {} exhausted {attempts} prior \
                         terminal-job retries (cap {cap}); leaving it for a person",
                        row.task_id, row.revisions
                    ));
                }
                continue;
            }
        }
        state.attempt(
            key,
            now,
            || format!("task {} revision {} dispatch", row.task_id, row.revisions),
            || dispatch_one(row),
            &mut lines,
        );
    }
    lines
}

pub(crate) fn redispatch_revisions_from_env(
    store: &PostgresStore,
    root: &Path,
    state: &mut RedispatchState,
) {
    match AgentResults::configured(root, &crate::config::env_value) {
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(error) => {
            eprintln!("remote-redispatch: the remote results spool is misconfigured: {error}");
            return;
        }
    }
    let rows = match store.remote_agent_revisions_waiting() {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("remote-redispatch: read waiting revisions: {error}");
            return;
        }
    };
    let enabled = auto_redispatch_enabled(&crate::config::env_value);
    let cap = max_auto_remote_revisions();
    let now = Instant::now();
    for line in redispatch_revisions(&rows, enabled, cap, now, state, |row| {
        dispatch_remote_row(store, root, row)
    }) {
        eprintln!("{line}");
    }
    let placed = match store.remote_placement_assigned_waiting() {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("remote-redispatch: read the tasks placed on a node: {error}");
            return;
        }
    };
    for line in dispatch_placements(&placed, enabled, now, state, |row| {
        dispatch_remote_placement(store, root, row)
    }) {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(task_id: i64, revisions: i32) -> RemoteAgentRevision {
        row_with_prior(task_id, revisions, RevisionPriorJob::Completed)
    }

    fn row_with_prior(
        task_id: i64,
        revisions: i32,
        prior_job: RevisionPriorJob,
    ) -> RemoteAgentRevision {
        RemoteAgentRevision {
            task_id,
            mission_id: 3,
            revisions,
            updated_at_ms: 1_700_000_000_000 + task_id,
            engine: Some("claude".into()),
            model: Some("claude-sonnet".into()),
            timeout_s: Some(14_400),
            prior_job,
        }
    }

    fn placement(task_id: i64) -> RemotePlacementTask {
        RemotePlacementTask {
            task_id,
            mission_id: 3,
            revisions: FIRST_DELIVERY,
            updated_at_ms: 1_700_000_000_000 + task_id,
            engine: None,
            model_label: None,
            model: "default".into(),
        }
    }

    fn env_one(key: &'static str, val: Option<&str>) -> impl Fn(&str) -> Option<String> {
        let owned = val.map(str::to_string);
        move |name: &str| (name == key).then(|| owned.clone()).flatten()
    }

    #[test]
    fn env_flags_backoff_classification_and_revision_fence_contract() {
        assert_eq!(backoff_delay(0), Duration::from_secs(30));
        assert_eq!(backoff_delay(1), Duration::from_secs(30));
        assert_eq!(backoff_delay(2), Duration::from_mins(1));
        assert_eq!(backoff_delay(3), Duration::from_mins(2));
        assert_eq!(backoff_delay(99), Duration::from_mins(2));

        assert!(auto_redispatch_enabled(&env_one(KILL_SWITCH_ENV, None)));
        for v in ["0", "false", "FALSE", "Off", "no", "  false  "] {
            assert!(
                !auto_redispatch_enabled(&env_one(KILL_SWITCH_ENV, Some(v))),
                "{v}"
            );
        }
        for v in ["1", "true", "yes", "on", "enabled", ""] {
            assert!(
                auto_redispatch_enabled(&env_one(KILL_SWITCH_ENV, Some(v))),
                "{v:?}"
            );
        }
        for (raw, expected) in [
            (None, MAX_AUTO_REMOTE_REVISIONS),
            (Some("3"), 3),
            (Some(" 4 "), 4),
            (Some("0"), 0),
            (Some("garbage"), MAX_AUTO_REMOTE_REVISIONS),
            (Some("-2"), MAX_AUTO_REMOTE_REVISIONS),
        ] {
            assert_eq!(
                max_auto_remote_revisions_from(&env_one(MAX_REVISIONS_ENV, raw)),
                expected
            );
        }

        assert_eq!(
            classify_failure("fatal: refusing to merge unrelated histories"),
            FailureClass::Permanent {}
        );
        assert_eq!(
            classify_failure("Unrelated histories detected"),
            FailureClass::Permanent {}
        );
        assert_eq!(
            classify_failure("push failed: connection reset"),
            FailureClass::Transient {}
        );
        assert_eq!(
            classify_failure("mirror lock timeout"),
            FailureClass::Transient {}
        );

        let read = agent_jobs::Revision {
            mission: 3,
            revisions: 2,
        };
        read.check(10, "revise", 3, 2).unwrap();
        assert!(
            read.check(10, "revise", 3, 3)
                .unwrap_err()
                .contains("moved from revision 2 to 3")
        );
        assert!(
            read.check(10, "delivered", 3, 2)
                .unwrap_err()
                .contains("only a sent-back task")
        );
        assert!(
            read.check(10, "revise", 99, 2)
                .unwrap_err()
                .contains("changed from submitted mission 3")
        );
    }

    #[test]
    fn revisions_kill_switch_cap_backoff_and_success_reset_contract() {
        let t0 = Instant::now();
        let mut state = RedispatchState::default();
        let called = std::cell::Cell::new(false);
        assert!(
            redispatch_revisions(&[row(10, 1)], false, 6, t0, &mut state, |_| {
                called.set(true);
                Ok(())
            })
            .is_empty()
        );
        assert!(!called.get() && state.is_due((10, 1), t0));

        let rows = [row(10, 1), row(11, 2)];
        let attempted = std::cell::RefCell::new(Vec::new());
        let lines = redispatch_revisions(&rows, true, 6, t0, &mut state, |r| {
            attempted.borrow_mut().push(r.task_id);
            if r.task_id == 10 {
                Err("ledger busy".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(*attempted.borrow(), vec![10, 11]);
        assert!(
            lines.len() == 1
                && lines[0].contains("task 10")
                && lines[0].contains("next try after 30s")
        );
        assert!(
            !state.is_due((10, 1), t0 + Duration::from_secs(29))
                && state.is_due((10, 1), t0 + Duration::from_secs(30))
        );
        assert!(
            redispatch_revisions(
                &[row(10, 1)],
                true,
                6,
                t0 + Duration::from_secs(10),
                &mut state,
                |_| Ok(())
            )
            .is_empty()
        );
        assert!(
            redispatch_revisions(
                &[row(10, 1)],
                true,
                6,
                t0 + Duration::from_secs(31),
                &mut state,
                |_| Ok(())
            )
            .is_empty()
        );
        assert!(state.is_due((10, 1), t0 + Duration::from_secs(32)));

        let cap_rows = [row(12, 7), row(13, 1)];
        let mut cap_state = RedispatchState::default();
        let calls = std::cell::RefCell::new(0u32);
        let fail = |_: &RemoteAgentRevision| -> Result<(), String> {
            *calls.borrow_mut() += 1;
            Err("push failed".into())
        };
        let l1 = redispatch_revisions(&cap_rows, true, 6, t0, &mut cap_state, fail);
        assert_eq!((*calls.borrow(), l1.len()), (1, 2));
        assert!(l1[0].contains("task 12") && l1[1].contains("after 30s"));
        let l2 = redispatch_revisions(
            &cap_rows,
            true,
            6,
            t0 + Duration::from_secs(31),
            &mut cap_state,
            fail,
        );
        assert!(l2.len() == 1 && l2[0].contains("failure 2") && l2[0].contains("after 60s"));
        let l3 = redispatch_revisions(
            &cap_rows,
            true,
            6,
            t0 + Duration::from_secs(92),
            &mut cap_state,
            fail,
        );
        assert!(l3[0].contains("failure 3") && l3[0].contains("after 120s"));
        let zero = redispatch_revisions(
            &cap_rows,
            true,
            0,
            t0,
            &mut RedispatchState::default(),
            |_| Ok(()),
        );
        assert!(
            zero.len() == 2
                && zero
                    .iter()
                    .all(|l| l.contains("beyond the automatic cap 0"))
        );
    }

    #[test]
    fn placements_and_permanent_failure_halting_contract() {
        let t0 = Instant::now();
        let mut state = RedispatchState::default();
        let p_rows = [placement(10), placement(11)];
        let attempted = std::cell::RefCell::new(Vec::new());
        let run_p = |r: &RemotePlacementTask| {
            attempted.borrow_mut().push(r.task_id);
            if r.task_id == 10 {
                Err("the mirror is busy".into())
            } else {
                Ok(())
            }
        };
        assert!(dispatch_placements(&p_rows, false, t0, &mut state, run_p).is_empty());
        let l1 = dispatch_placements(&p_rows, true, t0, &mut state, run_p);
        assert!(l1.len() == 1 && l1[0].contains("task 10") && l1[0].contains("first delivery"));
        assert!(dispatch_placements(&p_rows, true, t0, &mut state, run_p).is_empty());
        assert!(state.is_due((10, 1), t0));
        let l2 = dispatch_placements(
            &p_rows,
            true,
            t0 + Duration::from_mins(5),
            &mut state,
            run_p,
        );
        assert!(l2.len() == 1 && l2[0].contains("consecutive failure 2"));

        // Permanent failure halts revisions & placements after one log; new revision gets fresh key.
        let mut s_rev = RedispatchState::default();
        let (mut c19, mut c20) = (0u32, 0u32);
        let r_rows = [row(19, 1), row(20, 1)];
        let rl1 = redispatch_revisions(&r_rows, true, 6, t0, &mut s_rev, |r| {
            if r.task_id == 19 {
                c19 += 1;
                Err("refusing to merge unrelated histories".into())
            } else {
                c20 += 1;
                Err("push failed".into())
            }
        });
        assert!(
            rl1.len() == 2
                && rl1[0].contains("failed permanently")
                && !s_rev.is_due((19, 1), t0 + Duration::from_hours(1))
        );
        let later = t0 + Duration::from_mins(5);
        let rl2 = redispatch_revisions(&r_rows, true, 6, later, &mut s_rev, |r| {
            if r.task_id == 19 {
                c19 += 1;
                Err("unrelated histories".into())
            } else {
                c20 += 1;
                Err("push failed".into())
            }
        });
        assert_eq!((c19, c20, rl2.len()), (1, 2, 1));
        assert!(rl2[0].contains("task 20") && rl2[0].contains("after 60s"));
        assert!(
            redispatch_revisions(&[row(19, 2)], true, 6, later, &mut s_rev, |_| Ok(())).is_empty()
        );

        let mut s_pl = RedispatchState::default();
        let (mut c31, mut c32) = (0u32, 0u32);
        let pr = [placement(31), placement(32)];
        let pl1 = dispatch_placements(&pr, true, t0, &mut s_pl, |r| {
            if r.task_id == 31 {
                c31 += 1;
                Err("fatal: refusing to merge unrelated histories".into())
            } else {
                c32 += 1;
                Err("temporary mirror timeout".into())
            }
        });
        assert!(
            pl1.len() == 2
                && pl1[0].contains("first delivery failed permanently")
                && !s_pl.is_due((31, FIRST_DELIVERY), t0 + Duration::from_hours(1))
        );
        let pl2 = dispatch_placements(&pr, true, later, &mut s_pl, |r| {
            if r.task_id == 31 {
                c31 += 1;
                Err("unrelated histories".into())
            } else {
                c32 += 1;
                Err("temporary mirror timeout".into())
            }
        });
        assert_eq!((c31, c32, pl2.len()), (1, 2, 1));
        assert!(pl2[0].contains("task 32") && pl2[0].contains("after 60s"));
    }

    #[test]
    fn terminal_prior_job_backoff_cap_and_kill_switch_contract() {
        let now_ms = 1_700_000_500_000_i64;
        const { assert!(MAX_TERMINAL_JOB_RETRIES < MAX_AUTO_REMOTE_REVISIONS) };
        assert_eq!(terminal_job_backoff_ms(0), 30_000);
        assert_eq!(terminal_job_backoff_ms(1), 30_000);
        assert_eq!(terminal_job_backoff_ms(2), 60_000);
        assert_eq!(terminal_job_backoff_ms(3), 120_000);

        let term = |state: RemoteJobState, age_ms: i64, attempts: i32| RevisionPriorJob::Terminal {
            state,
            finished_at_ms: now_ms - age_ms,
            attempts,
            observed_at_ms: now_ms,
        };

        // Non-terminal branches stay immediately eligible regardless of max_revisions.
        assert_eq!(
            RevisionPriorJob::None.retry_gate(0),
            TerminalRetryGate::Eligible
        );
        assert_eq!(
            RevisionPriorJob::Completed.retry_gate(0),
            TerminalRetryGate::Eligible
        );

        // Cancelled / dead_letter / fallback_local wait 30s / 60s / 120s from finished_at_ms.
        for (state, attempts, wait_ms) in [
            (RemoteJobState::Cancelled, 1, 30_000),
            (RemoteJobState::DeadLetter, 2, 60_000),
            (RemoteJobState::FallbackLocal, 3, 120_000),
        ] {
            assert_eq!(
                term(state, wait_ms - 1, attempts).retry_gate(MAX_AUTO_REMOTE_REVISIONS),
                TerminalRetryGate::Cooling { remaining_ms: 1 }
            );
            assert_eq!(
                term(state, wait_ms, attempts).retry_gate(MAX_AUTO_REMOTE_REVISIONS),
                TerminalRetryGate::Eligible
            );
        }

        // Backward clock never bypasses grace window.
        assert_eq!(
            term(RemoteJobState::Cancelled, -5_000, 1).retry_gate(MAX_AUTO_REMOTE_REVISIONS),
            TerminalRetryGate::Cooling {
                remaining_ms: 30_000
            }
        );

        // Durable cap stops after MAX_TERMINAL_JOB_RETRIES (even if max_revisions is raised)
        // and clamps down when max_revisions is lower.
        assert_eq!(
            term(
                RemoteJobState::Cancelled,
                600_000,
                MAX_TERMINAL_JOB_RETRIES + 1
            )
            .retry_gate(10),
            TerminalRetryGate::Exhausted {
                attempts: MAX_TERMINAL_JOB_RETRIES + 1,
                cap: MAX_TERMINAL_JOB_RETRIES,
            }
        );
        assert_eq!(
            term(RemoteJobState::Cancelled, 600_000, 3).retry_gate(2),
            TerminalRetryGate::Exhausted {
                attempts: 3,
                cap: 2,
            }
        );
        assert_eq!(
            term(RemoteJobState::Cancelled, 600_000, 0).retry_gate(0),
            TerminalRetryGate::Exhausted {
                attempts: 0,
                cap: 0,
            }
        );

        // Kill switch disables terminal-job retries just like completed and no-job rows.
        let t0 = Instant::now();
        let mut state = RedispatchState::default();
        let rows = [
            row_with_prior(41, 1, term(RemoteJobState::Cancelled, 29_999, 1)),
            row_with_prior(42, 1, term(RemoteJobState::Cancelled, 30_000, 1)),
            row_with_prior(43, 1, term(RemoteJobState::DeadLetter, 60_000, 2)),
            row_with_prior(44, 1, term(RemoteJobState::FallbackLocal, 120_000, 3)),
            row_with_prior(45, 1, term(RemoteJobState::Cancelled, 600_000, 4)),
            row_with_prior(46, 1, RevisionPriorJob::None),
            row_with_prior(47, 1, RevisionPriorJob::Completed),
        ];
        let mut dispatched = Vec::new();
        assert!(
            redispatch_revisions(&rows, false, 6, t0, &mut state, |r| {
                dispatched.push(r.task_id);
                Ok(())
            })
            .is_empty()
        );
        assert!(dispatched.is_empty());

        let l1 = redispatch_revisions(&rows, true, 6, t0, &mut state, |r| {
            dispatched.push(r.task_id);
            Ok(())
        });
        assert_eq!(dispatched, vec![42, 43, 44, 46, 47]);
        assert_eq!(l1.len(), 1);
        assert!(l1[0].contains("task 45") && l1[0].contains("exhausted 4 prior"));

        // Second pass does not re-log exhausted task 45. Even though prior dispatches succeeded
        // (clearing `state.retries`), a task returning with durable attempts=4 remains blocked.
        dispatched.clear();
        let l2 = redispatch_revisions(&rows, true, 6, t0, &mut state, |r| {
            dispatched.push(r.task_id);
            Ok(())
        });
        assert!(l2.is_empty());
        assert_eq!(dispatched, vec![42, 43, 44, 46, 47]);
    }
}
