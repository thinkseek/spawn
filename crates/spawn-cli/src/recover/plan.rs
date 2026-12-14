//! Pure recovery logic: cause classification, backoff schedules, pending facts, prompts, and revival plans.

use serde_json::{Map, Value, json};
use spawn_core::command::CommandAction;
use spawn_core::port::{ServerSeen, TerminalServer};

use super::facts::{
    CauseExt, Config, End, Executed, Execution, Facts, Interrupted, Recorded, RecordedEndCause,
    RecoverySchedule, Sent, SentOutcome, Stop, StopFact, StopKind, ToolFailure, Turn,
};
use super::prompts::input_text_for;
use super::{Cause, KEY_PREFIX, MODEL_CAP, Path, RESUME_ATTEMPTS, RESUME_CAP, YOUNG_MS};
use crate::deliver::Work;
use crate::disk;

// --- Classification ---

pub(super) fn moved_evidence(stop_fact: &StopFact<'_>, evidence: &mut Map<String, Value>) {
    let s = stop_fact.stop;
    evidence.insert("command_id".to_string(), json!(s.command_id));
    evidence.insert("principal".to_string(), json!(s.principal));
    evidence.insert("command".to_string(), json!(s.action));
    evidence.insert("key".to_string(), json!(s.key));
    match &stop_fact.kind {
        StopKind::Restarted { task, n } => {
            evidence.insert("task".to_string(), json!(task));
            evidence.insert("n".to_string(), json!(n));
        }
        StopKind::Reassigned {
            task,
            to_task,
            to_session,
        } => {
            evidence.insert("task".to_string(), json!(task));
            evidence.insert("to_task".to_string(), json!(to_task));
            evidence.insert("to_session".to_string(), json!(to_session));
        }
        StopKind::Other | StopKind::CancelledTask => {}
    }
}

fn moved_from_stop(stop: &Stop, session: &str, work: &Work) -> Option<StopKind> {
    if let Some((t, n)) = stop
        .key
        .strip_prefix("restart-")
        .and_then(|r| r.strip_suffix("-stop"))
        .and_then(|r| r.split_once('-'))
    {
        let (task, n) = (t.parse::<i64>().ok()?, n.parse::<i64>().ok()?);
        return work
            .tasks
            .iter()
            .any(|r| {
                r.id == task
                    && r.session_id == session
                    && r.restart.as_ref().is_some_and(|x| x.n == n)
            })
            .then_some(StopKind::Restarted { task, n });
    }
    let task = stop
        .key
        .strip_prefix("reassign-")
        .and_then(|r| r.strip_suffix("-stop"))?
        .parse::<i64>()
        .ok()?;
    let (to_task, to_session) = work
        .tasks
        .iter()
        .find_map(|r| {
            (r.id == task && r.session_id == session)
                .then(|| {
                    r.reassigned_as
                        .map(|to| (to, r.reassigned_to_session.clone()))
                })
                .flatten()
        })
        .or_else(|| {
            work.cancelled.iter().find_map(|r| {
                (r.id == task && r.session_id == session)
                    .then(|| {
                        r.reassigned_as
                            .map(|to| (to, r.reassigned_to_session.clone()))
                    })
                    .flatten()
            })
        })?;
    Some(StopKind::Reassigned {
        task,
        to_task,
        to_session,
    })
}

pub(crate) fn stop_fact<'a>(stops: &'a [Stop], session: &str, work: &Work) -> Option<StopFact<'a>> {
    let last = stops.iter().rev().find(|s| !s.ours() && s.reached())?;
    let disp = crate::dispatch::DISPATCHER;
    let origin = (last.principal == disp)
        .then(|| {
            if last.key.starts_with("stop-") {
                stops
                    .iter()
                    .find(|s| s.principal == disp && !s.key.starts_with("stop-"))
            } else {
                Some(last)
            }
        })
        .flatten();
    let kind = match origin {
        Some(o) if o.cancelled_task() => StopKind::CancelledTask,
        Some(o) => moved_from_stop(o, session, work).unwrap_or(StopKind::Other),
        None => StopKind::Other,
    };
    Some(StopFact { stop: last, kind })
}

pub(crate) fn server_gone(
    ran_on: Option<&TerminalServer>,
    recorded_at_ms: i64,
    now: ServerSeen,
) -> bool {
    match now {
        ServerSeen::Gone => true,
        ServerSeen::Answers(None) => false,
        ServerSeen::Answers(Some(ans)) => match ran_on {
            Some(ran) => *ran != ans,
            None => ans.started_at_ms > recorded_at_ms,
        },
    }
}

pub(crate) fn classify(facts: &Facts<'_>) -> Cause {
    if let Some(stop) = &facts.stop {
        return match stop.kind {
            StopKind::Restarted { .. } => Cause::Restarted,
            StopKind::Reassigned { .. } => Cause::Reassigned,
            StopKind::Other | StopKind::CancelledTask => Cause::Stopped,
        };
    }
    if facts
        .end
        .is_some_and(|e| e.cause == RecordedEndCause::Stopped)
    {
        return Cause::Stopped;
    }
    if facts.over_budget.is_some() {
        return Cause::Budget;
    }
    if facts.memory.is_some() {
        return Cause::MemoryLimit;
    }
    if facts.terminal_server_gone {
        return Cause::HostRestart;
    }
    if facts.disk.is_some() {
        return Cause::DiskFull;
    }
    if facts.outage.is_some() {
        return Cause::DatabaseUnavailable;
    }
    if facts.model_error.is_some() && facts.end.is_none_or(|e| e.cause != RecordedEndCause::Lost) {
        return Cause::ModelError;
    }
    if facts.end.is_some_and(|e| {
        e.exit_code.is_some_and(|c| c != 0)
            || e.signal.is_some()
            || e.cause == RecordedEndCause::Lost
    }) {
        return Cause::Crashed;
    }
    Cause::Exited
}

pub(crate) fn retry_at(text: &str, at_ms: i64) -> Option<i64> {
    let marker = "available again at ";
    let lower = text.to_lowercase();
    let rest = &lower[lower.find(marker)? + marker.len()..];
    let (h, m) = rest.split_whitespace().next()?.split_once(':')?;
    let hour: i64 = h
        .trim_end_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()?;
    let min: i64 = m
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()?;
    if hour > 23 || min > 59 {
        return None;
    }
    let day = 86_400_000;
    let mut at = at_ms - at_ms.rem_euclid(day) + (hour * 60 + min) * 60_000;
    if at <= at_ms {
        at += day;
    }
    Some(at)
}

// --- Schedule & Bounds ---

pub(crate) fn resume_due(
    base_ms: i64,
    failures: u32,
    last_failure_ms: Option<i64>,
    now_ms: i64,
) -> i64 {
    if failures == 0 {
        return now_ms;
    }
    let exp = failures.min(RESUME_CAP);
    let pause = base_ms
        .saturating_mul(1_i64 << exp.min(20))
        .min(base_ms.saturating_mul(i64::from(RESUME_CAP)));
    last_failure_ms.map_or(now_ms, |f| f.saturating_add(pause))
}

pub(crate) fn resume_failed(ended_after_start_ms: Option<i64>, made_progress: bool) -> bool {
    ended_after_start_ms.is_some_and(|t| t < YOUNG_MS) && !made_progress
}

pub(crate) fn model_due(base_ms: i64, j: u32, at_ms: i64, retry_at_ms: Option<i64>) -> i64 {
    let step = 1_u32 << j.saturating_sub(1).min(MODEL_CAP);
    let due = at_ms.saturating_add(base_ms.saturating_mul(i64::from(step.min(MODEL_CAP))));
    retry_at_ms.map_or(due, |n| n.max(due))
}

pub(crate) fn model_resumes(executions: &[Executed], current: &str) -> u32 {
    let Some(mut at) = executions.iter().position(|e| e.id == current) else {
        return 0;
    };
    let mut resumes = 0_u32;
    while at > 0 {
        let (cur, prev) = (&executions[at], &executions[at - 1]);
        if !cur.key.starts_with(KEY_PREFIX)
            || cur.progress
            || prev.last_cause != Some(Cause::ModelUnavailable)
        {
            break;
        }
        resumes = resumes.saturating_add(1);
        at -= 1;
    }
    resumes
}

pub(crate) fn auth_retry_due(config: &Config, at_ms: i64, last_attempt_ms: Option<i64>) -> i64 {
    last_attempt_ms
        .unwrap_or(at_ms)
        .saturating_add(config.auth_retry)
}

pub(crate) fn key(execution: &str, attempt: u32) -> String {
    format!("{KEY_PREFIX}{execution}-{attempt}")
}

pub(super) fn bounded(
    path: Path,
    native_bound: bool,
    failed_resumes: u32,
) -> (Path, Map<String, Value>) {
    let mut ev = Map::new();
    if path == Path::Resume && failed_resumes >= RESUME_ATTEMPTS {
        ev.insert("resumes_failed".to_string(), json!(RESUME_ATTEMPTS));
        return (Path::Handoff, ev);
    }
    if path == Path::Resume && !native_bound {
        ev.insert("native".to_string(), json!("none"));
        return (Path::Handoff, ev);
    }
    (path, ev)
}

pub(crate) fn way(
    cause: Cause,
    native_bound: bool,
    failed_resumes: u32,
) -> (Path, Map<String, Value>) {
    bounded(cause.path(), native_bound, failed_resumes)
}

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

pub(crate) fn effective_floor_bytes(thresholds: disk::Thresholds, total_bytes: Option<u64>) -> u64 {
    thresholds.effective_for(total_bytes).floor
}

pub(crate) fn disk_cleared(free: u64, floor: u64) -> bool {
    free >= floor
}

pub(crate) fn counts_as_failure(errors: &[String]) -> bool {
    errors.iter().any(|e| !spawn_core::port::is_unreachable(e))
}

// --- Pending Facts ---

pub(super) enum Fact {
    Turn { turn: Turn, cause: Cause },
    Tool { tool: ToolFailure, cause: Cause },
    End(End),
}

pub(crate) fn refused(
    turns: &[Turn],
    progress_event_id: i64,
    after: i64,
    end_event_id: Option<i64>,
) -> Option<&Turn> {
    let turn = turns
        .iter()
        .rev()
        .find(|t| t.event_id > after && end_event_id.is_none_or(|e| t.event_id < e))?;
    (turn.model_error() && progress_event_id < turn.event_id).then_some(turn)
}

pub(super) fn pending(
    records: &[Recorded],
    turns: &[Turn],
    tools: &[ToolFailure],
    execution: &Execution,
    stops: &[Stop],
    commands: &[Sent],
) -> Option<Fact> {
    let last = records.iter().rev().find_map(|r| match r {
        Recorded::Interrupted(i) => Some(i),
        Recorded::Cleared { .. } => None,
    });
    let after = last.map_or(0, |r| r.fact_event_id);
    let cleared = |rec: &Interrupted| {
        records
            .iter()
            .any(|l| matches!(l, Recorded::Cleared { event_id, .. } if *event_id > rec.event_id))
    };
    let open_wait = last.is_some_and(|r| r.explicit_path() == Some(Path::Wait) && !cleared(r));
    let turn = turns
        .iter()
        .find_map(|t| t.cause().filter(|_| t.event_id > after).map(|c| (t, c)));
    let tool = tools
        .iter()
        .find_map(|t| t.cause().filter(|_| t.event_id > after).map(|c| (t, c)));
    match (turn, tool) {
        (Some((tu, _)), Some((to, c))) if to.event_id < tu.event_id => {
            return Some(Fact::Tool {
                tool: to.clone(),
                cause: c,
            });
        }
        (Some((tu, c)), _) => {
            return Some(Fact::Turn {
                turn: tu.clone(),
                cause: c,
            });
        }
        (None, Some((to, c))) => {
            return Some(Fact::Tool {
                tool: to.clone(),
                cause: c,
            });
        }
        (None, None) => {}
    }
    if last.is_some_and(|r| {
        r.explicit_path() == Some(Path::Handoff)
            && commands
                .iter()
                .any(|s| s.key == format!("{}-stop", key(&execution.id, r.attempt)))
    }) {
        return None;
    }
    let end = execution.end()?;
    if end.event_id <= after {
        return None;
    }
    let stopped = stops.iter().rev().any(|s| !s.ours() && s.reached());
    (!open_wait || stopped).then(|| Fact::End(end.clone()))
}

// --- Pure Revival Plans ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthRetry {
    Input,
    Resume,
    Handoff,
}

pub(super) fn auth_retry_action(live: bool, native_bound: bool, failed_resumes: u32) -> AuthRetry {
    if live {
        return AuthRetry::Input;
    }
    match bounded(Path::Resume, native_bound, failed_resumes).0 {
        Path::Resume => AuthRetry::Resume,
        _ => AuthRetry::Handoff,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedCommand {
    pub(crate) key: String,
    pub(crate) action: CommandAction,
    pub(crate) note: &'static str,
}

#[derive(Debug, Clone)]
pub(crate) enum RevivalPlan {
    Idle,
    HoldUntil(i64),
    Submit(Box<PlannedCommand>),
}

#[derive(Clone, Copy)]
pub(super) struct RevivalEnv<'a> {
    pub(super) execution_id: &'a str,
    pub(super) engine: Option<&'a str>,
    pub(super) model_label: Option<&'a str>,
    pub(super) commands: &'a [Sent],
    pub(super) config: &'a Config,
    pub(super) now_ms: i64,
    pub(super) live: bool,
}

fn is_retry_key(candidate: &str, retry_prefix: &str) -> bool {
    candidate
        .strip_prefix(retry_prefix)
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

fn start_handoff_action(
    env: &RevivalEnv<'_>,
    prompt: String,
    charter: Option<String>,
) -> CommandAction {
    let (engine, model_label) = crate::supervise::revival_engine(env.engine, env.model_label);
    CommandAction::Start {
        engine,
        prompt,
        parent_session_id: None,
        from: None,
        model: None,
        charter,
        model_label,
    }
}

pub(super) fn schedule_for_path(path: Path, due_ms: impl FnOnce() -> i64) -> RecoverySchedule {
    match path {
        Path::Resume => RecoverySchedule::Resume { due_ms: due_ms() },
        Path::Handoff => RecoverySchedule::Handoff { due_ms: due_ms() },
        Path::Wait => RecoverySchedule::Wait { due_ms: due_ms() },
        Path::Final => RecoverySchedule::Final,
    }
}

pub(super) fn plan_retry_action(
    commands: &[Sent],
    config: &Config,
    now_ms: i64,
    key: &str,
    build_action: impl FnOnce() -> CommandAction,
) -> RevivalPlan {
    let prefix = format!("{key}-r");
    let retries: Vec<&Sent> = commands
        .iter()
        .filter(|s| is_retry_key(&s.key, &prefix))
        .collect();
    if retries.iter().any(|s| !s.outcome.is_failed()) {
        return RevivalPlan::Idle;
    }
    let failures = u32::try_from(retries.len())
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    let failed_at = commands
        .iter()
        .filter(|s| s.key == key || is_retry_key(&s.key, &prefix))
        .filter_map(|s| s.outcome.finished_at_ms())
        .max()
        .unwrap_or(now_ms);
    let due = resume_due(config.resume_backoff, failures, Some(failed_at), now_ms);
    if now_ms < due {
        return RevivalPlan::HoldUntil(due);
    }
    RevivalPlan::Submit(Box::new(PlannedCommand {
        key: format!("{key}-r{}", retries.len().saturating_add(1)),
        action: build_action(),
        note: "retrying a failed revival",
    }))
}

pub(super) fn plan_handoff(
    env: &RevivalEnv<'_>,
    last: &Interrupted,
    handoff_prompt: impl FnOnce() -> (String, Option<String>),
) -> RevivalPlan {
    let k = key(env.execution_id, last.attempt);
    let stop = format!("{k}-stop");
    if env.live {
        if env.commands.iter().any(|s| s.key == stop) {
            return RevivalPlan::Idle;
        }
        return RevivalPlan::Submit(Box::new(PlannedCommand {
            key: stop,
            action: CommandAction::Stop {},
            note: "stopping for its handoff",
        }));
    }
    if let Some(sent) = env.commands.iter().find(|s| s.key == k) {
        return match sent.outcome {
            SentOutcome::Pending
            | SentOutcome::Cancelled { .. }
            | SentOutcome::Succeeded { .. } => RevivalPlan::Idle,
            SentOutcome::Failed { .. } => {
                plan_retry_action(env.commands, env.config, env.now_ms, &k, || {
                    let (prompt, charter) = handoff_prompt();
                    start_handoff_action(env, prompt, charter)
                })
            }
        };
    }
    let due = last.due_ms().unwrap_or(env.now_ms);
    if env.now_ms < due {
        return RevivalPlan::HoldUntil(due);
    }
    let (prompt, charter) = handoff_prompt();
    RevivalPlan::Submit(Box::new(PlannedCommand {
        key: k,
        action: start_handoff_action(env, prompt, charter),
        note: "starting a new native session for its handoff",
    }))
}

pub(super) fn plan_auth_retry(
    env: &RevivalEnv<'_>,
    last: &Interrupted,
    native_bound: bool,
    failed_resumes: u32,
    resume_prompt: impl FnOnce() -> String,
    handoff_prompt: impl FnOnce() -> (String, Option<String>),
) -> RevivalPlan {
    let auth_prefix = format!("{}-auth-", key(env.execution_id, last.attempt));
    let tried = env
        .commands
        .iter()
        .filter(|s| s.key.starts_with(&auth_prefix))
        .count();
    let last_try = env
        .commands
        .iter()
        .filter(|s| s.key.starts_with(&auth_prefix))
        .map(|s| s.created_at_ms)
        .max();
    if env.now_ms < auth_retry_due(env.config, last.at_ms, last_try) {
        return RevivalPlan::Idle;
    }
    let retry_key = format!("{auth_prefix}{}", tried.saturating_add(1));
    match auth_retry_action(env.live, native_bound, failed_resumes) {
        AuthRetry::Input => RevivalPlan::Submit(Box::new(PlannedCommand {
            key: retry_key,
            action: CommandAction::Input {
                text: input_text_for(last),
                tags: Vec::new(),
            },
            note: "retrying the expired login",
        })),
        AuthRetry::Resume => RevivalPlan::Submit(Box::new(PlannedCommand {
            key: retry_key,
            action: CommandAction::Resume {
                prompt: Some(resume_prompt()),
                model: None,
            },
            note: "resuming its native session to retry the expired login",
        })),
        AuthRetry::Handoff => plan_handoff(env, last, handoff_prompt),
    }
}
