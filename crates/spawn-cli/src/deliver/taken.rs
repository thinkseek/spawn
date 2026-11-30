//! A delivery's mark in its worker's workspace, and what follows a report
//! taken, prose or a sealed handoff alike ([`taken`]): one place for both,
//! so the report and the handoff collections share them without depending
//! on each other.

use std::path::Path;

use spawn_host::tree_path::TreePath;
use spawn_postgres::PostgresStore;

use super::rows::TaskRow;

/// Where delivery leaves one empty file per delivery it sends, named by the
/// delivery's key, relative to the workspace
/// ([`mark_delivery`](super::reports::mark_delivery)).
const DELIVERY_MARKS: &str = ".spawn/deliveries";

/// The mark of the delivery `key`, relative to the workspace.
pub(super) fn delivery_mark(key: &str) -> TreePath {
    TreePath::from(format!("{DELIVERY_MARKS}/{key}").as_str())
}

/// What follows a report taken (prose or a sealed handoff): the worker's
/// HEAD preserved in the task's ref and the delivery's mark removed.
pub(super) fn taken(
    store: &PostgresStore,
    root: &Path,
    task: &TaskRow,
    key: &str,
    lines: &mut Vec<String>,
) {
    let default_repo = crate::config::env_value("SPAWN_GIT_REPO").map(std::path::PathBuf::from);
    match crate::sources::persist_task_worker_commits(
        store,
        default_repo.as_deref(),
        root,
        &task.agent_id,
        task.id,
        "head",
    ) {
        Ok(Some(sha)) => lines.push(format!(
            "deliver: task #{} preserved worker HEAD {sha} in {}",
            task.id,
            spawn_host::workspace_rules::task_head_ref(task.id, "head")
        )),
        Ok(None) => {}
        Err(error) => lines.push(format!(
            "deliver: task #{} worker HEAD preserve: {error}",
            task.id
        )),
    }
    let _ = spawn_host::agent_files::remove(&root.join(&task.agent_id), &delivery_mark(key));
}
