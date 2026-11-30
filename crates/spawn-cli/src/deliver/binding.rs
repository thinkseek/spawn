//! Which contracted task a command carries out, and whether its text was
//! rendered under the contract that task holds now.
//!
//! A command's key names its task ([`launched`]): a delivery or a restart
//! does; any other command (a lost execution's recovery, the liveness
//! loop's revival) works on whatever contracted task its session holds. A
//! text names the contract it was rendered under in its first line only
//! ([`claimed_binding`]); [`check`] holds it to the contract the task holds
//! now. The liveness loop opens a contracted session's start or resume with
//! that line and where the context is ([`under_held_contract`]), so a
//! revival queued under an earlier revision fails at its start as a
//! delivery does.

use spawn_core::command::CommandAction;
use spawn_core::id::CommandId;
use spawn_postgres::{HeldContract, PostgresStore};

use super::REPORT;
use super::attempts::delivery_of;
use super::stub::{CONTRACT_FILE, HANDOFF, binding, claimed_binding};

/// What a command carries out, by its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Launched {
    /// A task's delivery (`deliver-<task>-<revision>`, a retry of it, or a
    /// deploy's extra attempt) or its restart (`restart-<task>-<n>`): its
    /// text was rendered for that task, under the contract it names.
    Task(i64),
    /// Any other (a lost execution's recovery, `dispatch-resume-<id>`, the
    /// liveness loop's `recover-…`): it works on whatever contracted task
    /// its session holds.
    Session,
}

/// Whether `text` is one or more ASCII digits.
fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The task a delivery's command key names: `deliver-<task>-<revision>`,
/// a retry of it (`-retry-<n>`) or a deploy's extra attempt at it
/// (`-moved-<event>`); none for any other key.
pub(crate) fn delivered_task(key: &str) -> Option<i64> {
    let delivery = match key.rsplit_once("-moved-") {
        Some((delivery, event)) if digits(event) => delivery,
        Some(_) => return None,
        None => key,
    };
    delivery_of(delivery).map(|(task, _)| task)
}

/// The task a restart's resume key names: `restart-<task>-<n>`.
fn restarted_task(key: &str) -> Option<i64> {
    let (task, n) = key.strip_prefix("restart-")?.split_once('-')?;
    if !digits(task) || !digits(n) {
        return None;
    }
    task.parse().ok()
}

/// What the command keyed `key` carries out.
pub(crate) fn launched(key: &str) -> Launched {
    delivered_task(key)
        .or_else(|| restarted_task(key))
        .map_or(Launched::Session, Launched::Task)
}

/// Refused unless `text`, command `command`'s, was rendered under `held`,
/// the contract task `task` holds now: its first line is exactly that
/// contract's binding.
pub(crate) fn check(
    command: CommandId,
    text: Option<&str>,
    task: i64,
    held: &HeldContract,
) -> Result<(), String> {
    let line = binding(task, held.contract.mission, held);
    if text.and_then(claimed_binding) == Some(line.as_str()) {
        return Ok(());
    }
    Err(format!(
        "command {command} was rendered under another contract than task #{task}'s latest \
         (revision {}, {}), or none: nothing is written, and it is not sent on",
        held.revision, held.digest
    ))
}

/// What opens a revival's text for a worker holding task `task` under
/// `held`: its binding, alone on the first line, then where its context is
/// and how it hands off.
pub(crate) fn revival_header(task: i64, held: &HeldContract) -> String {
    format!(
        "{}\nYour context was written again before this engine started: read `{CONTRACT_FILE}` \
         before you go on (its sha256 is that digest); it is the task. When it is done, hand off \
         through `{HANDOFF}` as it says, never `{REPORT}`.",
        binding(task, held.contract.mission, held)
    )
}

/// `action`, a revival the liveness loop starts in `session`, opened with
/// [`revival_header`] when the session holds one contracted task
/// ([`opened`]: never over a text that already claims a binding); as it is
/// otherwise (no contracted task, or several, which its start refuses).
///
/// # Errors
///
/// The session's tasks or contract could not be read.
pub(crate) fn under_held_contract(
    store: &PostgresStore,
    session: &str,
    action: CommandAction,
) -> Result<CommandAction, String> {
    if !matches!(
        action,
        CommandAction::Start { .. } | CommandAction::Resume { .. }
    ) {
        return Ok(action);
    }
    let tasks = store
        .contracted_tasks_held(session)
        .map_err(|error| format!("the tasks {session} holds: {error}"))?;
    let [task] = tasks.as_slice() else {
        return Ok(action);
    };
    let Some(held) = store
        .task_contract_held(*task)
        .map_err(|error| format!("task #{task}'s contract: {error}"))?
    else {
        return Ok(action);
    };
    Ok(opened(action, &revival_header(*task, &held)))
}

/// `action`, a start or a resume, opened with `header` (a revival header,
/// whose first line is a binding), unless its text already claims a binding
/// ([`claimed_binding`]): a contracted task's stub, or a text opened before
/// (a liveness-loop restart revived again). Never two bindings, so a
/// stub's start stays within its bound however often it is revived; the
/// start hook holds the binding it has to the contract held now.
pub(crate) fn opened(mut action: CommandAction, header: &str) -> CommandAction {
    match &mut action {
        CommandAction::Start { prompt, .. } if claimed_binding(prompt).is_none() => {
            *prompt = format!("{header}\n\n{prompt}");
        }
        CommandAction::Resume { prompt, .. }
            if prompt.as_deref().and_then(claimed_binding).is_none() =>
        {
            let rest = prompt
                .take()
                .map_or_else(String::new, |text| format!("\n\n{text}"));
            *prompt = Some(format!("{header}{rest}"));
        }
        _ => {}
    }
    action
}
