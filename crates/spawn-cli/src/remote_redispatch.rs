//! Automatic re-dispatch of unattended remote `revise` tasks.
//!
//! A remote task sent back by its judging (a conflict, a failed check) is
//! normally re-delivered only when an operator runs `spawn task remote`
//! again. On a host running many concurrent Seed benchmarks, unattended
//! remote revisions must make progress on their own: every integrator pass
//! reads the tasks that are `revise` with a completed, unattended agent job
//! and no open return lock ([`PostgresStore::remote_agent_revisions_waiting`])
//! and re-dispatches them through the same [`crate::agent_jobs::dispatch`]
//! path a CLI call uses, preserving the prior engine, model and timeout. A
//! contracted (file-leased) task is one of them (Phase 2A): it goes back
//! with its context pack, and its handoff is sealed from what it returns.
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
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use spawn_core::node_proto::grant::AgentInputs;
use spawn_postgres::{DeliveryFence, PostgresStore, RemoteAgentRevision, RemoteJobSpec};

use crate::agent_jobs::{self, Remote};
use crate::integrate::AgentResults;

#[path = "integrate/effect_pool.rs"]
#[allow(dead_code)] // Phase 3A's controller pass consumes the full effect API.
pub(crate) mod effect_pool;
#[path = "integrate/judge_t1.rs"]
#[allow(dead_code)] // Phase 3A will call the bounded T1 batch seam from judging.
pub(crate) mod judge_t1;
#[path = "integrate/watchdog.rs"]
#[allow(dead_code)] // Phase 3A adds lease/task recovery beyond the idle alert seam.
pub(crate) mod watchdog;

use effect_pool::{EffectKey, EffectOutcome, EffectPool, SubmitError};

const NOTE_CUT: &str = "\n[... review note truncated to fit remote prompt budget ...]\n";

/// Default cap on a task's revision rounds the automatic re-dispatch
/// drives (the initial delivery is not a revision). Past it the task waits
/// for an operator.
pub(crate) const MAX_AUTO_REMOTE_REVISIONS: i32 = 6;

/// Kill-switch environment variable: a falsy value disables automatic
/// re-dispatch.
const KILL_SWITCH_ENV: &str = "SPAWN_REMOTE_AGENT_AUTO_REDISPATCH";

/// Cap environment variable for [`MAX_AUTO_REMOTE_REVISIONS`].
const MAX_REVISIONS_ENV: &str = "SPAWN_REMOTE_AGENT_MAX_REVISIONS";

/// Reporting deadline for one background remote dispatch. The underlying
/// source and merge operations have their own shorter bounds.
const DISPATCH_EFFECT_DEADLINE: Duration = Duration::from_mins(3);

/// Deadline for one background mirror refresh.
const MIRROR_EFFECT_DEADLINE: Duration = Duration::from_mins(1);

/// Default background effect workers and queue slots for the controller.
const BRIDGE_WORKERS: usize = 2;
const BRIDGE_QUEUE_CAPACITY: usize = 64;

/// Non-blocking Phase-3A seam for remote dispatches and mirror refreshes.
///
/// The integrator can submit work and continue its pass, then call
/// [`Self::drain_completed`] at a tick boundary. Duplicate `(task, revision)`
/// dispatches and duplicate mirror refreshes are rejected while in flight.
#[allow(dead_code)] // The five-line integrate.rs hookup lands with Phase 3A.
pub(crate) struct AsyncDispatchBridge {
    effects: EffectPool,
}

#[allow(dead_code)] // See the struct's Phase-3A hookup note.
impl AsyncDispatchBridge {
    /// Create a bridge with the controller's default bounded pool.
    pub(crate) fn new() -> Self {
        Self::with_capacity(BRIDGE_WORKERS, BRIDGE_QUEUE_CAPACITY)
    }

    /// Create a bridge with explicit worker and queue bounds.
    pub(crate) fn with_capacity(workers: usize, queue_capacity: usize) -> Self {
        Self {
            effects: EffectPool::new(workers, queue_capacity),
        }
    }

    /// Submit one preserved remote revision dispatch without waiting. The
    /// store and root are owned by the worker; the caller keeps its `Arc`.
    pub(crate) fn try_submit_dispatch(
        &self,
        store: &Arc<PostgresStore>,
        root: &Path,
        row: &RemoteAgentRevision,
    ) -> Result<EffectKey, SubmitError> {
        let key = EffectKey::redispatch(row.task_id, row.revisions);
        let store = Arc::clone(store);
        let root = root.to_path_buf();
        let row = row.clone();
        self.effects
            .try_submit(key.clone(), DISPATCH_EFFECT_DEADLINE, move || {
                dispatch_remote_row(&store, &root, &row)
            })?;
        Ok(key)
    }

    /// Submit a bounded `main` mirror refresh without waiting.
    pub(crate) fn try_submit_mirror(
        &self,
        mirror: &Path,
        source: &str,
    ) -> Result<EffectKey, SubmitError> {
        self.try_submit_mirror_within(mirror, source, MIRROR_EFFECT_DEADLINE)
    }

    /// Submit a `main` mirror refresh with an explicit bounded timeout.
    pub(crate) fn try_submit_mirror_within(
        &self,
        mirror: &Path,
        source: &str,
        timeout: Duration,
    ) -> Result<EffectKey, SubmitError> {
        let key = EffectKey::mirror(mirror);
        let mirror = mirror.to_path_buf();
        let source = source.to_string();
        self.effects.try_submit(key.clone(), timeout, move || {
            refresh_mirror_bounded(&mirror, &source, timeout)
        })?;
        Ok(key)
    }

    /// Drain all currently finished dispatch/mirror outcomes without waiting.
    pub(crate) fn drain_completed(&self) -> Vec<EffectOutcome> {
        self.effects.drain_completed()
    }

    /// Whether `key` is queued or running.
    pub(crate) fn is_in_flight(&self, key: &EffectKey) -> bool {
        self.effects.is_in_flight(key)
    }
}

impl Default for AsyncDispatchBridge {
    fn default() -> Self {
        Self::new()
    }
}

/// Refresh a source mirror with both the shared mirror lock wait and the git
/// fetch bounded inside `timeout`.
#[allow(dead_code)] // Called by the Phase-3A bridge and useful to the tick directly.
pub(crate) fn refresh_mirror_bounded(
    mirror: &Path,
    source: &str,
    timeout: Duration,
) -> Result<(), String> {
    let path = mirror.to_string_lossy();
    crate::sources::MissionSource::parse(source)
        .map_err(|error| format!("not refreshing {path}: {error}"))?;
    if timeout.is_zero() {
        return Err(format!("not refreshing {path}: timeout elapsed"));
    }
    let deadline = Instant::now() + timeout;
    let _hold = crate::sources::hold_safe_mirror_within(mirror, deadline)
        .map_err(|error| format!("not refreshing {path}: {error}"))?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!(
            "not refreshing {path}: mirror lock wait consumed the timeout"
        ));
    }
    crate::push::git_bounded(
        &[
            "--git-dir",
            &path,
            "fetch",
            "--quiet",
            "--",
            source,
            "+refs/heads/main:refs/heads/main",
        ],
        remaining,
    )
    .map(|_| ())
    .map_err(|error| format!("could not refresh {path} from {source}: {error}"))
}

/// Task facts read at re-dispatch time for revision validation and prompting.
#[derive(Debug, Clone, Deserialize)]
struct RedispatchTaskFacts {
    mission_id: i64,
    state: String,
    #[serde(default)]
    revisions: i32,
    #[serde(default)]
    review_note: Option<String>,
    #[serde(default)]
    brief: String,
    agent_id: String,
    session_id: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    contracted: bool,
}

fn validate_revision_facts<'a>(
    row: &RemoteAgentRevision,
    facts: &'a RedispatchTaskFacts,
) -> Result<&'a str, String> {
    if facts.state != "revise" {
        return Err(format!(
            "task {} is {}: only a sent-back task may be automatically re-dispatched",
            row.task_id, facts.state
        ));
    }
    if facts.revisions != row.revisions {
        return Err(format!(
            "task {} moved from revision {} to {}; refusing stale queued re-dispatch",
            row.task_id, row.revisions, facts.revisions
        ));
    }
    if facts.mission_id != row.mission_id {
        return Err(format!(
            "task {} mission {} changed from submitted mission {}",
            row.task_id, facts.mission_id, row.mission_id
        ));
    }
    if facts.contracted {
        return Err(format!(
            "task {} has a contract: its report is a handoff sealed under it, which a remote \
             agent does not seal; deliver it to a session on this host",
            row.task_id
        ));
    }
    facts.source.as_deref().ok_or_else(|| {
        format!(
            "task {}'s mission has no source: a remote agent works on a repository",
            row.task_id
        )
    })
}

fn check_agent_bound(
    store: &PostgresStore,
    task: i64,
    agent: &str,
    source: &str,
) -> Result<(), String> {
    let bound = store
        .agent_source(agent)
        .map_err(|error| format!("task {task}: {error}"))?;
    match bound {
        Some(Some(bound)) if bound == source => Ok(()),
        other => {
            let works_on = match &other {
                Some(Some(other)) => other.as_str(),
                Some(None) => "a scratch workspace",
                None => "the default repository",
            };
            Err(format!(
                "task {task}'s agent {agent} works on {works_on}, not on its mission's source \
                 {source}: deliver it to a session on this host"
            ))
        }
    }
}

fn revise_task_prompt(
    task: i64,
    facts: &RedispatchTaskFacts,
    sync: Option<&crate::remote_main_sync::MainSync>,
) -> Result<String, String> {
    let note = facts
        .review_note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
        .unwrap_or("see the review");
    let compose = |note: &str, sync_block: &str| {
        let mut text = format!(
            "{}\n\nTask #{task} was sent back by the supervisor: {note}\nFix it: your earlier \
             work is on your branch, where this session starts.",
            facts.brief.trim_end()
        );
        if !sync_block.is_empty() {
            text.push_str("\n\n");
            text.push_str(sync_block);
        }
        text
    };
    let skeleton_base = agent_jobs::prompt(&compose("", ""))?;
    let slack = agent_jobs::MAX_PROMPT_BYTES.saturating_sub(skeleton_base.len());
    let sync_budget = slack
        .saturating_sub(2)
        .min(crate::remote_main_sync::SYNC_BLOCK_MAX_BYTES);
    let sync_block = crate::remote_main_sync::prompt_block_budgeted(sync, sync_budget);
    let skeleton = agent_jobs::prompt(&compose("", &sync_block))?;
    let room = agent_jobs::MAX_PROMPT_BYTES.saturating_sub(skeleton.len());
    agent_jobs::prompt(&compose(&bounded_note(note, room), &sync_block))
}

fn bounded_note(note: &str, room: usize) -> String {
    if note.len() <= room {
        return note.to_string();
    }
    let Some(kept) = room.checked_sub(NOTE_CUT.len()) else {
        return String::new();
    };
    let mut head = kept * 3 / 5;
    while !note.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = note.len() - (kept - head);
    while !note.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{NOTE_CUT}{}", &note[..head], &note[tail..])
}

fn check_remote_inputs(spec: &RemoteJobSpec) -> Result<(), String> {
    let inputs: AgentInputs = serde_json::from_value(spec.spec["inputs"].clone())
        .map_err(|error| format!("the agent's inputs: {error}"))?;
    inputs
        .validate()
        .map_err(|error| format!("the agent's inputs: {error:?}"))
}

/// Dispatch one waiting remote revision while preserving its prior engine,
/// model and timeout and fencing delivery strictly on `row.revisions`.
fn dispatch_remote_row(
    store: &PostgresStore,
    root: &Path,
    row: &RemoteAgentRevision,
) -> Result<(), String> {
    let task = row.task_id;
    let value = store
        .task_remote_facts(task)
        .map_err(|error| format!("task {task}: {error}"))?
        .ok_or_else(|| format!("no task {task}"))?;
    let facts: RedispatchTaskFacts =
        serde_json::from_value(value).map_err(|error| format!("task {task}: {error}"))?;
    let source = validate_revision_facts(row, &facts)?;
    check_agent_bound(store, task, &facts.agent_id, source)?;
    revise_task_prompt(task, &facts, None)?;
    let returned = store
        .agent_remote_return_head(&facts.agent_id)
        .map_err(|error| format!("task {task}: {error}"))?;
    let expected_gen = returned.as_ref().map_or(0, |(generation, _)| *generation);
    let base = crate::integrate::publish_agent_base(
        root,
        source,
        &facts.agent_id,
        true,
        returned.as_ref().map(|(_, commit)| commit.as_str()),
        &crate::config::env_value,
    )?;
    let prompt = revise_task_prompt(task, &facts, Some(&base.main_sync))?;
    let job_id = crate::integrate::agent_job_id(&base.base);
    let remote = Remote {
        task,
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
    let spec = agent_jobs::job_spec(&agent_jobs::Job {
        id: &job_id,
        task,
        mission: facts.mission_id,
        repo: &base.repo,
        base: &base.base,
        prompt: &prompt,
        remote: &remote,
        artifacts: std::slice::from_ref(&base.baseline),
    });
    check_remote_inputs(&spec)?;
    let mode = agent_jobs::DispatchMode::Auto;
    if mode == agent_jobs::DispatchMode::Auto
        && !store
            .mission_remote_dispatch_open(facts.mission_id)
            .map_err(|error| format!("task {task}: {error}"))?
    {
        return Err(format!(
            "task {task}: mission {} is paused or halted (or no longer open/active); automatic \
             re-dispatch is skipped before delivery",
            facts.mission_id
        ));
    }
    let fence = DeliveryFence {
        revisions: row.revisions,
        agent_id: &facts.agent_id,
        session_id: &facts.session_id,
    };
    let delivered = store
        .task_delivered_remote_fenced(task, &fence, &spec, Some(expected_gen))
        .map_err(|error| format!("task {task}: {error}"))?;
    if !delivered {
        return Err(format!(
            "task {task} was not delivered at revision {}: its state or revision changed before \
             delivery",
            row.revisions
        ));
    }
    Ok(())
}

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
        dispatch_remote_row(store, root, row)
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

    #[test]
    fn revision_fence_rejects_advanced_or_non_revise_facts() {
        let base_row = row(10, 2);
        let matching = RedispatchTaskFacts {
            mission_id: 3,
            state: "revise".to_string(),
            revisions: 2,
            review_note: None,
            brief: "fix it".to_string(),
            agent_id: "a1".to_string(),
            session_id: "s1".to_string(),
            source: Some("https://example.invalid/repo.git".to_string()),
            contracted: false,
        };
        assert_eq!(
            validate_revision_facts(&base_row, &matching).unwrap(),
            "https://example.invalid/repo.git"
        );

        let advanced = RedispatchTaskFacts {
            revisions: 3,
            ..matching.clone()
        };
        let err = validate_revision_facts(&base_row, &advanced).unwrap_err();
        assert!(err.contains("moved from revision 2 to 3"), "{err}");

        let wrong_state = RedispatchTaskFacts {
            state: "delivered".to_string(),
            ..matching.clone()
        };
        assert!(validate_revision_facts(&base_row, &wrong_state).is_err());

        let wrong_mission = RedispatchTaskFacts {
            mission_id: 99,
            ..matching.clone()
        };
        assert!(validate_revision_facts(&base_row, &wrong_mission).is_err());

        let contracted = RedispatchTaskFacts {
            contracted: true,
            ..matching
        };
        assert!(validate_revision_facts(&base_row, &contracted).is_err());
    }

    #[test]
    fn stalled_mirror_lock_times_out_without_exhausting_bridge() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "spawn-redispatch-mirror-lock-{}-{seq}",
            std::process::id()
        ));
        let sources_dir = root.join(".sources");
        let seed = root.join("seed");
        let mirror_a = sources_dir.join("mirror-a.git");
        let mirror_b = sources_dir.join("mirror-b.git");
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::create_dir_all(&sources_dir).unwrap();
        let tgit = |args: &[&str]| crate::sources::test_git(args).unwrap();
        tgit(&["-C", seed.to_str().unwrap(), "init", "-b", "main"]);
        std::fs::write(seed.join("f.txt"), "hi\n").unwrap();
        tgit(&["-C", seed.to_str().unwrap(), "add", "f.txt"]);
        tgit(&[
            "-C",
            seed.to_str().unwrap(),
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "init",
        ]);
        for mirror in [&mirror_a, &mirror_b] {
            tgit(&[
                "clone",
                "--bare",
                "--",
                seed.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ]);
        }

        let lock_a_path = crate::sources::mirror_lock_for(&mirror_a).unwrap();
        let lock_b_path = crate::sources::mirror_lock_for(&mirror_b).unwrap();
        let lock_a = spawn_host::open_lock_nofollow(&lock_a_path).unwrap();
        let lock_b = spawn_host::open_lock_nofollow(&lock_b_path).unwrap();
        lock_a.lock().unwrap();
        lock_b.lock().unwrap();

        let bridge = AsyncDispatchBridge::with_capacity(2, 4);
        let source = seed.to_string_lossy().to_string();
        let key_a = bridge
            .try_submit_mirror_within(&mirror_a, &source, Duration::from_millis(40))
            .unwrap();
        let key_b = bridge
            .try_submit_mirror_within(&mirror_b, &source, Duration::from_millis(40))
            .unwrap();

        let started = Instant::now();
        let mut outcomes = Vec::new();
        while outcomes.len() < 2 && started.elapsed() < Duration::from_secs(2) {
            outcomes.extend(bridge.drain_completed());
            if outcomes.len() < 2 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(outcomes.len(), 2, "missing outcomes: {outcomes:?}");
        assert!(outcomes.iter().all(|outcome| !outcome.succeeded()));
        assert!(!bridge.is_in_flight(&key_a));
        assert!(!bridge.is_in_flight(&key_b));

        drop(lock_a);
        drop(lock_b);
        bridge
            .try_submit_mirror_within(&mirror_a, &source, Duration::from_secs(2))
            .unwrap();
        let mut recovered = Vec::new();
        let wait_recover = Instant::now();
        while recovered.is_empty() && wait_recover.elapsed() < Duration::from_secs(3) {
            recovered.extend(bridge.drain_completed());
            if recovered.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(recovered.len(), 1);
        assert!(
            recovered[0].succeeded(),
            "unexpected failure: {recovered:?}"
        );
        drop(bridge);
        let _ = std::fs::remove_dir_all(&root);
    }
}
