//! Mounts a start gave up: released, retried and persisted.

use std::sync::Arc;

use super::mounts::{AbandonedMount, unmount_still_safe};
use super::state::Bridge;
use super::steps_state::{mount_released_key, mounted_key};
use crate::event::{CommandStep, EventKind, NewEvent, Source};
use crate::id::{AgentId, CommandId, SessionId, WorkspaceId};
use crate::port::{UNMOUNT_IN_USE, WorkspaceError};

impl Bridge {
    /// Whether `workspace` (after canonicalization) currently backs a live
    /// execution or an unfinished, unreleased, unstarted command's recorded
    /// mount. `ignore_recorded_for` skips only this Bridge's own failed
    /// abandoned-mount record during `retry_abandoned_mounts`.
    fn workspace_in_use(
        &self,
        workspace: &WorkspaceId,
        ignore_recorded_for: Option<(CommandId, u32)>,
    ) -> bool {
        let canonical = self.workspaces.canonical(workspace);
        self.sessions.values().any(|view| {
            view.active
                .as_ref()
                .is_some_and(|active| active.workspace == canonical)
                || view.steps.iter().any(|(command, steps)| {
                    steps.mounted.as_ref().is_some_and(|mounted| {
                        !steps.released
                            && !steps.started
                            && view.unfinished.contains(command)
                            && ignore_recorded_for != Some((*command, steps.mounts))
                            && self.workspaces.canonical(mounted) == canonical
                    })
                })
        })
    }

    /// Unmount an unrecorded mount from a cancelled or dropped worker unless
    /// the canonical workspace backs a live execution or a peer's recorded
    /// mount. If the log could not be caught up or unmounting fails, retain it
    /// for later retry and (when caught up) persist `CommandStep::Mounted` for
    /// restart recovery.
    pub(super) fn release_abandoned_mount(
        &mut self,
        agent_id: AgentId,
        session_id: SessionId,
        command_id: CommandId,
        workspace: WorkspaceId,
        caught_up: bool,
    ) {
        if !caught_up {
            self.abandoned_mounts.push(AbandonedMount {
                agent_id,
                session_id,
                command_id,
                workspace,
                unmounted: false,
                recorded_generation: None,
            });
            return;
        }
        if self.workspace_in_use(&workspace, None) {
            return;
        }
        let after = self.cursor;
        let log = Arc::clone(&self.log);
        let workspaces = Arc::clone(&self.workspaces);
        match self.workspaces.unmount_when(&workspace, &|| {
            unmount_still_safe(&log, &workspaces, &workspace, after)
        }) {
            Ok(()) => {}
            Err(WorkspaceError::Refused { code, .. }) if code == UNMOUNT_IN_USE => {}
            Err(error) => {
                let recorded_generation =
                    self.persist_abandoned_mount(&agent_id, &session_id, command_id, &workspace);
                self.stray_notes.push(format!(
                    "unmount {workspace} for cancelled {command_id}: {error}"
                ));
                self.abandoned_mounts.push(AbandonedMount {
                    agent_id,
                    session_id,
                    command_id,
                    workspace,
                    unmounted: false,
                    recorded_generation,
                });
            }
        }
    }

    /// Retry unmounting abandoned workspaces retained after transient failures,
    /// and retry recording `MountReleased` if an earlier unmount succeeded but
    /// appending `MountReleased` failed. Retains entries until both complete,
    /// skipping any workspace now owned by a live execution or peer mount.
    pub(super) fn retry_abandoned_mounts(&mut self, caught_up: bool) {
        for mut abandoned in std::mem::take(&mut self.abandoned_mounts) {
            if !abandoned.unmounted {
                if !caught_up {
                    self.abandoned_mounts.push(abandoned);
                    continue;
                }
                let ignore = abandoned
                    .recorded_generation
                    .map(|generation| (abandoned.command_id, generation));
                if self.workspace_in_use(&abandoned.workspace, ignore) {
                    continue;
                }
                let after = self.cursor;
                let log = Arc::clone(&self.log);
                let workspaces = Arc::clone(&self.workspaces);
                let target = abandoned.workspace.clone();
                match self.workspaces.unmount_when(&target, &|| {
                    unmount_still_safe(&log, &workspaces, &target, after)
                }) {
                    Ok(()) => abandoned.unmounted = true,
                    Err(WorkspaceError::Refused { code, .. }) if code == UNMOUNT_IN_USE => {
                        continue;
                    }
                    Err(_) => {
                        self.abandoned_mounts.push(abandoned);
                        continue;
                    }
                }
            }
            if let Some(generation) = abandoned.recorded_generation
                && self
                    .append(
                        &abandoned.agent_id,
                        &abandoned.session_id,
                        None,
                        Source::Bridge,
                        Some(mount_released_key(abandoned.command_id, generation)),
                        EventKind::CommandStepped {
                            command_id: abandoned.command_id,
                            step: CommandStep::MountReleased,
                            workspace: Some(abandoned.workspace.clone()),
                        },
                    )
                    .is_err()
            {
                self.abandoned_mounts.push(abandoned);
            }
        }
    }

    /// Persist `CommandStep::Mounted` for an abandoned mount that could not yet
    /// be unmounted. Returns `Some(generation)` only when this Bridge inserted
    /// the record for `command_id` (not when an unreleased `mounted` step is
    /// already active or a peer Bridge recorded its own).
    pub(super) fn persist_abandoned_mount(
        &self,
        agent_id: &AgentId,
        session_id: &SessionId,
        command_id: CommandId,
        workspace: &WorkspaceId,
    ) -> Option<u32> {
        let steps = self
            .sessions
            .get(session_id)
            .and_then(|view| view.steps.get(&command_id));
        if steps.is_some_and(|steps| steps.mounted.is_some() && !steps.released) {
            return None;
        }
        let generation = steps.map_or(1, |steps| steps.mounts.saturating_add(1));
        match self.log.append(NewEvent {
            agent_id: agent_id.clone(),
            session_id: session_id.clone(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(mounted_key(command_id, generation)),
            kind: EventKind::CommandStepped {
                command_id,
                step: CommandStep::Mounted,
                workspace: Some(workspace.clone()),
            },
        }) {
            Ok(appended) if appended.inserted => Some(generation),
            _ => None,
        }
    }
}
