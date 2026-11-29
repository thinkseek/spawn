//! A delivered task's report: the delivery's mark in the workspace, the
//! report file's safe inspection, and its collection ([`collect_reports`]).

use std::path::Path;

use spawn_core::mission::TaskState;
use spawn_host::tree_path::TreePath;
use spawn_postgres::PostgresStore;

use super::REPORT;
use super::rows::TaskRow;
use super::unfinished;
use super::unfinished_note::refuse_unfinished;
use super::work::Work;
use crate::dispatch::{Facts, Order};

/// Where collected reports are kept, relative to the workspace.
const KEPT_REPORTS: &str = ".spawn/reports";

/// Where delivery leaves one empty file per delivery it sends, named by the
/// delivery's key, relative to the workspace ([`mark_delivery`]).
const DELIVERY_MARKS: &str = ".spawn/deliveries";

/// Move a collected report to `.spawn/reports/task-<id>.md` under the
/// workspace, or delete it if it cannot be moved, so the next task starts
/// clean. Both inside the workspace only, never through a symlink
/// ([`spawn_host::agent_files`]).
pub(super) fn put_aside(workspace: &Path, task: i64) {
    use spawn_host::agent_files::{remove, rename_within};
    let report = TreePath::from(REPORT);
    let kept = TreePath::from(format!("{KEPT_REPORTS}/task-{task}.md").as_str());
    if rename_within(workspace, &report, &kept).is_err() {
        let _ = remove(workspace, &report);
    }
}

/// The mark of the delivery `key`, relative to the workspace.
pub(super) fn delivery_mark(key: &str) -> TreePath {
    TreePath::from(format!("{DELIVERY_MARKS}/{key}").as_str())
}

/// Mark in the worker's workspace under `root` that `order`, which carries
/// a task, is about to be sent: an empty file named by the delivery's key
/// (a retry's too), written once (a delivery planned or tried again keeps
/// its first mark). Its
/// modification time is set by the clock of the filesystem the worker writes
/// its report on, so [`inspect_report`] compares two times of one clock and
/// never a file's time with the database's.
///
/// A worker with no workspace yet gets no mark: the start or resume that
/// delivers the task mounts a fresh one, with no report in it.
pub(crate) fn mark_delivery(root: &Path, order: &Order) -> Result<(), String> {
    let workspace = root.join(&order.agent_id);
    if order.task.is_none() || !workspace.is_dir() {
        return Ok(());
    }
    // Made inside the workspace only: no directory or mark is followed
    // through a symlink the agent put there. One already there stays.
    let key = order.key.split("-retry-").next().unwrap_or(&order.key);
    let mark = delivery_mark(key);
    spawn_host::agent_files::create_new(&workspace, &mark)
        .map(|_| ())
        .map_err(|error| format!("mark {}: {error}", workspace.join(mark.as_path()).display()))
}

/// The most of a report [`inspect_report`] reads.
const REPORT_LIMIT: u64 = 1 << 20;

/// What the filesystem says about a delivered task's report. This is a
/// read-only operator diagnostic; in particular an absent report is not a
/// database event and is never recorded once per dispatcher pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReportStatus {
    Absent,
    Unreadable,
    OlderThanDelivery,
    Empty,
    Draft,
    Collectible,
}

impl ReportStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "report absent",
            Self::Unreadable => "report unreadable or not a regular file",
            Self::OlderThanDelivery => "report older than delivery mark",
            Self::Empty => "report empty",
            Self::Draft => "draft markers present",
            Self::Collectible => "collectible",
        }
    }
}

pub(super) enum InspectedReport {
    Absent,
    Unreadable,
    OlderThanDelivery,
    Empty,
    Draft {
        text: String,
        markers: Vec<unfinished::Marker>,
    },
    Collectible(String),
}

impl InspectedReport {
    fn status(&self) -> ReportStatus {
        match self {
            Self::Absent => ReportStatus::Absent,
            Self::Unreadable => ReportStatus::Unreadable,
            Self::OlderThanDelivery => ReportStatus::OlderThanDelivery,
            Self::Empty => ReportStatus::Empty,
            Self::Draft { .. } => ReportStatus::Draft,
            Self::Collectible(_) => ReportStatus::Collectible,
        }
    }

    #[cfg(test)]
    pub(super) fn into_text(self) -> Option<String> {
        match self {
            Self::Empty => Some(String::new()),
            Self::Draft { text, .. } | Self::Collectible(text) => Some(text),
            Self::Absent | Self::Unreadable | Self::OlderThanDelivery => None,
        }
    }
}

/// The report in `workspace` written for the delivery `key`, if there is
/// one: written at or after the delivery's mark, by the same filesystem
/// clock. Without a mark the workspace was mounted after the delivery was
/// sent (a start or resume mounts a fresh one), so everything in it is
/// newer. The agent writes both files, so each is opened the safe way
/// ([`spawn_host::agent_files`]): a symlink is not followed, a FIFO is not
/// waited on, the times are the opened files' own, and at most
/// [`REPORT_LIMIT`] bytes are read. A report that cannot be read that way
/// is never new.
///
/// Inspected once for both collection and operator diagnostics, scanning
/// [`unfinished::markers`] at most once so collection reuses the parsed markers.
pub(super) fn inspect_report(workspace: &Path, key: &str) -> InspectedReport {
    use spawn_host::agent_files::{open_regular, read_regular};
    let (bytes, metadata, _) = match read_regular(workspace, &TreePath::from(REPORT), REPORT_LIMIT)
    {
        Ok(Some(report)) => report,
        Ok(None) => return InspectedReport::Absent,
        Err(_) => return InspectedReport::Unreadable,
    };
    let Ok(written) = metadata.modified() else {
        return InspectedReport::Unreadable;
    };
    let sent = match open_regular(workspace, &delivery_mark(key)) {
        Ok(None) => None,
        Ok(Some(mark)) => match mark.metadata.modified() {
            Ok(modified) => Some(modified),
            Err(_) => return InspectedReport::Unreadable,
        },
        Err(_) => return InspectedReport::Unreadable,
    };
    if sent.is_some_and(|sent| written < sent) {
        return InspectedReport::OlderThanDelivery;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return InspectedReport::Unreadable;
    };
    if text.trim().is_empty() {
        return InspectedReport::Empty;
    }
    let markers = unfinished::markers(&text);
    if markers.is_empty() {
        InspectedReport::Collectible(text)
    } else {
        InspectedReport::Draft { text, markers }
    }
}

/// The report's filesystem state for `spawn mission show`, using exactly the
/// same safe opens, delivery-mark comparison and draft rules as collection.
pub(crate) fn report_status(workspace: &Path, key: &str) -> ReportStatus {
    inspect_report(workspace, key).status()
}

/// Collect the reports of delivered tasks whose worker's turn stopped at an
/// idle prompt, judged waiting, completed or blocked alike: the report
/// contract asks for one when the task is done or the worker cannot go on.
/// Returns log lines. The file is moved to `.spawn/reports/task-<id>.md`.
/// The facts of `task`'s worker when a report of it may be collected now
/// ([`Facts::report_due`]): the turn that wrote it has ended in the log,
/// after its checkpoint, which the report then names.
pub(super) fn report_due<'a>(task: &TaskRow, rows: &'a [Facts]) -> Option<&'a Facts> {
    rows.iter()
        .find(|facts| facts.session_id == task.session_id)
        .filter(|facts| facts.report_due())
}

/// A report with a mark of a draft ([`unfinished::markers`]) is not taken
/// ([`refuse_unfinished`]). `now_ms` is this host's clock, for the wait
/// before a note refused untyped goes again.
pub(crate) fn collect_reports(
    store: &PostgresStore,
    work: &Work,
    rows: &[Facts],
    root: &Path,
    now_ms: i64,
) -> Vec<String> {
    let mut lines = Vec::new();
    for task in work
        .tasks
        .iter()
        .filter(|task| task.state == TaskState::Delivered)
    {
        let Some(facts) = report_due(task, rows) else {
            continue;
        };
        let workspace = root.join(&task.agent_id);
        let key = task.delivery_key();
        match inspect_report(&workspace, &key) {
            InspectedReport::Absent
            | InspectedReport::Unreadable
            | InspectedReport::OlderThanDelivery
            | InspectedReport::Empty => {}
            InspectedReport::Draft { text, markers } => {
                match refuse_unfinished(store, task, facts, &text, &markers, &work.waits, now_ms) {
                    Ok(line) => lines.extend(line),
                    Err(error) => lines.push(format!(
                        "deliver: task #{} unfinished report: {error}",
                        task.id
                    )),
                }
            }
            InspectedReport::Collectible(report) => {
                match store.task_reported_with(task.id, report.trim(), facts.checkpoint.as_deref())
                {
                    Ok(true) => {
                        let default_repo = crate::config::env_value("SPAWN_GIT_REPO")
                            .map(std::path::PathBuf::from);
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
                        put_aside(&workspace, task.id);
                        let _ = spawn_host::agent_files::remove(&workspace, &delivery_mark(&key));
                        lines.push(format!("deliver: task #{} reported", task.id));
                    }
                    Ok(false) => {}
                    Err(error) => lines.push(format!("deliver: task #{} report: {error}", task.id)),
                }
            }
        }
    }
    lines
}
