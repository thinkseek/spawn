//! What a contracted task's worker reads beside its stub: its context pack
//! ([`ContextPack`], the one serializer a remote delivery's archive uses
//! too) written under `.spawn/context/`: its contract's canonical bytes as
//! `contract.json`, its bundle as `bundle.json`, every record the contract
//! names (its own, its bundle, its protected lists) and its bundle names
//! (facts, decisions, protected lists) as `records/<hex>.json`, and
//! `manifest.json`, under `.spawn/`, which is
//! never committed. The worker reads files; it never needs the database.
//!
//! They are written for one task at a time, the one whose text is about to
//! be sent ([`super::before_send`]), right before it goes, into the
//! workspace where it is mounted ([`super::mounts`]): a queued task never
//! writes over the files of the task its worker holds. A workspace a start
//! or a resume mounts is written by the Bridge's start hook, after the
//! mount and before the engine is launched, for the task the start carries
//! out ([`super::start_hook::ContextStartHook`]); every pass writes them again
//! for the one task each worker holds (delivered, or sent back):
//! [`materialize_contexts`]. Every record must be had: the contract is
//! checked against its recorded digest, and a record the context store does
//! not hold fails the write (the delivery waits, or the start fails), never
//! a file left out.
//!
//! The same pass unpins the records of closed tasks
//! ([`sweep_pins`]): a pin with no open task behind it, older than
//! [`PIN_GRACE`] (so a task assigned after this pass read its rows keeps
//! its fresh pin), goes, and its records may be evicted and rebuilt from
//! the log.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use spawn_core::coord::{Invariant, RECORD_CAP, Sha256};
use spawn_core::mission::TaskState;
use spawn_host::tree_path::TreePath;
use spawn_postgres::{HeldContract, PostgresStore};

use super::context_pack::ContextPack;
use super::mounts::Mounts;
use super::rows::TaskRow;
use super::stub::CONTEXT_DIR;
use super::work::Work;
use crate::coord_cli::cas::ContextCas;

/// How old a pin with no open task must be before it goes.
pub(crate) const PIN_GRACE: Duration = Duration::from_mins(10);

/// Where the context store of the host whose workspaces are under `root`
/// is: the D6 store the host's settings name (`SPAWN_D6_CAS_DIR`, else
/// `<root>/.d6/cas`). The path alone, whether or not a store is there.
pub(crate) fn context_dir(root: &Path) -> Result<PathBuf, String> {
    Ok(crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root))
}

/// The context store of the host whose workspaces are under `root`.
pub(crate) fn context_store(root: &Path) -> Result<ContextCas, String> {
    let dir = context_dir(root)?;
    ContextCas::open(&dir).map_err(|error| format!("the context store: {error}"))
}

/// Write the context of the one contracted task each worker of `mounts`
/// holds ([`write_held`]), from the host's context store, then unpin
/// closed tasks' records ([`sweep_pins`]). Returns log lines, of failures
/// and unpins only.
pub(crate) fn materialize_contexts(
    store: Option<&PostgresStore>,
    work: &Work,
    mounts: &Mounts,
) -> Vec<String> {
    let cas = context_store(mounts.root());
    let mut lines = write_held(store, work, mounts, cas.as_ref().map_err(String::as_str));
    match &cas {
        Ok(cas) => lines.extend(sweep_pins(cas, &work.tasks, SystemTime::now())),
        Err(error) if work.tasks.iter().any(|task| task.contract.is_some()) => {
            lines.push(format!("deliver: {error}"));
        }
        Err(_) => {}
    }
    lines
}

/// Write the context of the one contracted task each worker of `mounts`
/// holds (delivered, or sent back) into its workspace, where it is
/// mounted, from `cas` ([`materialize`]): never a queued task's. A worker
/// that holds more than one is left alone, and said. Returns log lines, of
/// failures only.
pub(crate) fn write_held(
    store: Option<&PostgresStore>,
    work: &Work,
    mounts: &Mounts,
    cas: Result<&ContextCas, &str>,
) -> Vec<String> {
    let mut held: BTreeMap<&str, Vec<&TaskRow>> = BTreeMap::new();
    for task in work.tasks.iter().filter(|task| {
        task.contract.is_some() && matches!(task.state, TaskState::Delivered | TaskState::Revise)
    }) {
        held.entry(task.agent_id.as_str()).or_default().push(task);
    }
    let mut lines = Vec::new();
    for (agent, tasks) in held {
        let Some(workspace) = mounts.dir(agent) else {
            continue;
        };
        let [task] = tasks.as_slice() else {
            let ids: Vec<String> = tasks.iter().map(|task| format!("#{}", task.id)).collect();
            lines.push(format!(
                "deliver: {agent} holds contracted tasks {}: no context written",
                ids.join(", ")
            ));
            continue;
        };
        let written = cas
            .map_err(str::to_string)
            .and_then(|cas| materialize(&workspace, task, cas, store));
        if let Err(error) = written {
            lines.push(format!("deliver: task #{} context: {error}", task.id));
        }
    }
    lines
}

/// The digests a contract names whose records a worker may read: its
/// bundle and its protected lists.
pub(crate) fn referenced(held: &HeldContract) -> Vec<Sha256> {
    let mut digests = vec![held.contract.context.bundle];
    for invariant in &held.contract.invariants {
        if let Invariant::ProtectedPathsUntouched { list } = invariant {
            digests.push(*list);
        }
    }
    digests
}

/// Write `task`'s context into `workspace` from `cas`
/// ([`materialize_held`]); nothing for a brief-only task.
pub(crate) fn materialize(
    workspace: &Path,
    task: &TaskRow,
    cas: &ContextCas,
    store: Option<&PostgresStore>,
) -> Result<(), String> {
    let Some(held) = &task.contract else {
        return Ok(());
    };
    materialize_held(workspace, task.id, held, cas, store)
}

/// Write the context of task `task`, held under `held`, into `workspace`:
/// its pack ([`ContextPack::contracted`]: the contract, checked against its
/// recorded digest first, and each record it names, from `cas`), every
/// entry under [`CONTEXT_DIR`]. A record `cas` does not hold is an error,
/// and nothing is written: nothing is sent that names a file the worker
/// cannot read.
pub(crate) fn materialize_held(
    workspace: &Path,
    task: i64,
    held: &HeldContract,
    cas: &ContextCas,
    store: Option<&PostgresStore>,
) -> Result<(), String> {
    let pack = ContextPack::contracted(task, held, cas, store)?;
    for (name, bytes) in pack.entries() {
        write_if_changed(workspace, &format!("{CONTEXT_DIR}/{name}"), &bytes)?;
    }
    Ok(())
}

/// Refused unless `held` is task `task`'s recorded contract and `cas`
/// holds every record it names: what a delivery whose workspace is not
/// mounted yet is checked for before it is sent, so a record missing holds
/// it at once, not at its start.
pub(crate) fn verify_records_present(
    task: i64,
    held: &HeldContract,
    cas: &ContextCas,
    store: Option<&PostgresStore>,
) -> Result<(), String> {
    ContextPack::contracted(task, held, cas, store).map(drop)
}

/// Write `bytes` as `relative` under `workspace` unless it already holds
/// them, inside the workspace only, never through a symlink.
fn write_if_changed(workspace: &Path, relative: &str, bytes: &[u8]) -> Result<(), String> {
    let path = TreePath::from(relative);
    let limit = u64::try_from(RECORD_CAP + 1).unwrap_or(u64::MAX);
    if let Ok(Some((existing, _, _))) =
        spawn_host::agent_files::read_regular(workspace, &path, limit)
        && existing == bytes
    {
        return Ok(());
    }
    spawn_host::agent_files::replace_with(workspace, &path, bytes)
        .map_err(|error| format!("write {relative}: {error}"))
}

/// Whether `task` is open, as `spawn_coord_task_open` reads it: in flight,
/// or accepted on a gated mission (a gate still lands it).
fn open(task: &TaskRow) -> bool {
    match task.state {
        TaskState::Assigned
        | TaskState::Delivered
        | TaskState::Reported
        | TaskState::Revise
        | TaskState::Landing => true,
        TaskState::Accepted => task.gated,
        TaskState::Cancelled | TaskState::Landed => false,
    }
}

/// Unpin the records of every task with a pin and no open row in
/// `tasks`, pinned at least [`PIN_GRACE`] before `now`. Returns a line per
/// task unpinned, or per failure.
pub(crate) fn sweep_pins(cas: &ContextCas, tasks: &[TaskRow], now: SystemTime) -> Vec<String> {
    let pinned = match cas.pinned_tasks() {
        Ok(pinned) => pinned,
        Err(error) => return vec![format!("deliver: context pins: {error}")],
    };
    let mut lines = Vec::new();
    for (task, written) in pinned {
        let aged = now
            .duration_since(written)
            .is_ok_and(|age| age >= PIN_GRACE);
        if !aged || tasks.iter().any(|row| row.id == task && open(row)) {
            continue;
        }
        lines.push(match cas.unpin_task(task) {
            Ok(()) => format!("deliver: task #{task} is closed: its context records are unpinned"),
            Err(error) => format!("deliver: {error}"),
        });
    }
    lines
}
