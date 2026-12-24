//! An execution's files: its transcript, its exit status and the signal

use std::collections::BTreeMap;

use super::active::Active;
use super::archive_state::EndedArchive;
use super::view::SessionView;
use crate::id::{AgentId, ExecutionId, SessionId, WorkspaceId};
use crate::port::FileWatch;
use crate::transcripts::ArchiveProgress;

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

pub(super) fn watch_key(execution: &ExecutionId) -> String {
    format!("execution:{execution}")
}

pub(super) fn exit_file(active: &Active) -> String {
    format!(
        "{}/.spawn/exit-{}",
        active.workspace.path(),
        active.execution_id
    )
}

pub(super) fn signal_file(active: &Active) -> String {
    format!("{}.signal", exit_file(active))
}

pub(super) fn envelope_file(active: &Active) -> String {
    format!("{}.envelope", exit_file(active))
}
