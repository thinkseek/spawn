//! The pure plans of a revival: its handoff, its retry after a failed
//! command, and an expired login's periodic retry.

use spawn_core::command::CommandAction;

use super::Path;
use super::config::Config;
use super::one::One;
use super::records::{Interrupted, RecoverySchedule, Sent, SentOutcome};
use super::schedule::{auth_retry_due, bounded, key, resume_due};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthRetry {
    Input,
    Resume,
    Handoff,
}

/// The way an expired login's periodic retry reaches the engine. Input works
/// only in a live execution; a stopped one takes the usual resume bounds,
/// handing off when there is no native session or resumes are spent.
pub(super) fn auth_retry_action(live: bool, native_bound: bool, failed_resumes: u32) -> AuthRetry {
    if live {
        return AuthRetry::Input;
    }
    match bounded(Path::Resume, native_bound, failed_resumes).0 {
        Path::Resume => AuthRetry::Resume,
        _ => AuthRetry::Handoff,
    }
}

/// A recovery command planned by a pass before submission.
#[derive(Debug, Clone)]
pub(crate) struct PlannedCommand {
    pub(crate) key: String,
    pub(crate) action: CommandAction,
    pub(crate) note: &'static str,
}

/// The pure decision of a revival or auth-retry planning pass.
#[derive(Debug, Clone)]
pub(crate) enum RevivalPlan {
    Idle,
    HoldUntil(i64),
    Submit(Box<PlannedCommand>),
}

/// Shared execution context needed to plan a revival or auth retry.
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
    candidate.strip_prefix(retry_prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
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

/// Plan the next `<key>-r<n>` retry after a failed revival command, preserving
/// `build_action` so a failed handoff `Start` retries as `Start` rather than `Resume`.
pub(super) fn plan_retry_action(
    commands: &[Sent],
    config: &Config,
    now_ms: i64,
    key: &str,
    build_action: impl FnOnce() -> CommandAction,
) -> RevivalPlan {
    let retry_prefix = format!("{key}-r");
    let retries: Vec<&Sent> = commands
        .iter()
        .filter(|sent| is_retry_key(&sent.key, &retry_prefix))
        .collect();
    if retries.iter().any(|sent| !sent.outcome.is_failed()) {
        return RevivalPlan::Idle;
    }
    let failures = u32::try_from(retries.len())
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    let failed_at = commands
        .iter()
        .filter(|sent| sent.key == key || is_retry_key(&sent.key, &retry_prefix))
        .filter_map(|sent| sent.outcome.finished_at_ms())
        .max()
        .unwrap_or(now_ms);
    let due = resume_due(config.resume_backoff, failures, Some(failed_at), now_ms);
    if now_ms < due {
        return RevivalPlan::HoldUntil(due);
    }
    let next = format!("{key}-r{}", retries.len().saturating_add(1));
    RevivalPlan::Submit(Box::new(PlannedCommand {
        key: next,
        action: build_action(),
        note: "retrying a failed revival",
    }))
}

/// Plan a handoff: stop a live execution first, or start (and retry on
/// failure as `CommandAction::Start`) a new native session once stopped.
pub(super) fn plan_handoff(
    env: &RevivalEnv<'_>,
    last: &Interrupted,
    handoff_prompt: impl FnOnce() -> (String, Option<String>),
) -> RevivalPlan {
    let key = key(env.execution_id, last.attempt);
    let stop = format!("{key}-stop");
    if env.live {
        if env.commands.iter().any(|sent| sent.key == stop) {
            return RevivalPlan::Idle;
        }
        return RevivalPlan::Submit(Box::new(PlannedCommand {
            key: stop,
            action: CommandAction::Stop {},
            note: "stopping for its handoff",
        }));
    }
    if let Some(sent) = env.commands.iter().find(|sent| sent.key == key) {
        return match sent.outcome {
            SentOutcome::Pending
            | SentOutcome::Cancelled { .. }
            | SentOutcome::Succeeded { .. } => RevivalPlan::Idle,
            SentOutcome::Failed { .. } => {
                plan_retry_action(env.commands, env.config, env.now_ms, &key, || {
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
        key,
        action: start_handoff_action(env, prompt, charter),
        note: "starting a new native session for its handoff",
    }))
}

/// Plan one periodic retry of an expired login while the credentials file
/// holds. `resume_prompt` words a resume (the supervisor's ends with the
/// cluster's capacity, `revive::resume_prompt`), `handoff_prompt` a
/// handoff; each is called only for its own way back.
pub(super) fn plan_auth_retry(
    env: &RevivalEnv<'_>,
    last: &Interrupted,
    native_bound: bool,
    failed_resumes: u32,
    resume_prompt: impl FnOnce() -> String,
    handoff_prompt: impl FnOnce() -> (String, Option<String>),
) -> RevivalPlan {
    let prefix = key(env.execution_id, last.attempt);
    let auth_prefix = format!("{prefix}-auth-");
    let tried = env
        .commands
        .iter()
        .filter(|sent| sent.key.starts_with(&auth_prefix))
        .count();
    let last_try = env
        .commands
        .iter()
        .filter(|sent| sent.key.starts_with(&auth_prefix))
        .map(|sent| sent.created_at_ms)
        .max();
    let due = auth_retry_due(env.config, last.at_ms, last_try);
    if env.now_ms < due {
        return RevivalPlan::Idle;
    }
    let retry_key = format!("{auth_prefix}{}", tried.saturating_add(1));
    match auth_retry_action(env.live, native_bound, failed_resumes) {
        AuthRetry::Input => RevivalPlan::Submit(Box::new(PlannedCommand {
            key: retry_key,
            action: CommandAction::Input {
                text: One::input_text(last),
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
