//! An execution's files: its transcript, its exit status and the signal
//! that killed it, the watch over them, and what its end leaves due.

use std::collections::BTreeMap;

use super::active::Active;
use super::archive_state::EndedArchive;
use super::view::SessionView;
use crate::id::{AgentId, ExecutionId, SessionId, WorkspaceId};
use crate::port::FileWatch;
use crate::transcripts::ArchiveProgress;

/// An execution that ended, as the log says: its files are no longer
/// watched, and with an archive it is copied on the next pass and recorded
/// as ended ([`Bridge::archive_ended`](super::state::Bridge::archive_ended)), on every pass until the copy is
/// made, however it ended (an end that already put it there keeps its
/// own).
pub(super) fn ended(
    watch: Option<&dyn FileWatch>,
    archives: Option<&std::sync::Mutex<BTreeMap<(AgentId, String), EndedArchive>>>,
    view: &SessionView,
    session: &SessionId,
    active: &Active,
) {
    if let Some(watch) = watch {
        watch.unwatch(&watch_key(&active.execution_id));
    }
    let (Some(list), Some(native)) = (archives, view.native.clone()) else {
        return;
    };
    let progress = ArchiveProgress {
        agent: view.agent_id.clone(),
        native: native.clone(),
        session: session.clone(),
        execution: active.execution_id.clone(),
        workspace: active.workspace.clone(),
        live: false,
        known_ms: i64::MIN,
        archived: active.follow.archiving.archived,
        behind_ms: active.follow.archiving.behind_ms,
    };
    list.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry((view.agent_id.clone(), native))
        .or_insert(EndedArchive {
            progress,
            error: None,
            written: None,
        });
}

/// What a record says is behind: a transcript never known (no read of it
/// succeeded) of an execution that ended is taken as lacking everything,
/// since no later read will tell (a live one says so by its `known_ms`).
pub(super) fn unknown_behind(
    behind_ms: Option<i64>,
    known_ms: Option<i64>,
    live: bool,
) -> Option<i64> {
    if known_ms.is_none() && !live {
        return Some(behind_ms.unwrap_or(i64::MIN));
    }
    behind_ms
}

/// Where Claude Code writes the transcript of `native` for an engine started
/// in `workspace`: its projects directory, one directory per working
/// directory with every character but ASCII letters and digits replaced by
/// `-`, one file per session.
pub fn transcript_path(projects: &str, workspace: &WorkspaceId, native: &str) -> String {
    let directory: String = workspace
        .path()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!(
        "{}/{directory}/{native}.jsonl",
        projects.trim_end_matches('/')
    )
}

/// The watch key of an execution's files.
pub(super) fn watch_key(execution: &ExecutionId) -> String {
    format!("execution:{execution}")
}

/// Where the runner writes the engine's exit status. `.spawn/` is never
/// committed.
pub(super) fn exit_file(active: &Active) -> String {
    format!(
        "{}/.spawn/exit-{}",
        active.workspace.path(),
        active.execution_id
    )
}

/// Where the runner notes the signal that killed the engine, beside the
/// exit status ([`exit_file`]): the status of a program the OS killed is
/// empty, and a kill without its signal cannot be told from a clean exit.
pub(super) fn signal_file(active: &Active) -> String {
    format!("{}.signal", exit_file(active))
}
