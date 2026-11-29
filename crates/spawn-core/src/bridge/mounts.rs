//! Mounts in flight and abandoned ([`PendingMount`], [`AbandonedMount`]),
//! and whether the log still wants a mount or still allows an unmount.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::event::{CommandStep, EventKind, GlobalPosition, NewEvent, Source};
use crate::id::{AgentId, BranchName, CommandId, ExecutionId, SessionId, WorkspaceId};
use crate::port::{EventLog, UNMOUNT_IN_USE, WorkspaceError, WorkspaceStore};

/// A workspace mount running off the Bridge thread. The worker only mounts;
/// its result is joined and recorded by the Bridge thread.
pub(super) struct PendingMount {
    pub(super) agent_id: AgentId,
    pub(super) session_id: SessionId,
    pub(super) branch: BranchName,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) handle: std::thread::JoinHandle<Result<WorkspaceId, WorkspaceError>>,
    /// Another Bridge finished the command or took over the mount. Join and
    /// release this worker's unrecorded result as soon as it finishes, freeing
    /// its bounded slot.
    pub(super) cancelled: bool,
}

impl PendingMount {
    pub(super) fn cancel(&mut self) {
        self.cancelled = true;
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// An unrecorded workspace from a cancelled or dropped mount worker whose
/// unmount failed. Retained for retry on later passes and persisted via
/// `CommandStep::Mounted` when the command has no mounted record yet so a
/// restart's [`Bridge::release_orphan_mounts`](super::state::Bridge::release_orphan_mounts) can recover it.
pub(super) struct AbandonedMount {
    pub(super) agent_id: AgentId,
    pub(super) session_id: SessionId,
    pub(super) command_id: CommandId,
    pub(super) workspace: WorkspaceId,
    /// True once `self.workspaces.unmount(&workspace)` succeeded, so a later
    /// retry only needs to append `{command_id}:mount_released`.
    pub(super) unmounted: bool,
    /// Mount generation (`1` for the first mount, `2+` for remounts) when this
    /// Bridge inserted `mounted` for this workspace, so a later retry records
    /// the matching `mount_released`.
    pub(super) recorded_generation: Option<u32>,
}

/// How often an unfinished mount is polled.
pub(super) const MOUNT_POLL_RETRY: Duration = Duration::from_millis(25);

pub(super) enum MountProgress {
    Ready(WorkspaceId),
    Pending,
    Failed(String),
}

/// Read log events appended after `after` and check whether a background mount
/// for `(agent_id, command_id)` is still wanted (neither locally cancelled,
/// finished, nor superseded by another Bridge's recorded mount or open
/// execution on that agent's branch).
pub(super) fn mount_still_wanted(
    log: &Arc<dyn EventLog>,
    cancel: &AtomicBool,
    agent_id: &AgentId,
    command_id: CommandId,
    after: GlobalPosition,
) -> Result<(), String> {
    const BATCH: usize = 200;
    if cancel.load(Ordering::SeqCst) {
        return Err(format!("mount for {command_id} cancelled"));
    }
    let mut cursor = after;
    let mut mounted: HashMap<CommandId, Option<WorkspaceId>> = HashMap::new();
    let mut open_executions: HashSet<ExecutionId> = HashSet::new();
    loop {
        let batch = log
            .read_global(cursor, BATCH)
            .map_err(|error| format!("check mount readiness for {command_id}: {error}"))?;
        if batch.is_empty() {
            break;
        }
        for record in &batch {
            let event = &record.event;
            if matches!(
                event.kind,
                EventKind::CommandFinished { command_id: id, .. } if id == command_id
            ) {
                return Err(format!("{command_id} already finished"));
            }
            if &event.agent_id != agent_id {
                continue;
            }
            fold_mount_liveness(event, &mut mounted, &mut open_executions);
        }
        cursor = batch.last().expect("non-empty batch").position;
        if batch.len() < BATCH {
            break;
        }
    }
    if !open_executions.is_empty() || !mounted.is_empty() {
        return Err(format!("peer already holds workspace for {agent_id}"));
    }
    Ok(())
}

fn fold_mount_liveness(
    event: &NewEvent,
    mounted: &mut HashMap<CommandId, Option<WorkspaceId>>,
    open_executions: &mut HashSet<ExecutionId>,
) {
    match &event.kind {
        EventKind::CommandStepped {
            command_id,
            step: CommandStep::Mounted,
            workspace,
        } if event.source == Source::Bridge => {
            mounted.insert(*command_id, workspace.clone());
        }
        EventKind::CommandStepped {
            command_id,
            step: CommandStep::MountReleased,
            workspace,
        } if event.source == Source::Bridge => {
            let release = mounted.get(command_id).is_some_and(|recorded| {
                workspace.is_none() || recorded.as_ref() == workspace.as_ref()
            });
            if release {
                mounted.remove(command_id);
            }
        }
        EventKind::ExecutionStarted { command_id, .. } => {
            mounted.remove(command_id);
            if let Some(execution_id) = event.execution_id.clone() {
                open_executions.insert(execution_id);
            }
        }
        EventKind::ExecutionEnded { .. } if event.source == Source::Bridge => {
            if let Some(execution_id) = &event.execution_id {
                open_executions.remove(execution_id);
            }
        }
        _ => {}
    }
}

/// Re-check the event log under the store's branch lock before unmounting an
/// abandoned workspace: refuses with [`UNMOUNT_IN_USE`] if a newer mount or
/// execution for the same canonical workspace appeared after `after`, and
/// fails closed (returning [`WorkspaceError::Unavailable`]) if the log cannot
/// be read.
pub(super) fn unmount_still_safe(
    log: &Arc<dyn EventLog>,
    workspaces: &Arc<dyn WorkspaceStore>,
    workspace: &WorkspaceId,
    after: GlobalPosition,
) -> Result<(), WorkspaceError> {
    const BATCH: usize = 200;
    let canonical = workspaces.canonical(workspace);
    let mut cursor = after;
    let mut mounted: HashMap<CommandId, WorkspaceId> = HashMap::new();
    let mut open_executions: HashSet<ExecutionId> = HashSet::new();
    loop {
        let batch = log.read_global(cursor, BATCH).map_err(|error| {
            WorkspaceError::Unavailable(format!("check log before unmounting {workspace}: {error}"))
        })?;
        if batch.is_empty() {
            break;
        }
        for record in &batch {
            fold_unmount_liveness(
                &record.event,
                workspaces,
                &canonical,
                &mut mounted,
                &mut open_executions,
            );
        }
        cursor = batch.last().expect("non-empty batch").position;
        if batch.len() < BATCH {
            break;
        }
    }
    if !open_executions.is_empty() || !mounted.is_empty() {
        return Err(WorkspaceError::Refused {
            code: UNMOUNT_IN_USE.to_string(),
            message: format!("{workspace} is in use by a newer mount or execution"),
        });
    }
    Ok(())
}

fn fold_unmount_liveness(
    event: &NewEvent,
    workspaces: &Arc<dyn WorkspaceStore>,
    canonical: &WorkspaceId,
    mounted: &mut HashMap<CommandId, WorkspaceId>,
    open_executions: &mut HashSet<ExecutionId>,
) {
    match &event.kind {
        EventKind::CommandStepped {
            command_id,
            step: CommandStep::Mounted,
            workspace: Some(ws),
        } if event.source == Source::Bridge && workspaces.canonical(ws) == *canonical => {
            mounted.insert(*command_id, ws.clone());
        }
        EventKind::CommandStepped {
            command_id,
            step: CommandStep::MountReleased,
            workspace: ws,
        } if event.source == Source::Bridge => {
            let release = mounted.get(command_id).is_some_and(|recorded| {
                ws.is_none()
                    || ws
                        .as_ref()
                        .is_some_and(|w| workspaces.canonical(w) == workspaces.canonical(recorded))
            });
            if release {
                mounted.remove(command_id);
            }
        }
        EventKind::CommandFinished { command_id, .. } => {
            mounted.remove(command_id);
        }
        EventKind::ExecutionStarted {
            command_id,
            workspace: ws,
            ..
        } => {
            mounted.remove(command_id);
            if workspaces.canonical(ws) == *canonical
                && let Some(execution_id) = event.execution_id.clone()
            {
                open_executions.insert(execution_id);
            }
        }
        EventKind::ExecutionEnded { .. } if event.source == Source::Bridge => {
            if let Some(execution_id) = &event.execution_id {
                open_executions.remove(execution_id);
            }
        }
        _ => {}
    }
}
