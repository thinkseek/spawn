//! The Bridge's workspace hook ([`ContextStartHook`]): in the workspace a
//! trusted start, resume or delivery's input meets, before its engine is
//! launched or its text typed, the context of the contracted task it
//! carries out is written from the host's context store, or the command
//! fails and nothing is launched or typed.
//!
//! Trusted are Spawn's own loops that deliver and revive work: the
//! dispatcher and the liveness loop. What a command carries out is read
//! from its key ([`launched`]) and its text must have been rendered under
//! the contract its task holds now ([`check`]):
//!
//! - a delivery or a restart names its task, and its text's first line is
//!   that contract's binding (a start queued under an earlier revision, or
//!   brief-only before a first contract came, would otherwise launch a
//!   prompt naming another contract than the files beside it);
//! - any other start or resume (a lost execution's recovery, the liveness
//!   loop's revival) works on the one contracted task its session holds:
//!   a text that claims a binding must claim that contract's, and one that
//!   claims none gets that contract's files to read;
//! - a delivery typed into a live worker is held to the same binding when
//!   it is typed, not only when it was queued: a revision committed while
//!   it waited fails it, and nothing is typed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use spawn_core::command::{Claimed, CommandAction};
use spawn_core::port::StartWorkspaceHook;
use spawn_postgres::{HeldContract, PostgresStore};

use super::before_send::text_of;
use super::binding::{Launched, check, launched};
use super::context_files::materialize_held;
use super::stub::claimed_binding;
use crate::coord_store::cas::ContextCas;

/// The Bridge's workspace hook ([`StartWorkspaceHook`]) for the commands
/// of `trusted` logins: the context of the contracted task a start, a
/// resume or a delivery's input carries out ([`Launched`]) written into the
/// workspace it meets ([`materialize_held`]); a text rendered under another
/// contract, a store that cannot be opened, a record it lacks or a write
/// that fails fails the command. Another login's command, and a brief-only
/// task's, need nothing.
pub(crate) struct ContextStartHook {
    store: Arc<PostgresStore>,
    cas_dir: PathBuf,
    trusted: &'static [&'static str],
}

/// The workspace hook of the host whose context store is at `cas_dir`,
/// reading commands and contracts from `store`, for the commands of the
/// `trusted` logins (the dispatcher's and the liveness loop's).
pub(crate) const fn context_start_hook(
    store: Arc<PostgresStore>,
    cas_dir: PathBuf,
    trusted: &'static [&'static str],
) -> ContextStartHook {
    ContextStartHook {
        store,
        cas_dir,
        trusted,
    }
}

impl ContextStartHook {
    /// Task `task`'s latest contract, if it has one.
    fn held(&self, task: i64) -> Result<Option<HeldContract>, String> {
        self.store
            .task_contract_held(task)
            .map_err(|error| format!("task #{task}'s contract: {error}"))
    }

    /// Whether `claimed` is a command of a trusted login.
    fn trusts(&self, claimed: &Claimed) -> bool {
        self.trusted.contains(&claimed.principal.as_str())
    }

    /// What `claimed` carries out, by its key.
    fn launched(&self, claimed: &Claimed) -> Result<Launched, String> {
        let key = self
            .store
            .command_idempotency_key(claimed.command_id)
            .map_err(|error| format!("the key of command {}: {error}", claimed.command_id))?;
        Ok(key.as_deref().map_or(Launched::Session, launched))
    }

    /// The contracted task the trusted start or resume `claimed`, whose
    /// text is `text`, carries out, and its contract; none when it carries
    /// out none.
    fn started(
        &self,
        claimed: &Claimed,
        text: Option<&str>,
    ) -> Result<Option<(i64, HeldContract)>, String> {
        match self.launched(claimed)? {
            Launched::Task(task) => {
                let Some(held) = self.held(task)? else {
                    return Ok(None);
                };
                check(claimed.command_id, text, task, &held)?;
                Ok(Some((task, held)))
            }
            Launched::Session => {
                let session = claimed.session_id.as_str();
                let tasks = self
                    .store
                    .contracted_tasks_held(session)
                    .map_err(|error| format!("the tasks {session} holds: {error}"))?;
                let task = match tasks.as_slice() {
                    [] => return Ok(None),
                    [task] => *task,
                    many => {
                        return Err(format!(
                            "{session} holds contracted tasks {many:?}: no context is written, \
                             and it does not start"
                        ));
                    }
                };
                let Some(held) = self.held(task)? else {
                    return Ok(None);
                };
                if text.and_then(claimed_binding).is_some() {
                    check(claimed.command_id, text, task, &held)?;
                }
                Ok(Some((task, held)))
            }
        }
    }

    /// Write task `task`'s context under `held` into `workspace`.
    fn write(&self, workspace: &Path, task: i64, held: &HeldContract) -> Result<(), String> {
        let cas = ContextCas::open(&self.cas_dir)
            .map_err(|error| format!("task #{task}'s context store: {error}"))?;
        materialize_held(workspace, task, held, &cas, Some(self.store.as_ref()))
            .map_err(|error| format!("task #{task}'s context is not written: {error}"))
    }
}

/// The text `claimed` carries.
fn text(claimed: &Claimed) -> Result<Option<String>, String> {
    let action: CommandAction = claimed
        .action()
        .map_err(|error| format!("command {}'s action: {error}", claimed.command_id))?;
    Ok(text_of(&action).map(str::to_string))
}

impl StartWorkspaceHook for ContextStartHook {
    fn before_launch(&self, claimed: &Claimed, workspace: &Path) -> Result<(), String> {
        if !self.trusts(claimed) {
            return Ok(());
        }
        let text = text(claimed)?;
        let Some((task, held)) = self.started(claimed, text.as_deref())? else {
            return Ok(());
        };
        self.write(workspace, task, &held)
    }

    fn before_input(&self, claimed: &Claimed, workspace: &Path) -> Result<(), String> {
        // Only a delivery is a contracted task's text; a nudge or a note
        // into its session carries none.
        if !self.trusts(claimed) {
            return Ok(());
        }
        let Launched::Task(task) = self.launched(claimed)? else {
            return Ok(());
        };
        let Some(held) = self.held(task)? else {
            return Ok(());
        };
        check(claimed.command_id, text(claimed)?.as_deref(), task, &held)?;
        self.write(workspace, task, &held)
    }
}
