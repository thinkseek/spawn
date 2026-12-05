//! The last step before an order that delivers a contracted task is sent
//! ([`prepare`], which the dispatcher runs on every such order): the
//! task's context written into its worker's workspace where it is mounted
//! ([`super::mounts`]), or the order held; and its text rendered again
//! within the stub's bound ([`super::prompts::contracted`]) with what the
//! steps before it added (a fork's note, a merge of main's), so no delivery
//! of a contracted task goes over [`super::stub::STUB_CAP`] or without its
//! credentials and processes lines.
//!
//! Typed into a live worker, a task needs that worker's workspace mounted:
//! nothing else writes its context before the worker reads the text, so
//! without the mount the order is held. A start or a resume whose
//! workspace is not there yet mounts it after the order is sent: the order
//! is sent only when the context store holds every record its contract
//! names ([`verify_records_present`]), and the Bridge's start hook writes
//! them into the workspace it mounted, before the engine is launched
//! ([`super::start_hook`]): a worker never starts without its context, and
//! a start whose context cannot be written fails and is retried as any
//! failed delivery is.

use spawn_core::command::CommandAction;

use spawn_postgres::PostgresStore;

use super::context_files::{materialize_held, verify_records_present};
use super::mounts::Mount;
use super::prompts::{Delivery, contracted};
use super::work::Work;
use crate::coord_store::cas::ContextCas;

/// The text of `action`, if it carries one.
pub(super) fn text_of(action: &CommandAction) -> Option<&str> {
    match action {
        CommandAction::Start { prompt, .. } => Some(prompt.as_str()),
        CommandAction::Resume { prompt, .. } => prompt.as_deref(),
        CommandAction::Input { text, .. } => Some(text.as_str()),
        _ => None,
    }
}

/// How long `action`'s text is: what the steps after this point append
/// starts there.
pub(crate) fn text_len(action: &CommandAction) -> usize {
    text_of(action).map_or(0, str::len)
}

/// Write the context of the contracted task `task` (a task of `work`),
/// which `action` delivers, into its workspace where `mount` says it is,
/// from the store `cas` opens; when it is not mounted, hold a typed task
/// and, for a start or a resume, check that store holds every record the
/// contract names. Then render `action`'s text again within the stub's
/// bound, with what was appended to it from byte `appended_from` on as a
/// note. An action of no contracted task is left as it is. An error holds
/// the delivery: its context could not be written, or would not be by its
/// start.
pub(crate) fn prepare(
    store: Option<&PostgresStore>,
    work: &Work,
    task: Option<i64>,
    action: &mut CommandAction,
    appended_from: usize,
    mount: &Mount,
    cas: impl FnOnce() -> Result<ContextCas, String>,
) -> Result<Option<String>, String> {
    let Some(task) = task.and_then(|id| work.tasks.iter().find(|task| task.id == id)) else {
        return Ok(None);
    };
    let Some(held) = &task.contract else {
        return Ok(None);
    };
    let delivery = match action {
        CommandAction::Start { .. } => Delivery::Start,
        CommandAction::Resume { .. } => Delivery::Resume,
        CommandAction::Input { .. } => Delivery::Typed,
        _ => return Ok(None),
    };
    let written = match (mount, delivery) {
        (Mount::At(workspace), _) => {
            materialize_held(workspace, task.id, held, &cas()?, store)?;
            true
        }
        (Mount::Absent, Delivery::Typed) => {
            return Err(format!(
                "{}'s workspace is mounted nowhere on this host: task #{} is typed into it only \
                 once its context can be written there",
                task.agent_id, task.id
            ));
        }
        (Mount::Absent, Delivery::Start | Delivery::Resume) => {
            verify_records_present(task.id, held, &cas()?, store)?;
            false
        }
        (Mount::Unknown, _) => false,
    };
    let appended = text_of(action)
        .and_then(|text| text.get(appended_from..))
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut notes: Vec<&str> = Vec::new();
    if !appended.is_empty() {
        notes.push(&appended);
    }
    let rendered = contracted(task, held, delivery, &notes);
    match action {
        CommandAction::Start { prompt, .. } => *prompt = rendered,
        CommandAction::Resume { prompt, .. } => *prompt = Some(rendered),
        CommandAction::Input { text, .. } => *text = rendered,
        _ => {}
    }
    Ok(written.then(|| format!("deliver: task #{} context written", task.id)))
}
