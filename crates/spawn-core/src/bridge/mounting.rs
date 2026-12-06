//! Mounting a start's workspace: the worker, a recorded mount reused and
//! cancelled mounts reaped.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::mounts::{MountProgress, PendingMount, mount_still_wanted};
use super::state::Bridge;
use super::steps_state::{mount_released_key, mounted_key};
use crate::command::Claimed;
use crate::event::{CommandStep, EventKind, Source};
use crate::id::{BranchName, CommandId};
use crate::port::{MOUNT_CANCELLED, StoreError, WorkspaceError};

impl Bridge {
    /// Reuse this command's recorded mount, or advance its one mount worker.
    /// No event, queue operation or session mutation happens on the worker.
    pub(super) fn mount_for_start(
        &mut self,
        claimed: &Claimed,
        branch: &BranchName,
    ) -> Result<MountProgress, StoreError> {
        self.reap_cancelled_mounts()?;
        if let Some(progress) = self.reuse_recorded_mount(claimed, branch)? {
            return Ok(progress);
        }
        if !self.mounting.contains_key(&claimed.command_id) {
            if self.mounting.len() >= self.config.max_concurrent_mounts.max(1)
                || self
                    .mounting
                    .values()
                    .any(|pending| pending.branch == *branch)
            {
                return Ok(MountProgress::Pending);
            }
            self.spawn_mount_worker(claimed, branch);
        }
        if self
            .mounting
            .get(&claimed.command_id)
            .is_some_and(|pending| !pending.handle.is_finished())
        {
            return Ok(MountProgress::Pending);
        }
        let pending = self
            .mounting
            .remove(&claimed.command_id)
            .expect("the mount was inserted above");
        let workspace = match pending.handle.join() {
            Ok(Ok(workspace)) => workspace,
            Ok(Err(WorkspaceError::Refused { code, .. })) if code == MOUNT_CANCELLED => {
                self.catch_up()?;
                if self.recorded_steps(claimed).started {
                    return Ok(MountProgress::Pending);
                }
                return Ok(self
                    .reuse_recorded_mount(claimed, branch)?
                    .unwrap_or(MountProgress::Pending));
            }
            Ok(Err(error)) => {
                return Ok(MountProgress::Failed(format!("mount {branch}: {error}")));
            }
            Err(_) => {
                return Ok(MountProgress::Failed(format!(
                    "mount {branch}: the mount worker panicked"
                )));
            }
        };
        let generation = self.recorded_steps(claimed).mounts.saturating_add(1);
        // Recorded, so a restart that finds no execution using it can retain
        // it for this unfinished command or release a genuinely orphaned one
        // ([`Self::release_orphan_mounts`]).
        if let Err(error) = self.append(
            &claimed.agent_id,
            &claimed.session_id,
            None,
            Source::Bridge,
            Some(mounted_key(claimed.command_id, generation)),
            EventKind::CommandStepped {
                command_id: claimed.command_id,
                step: CommandStep::Mounted,
                workspace: Some(workspace.clone()),
            },
        ) {
            self.give_up_mount(claimed, &workspace, error.to_string());
            return Err(error);
        }
        self.catch_up()?;
        drop(self.workspaces.hold(&workspace));
        if !self.workspaces.is_mounted(&workspace) {
            return Ok(MountProgress::Pending);
        }
        Ok(MountProgress::Ready(workspace))
    }

    fn reuse_recorded_mount(
        &mut self,
        claimed: &Claimed,
        branch: &BranchName,
    ) -> Result<Option<MountProgress>, StoreError> {
        let steps = self.recorded_steps(claimed);
        let Some(workspace) = steps.mounted else {
            return Ok(None);
        };
        if steps.released {
            return Ok(None);
        }
        if self.workspaces.is_mounted(&workspace) {
            for pending in self.mounting.values_mut() {
                if pending.branch == *branch {
                    pending.cancel();
                }
            }
            self.reap_cancelled_mounts()?;
            if self
                .mounting
                .values()
                .any(|pending| pending.branch == *branch)
            {
                return Ok(Some(MountProgress::Pending));
            }
            drop(self.workspaces.hold(&workspace));
            if !self.workspaces.is_mounted(&workspace) {
                return Ok(Some(MountProgress::Pending));
            }
            return Ok(Some(MountProgress::Ready(workspace)));
        }
        self.append(
            &claimed.agent_id,
            &claimed.session_id,
            None,
            Source::Bridge,
            Some(mount_released_key(claimed.command_id, steps.mounts.max(1))),
            EventKind::CommandStepped {
                command_id: claimed.command_id,
                step: CommandStep::MountReleased,
                workspace: Some(workspace),
            },
        )?;
        self.catch_up()?;
        Ok(None)
    }

    fn spawn_mount_worker(&mut self, claimed: &Claimed, branch: &BranchName) {
        let workspaces = Arc::clone(&self.workspaces);
        let log = Arc::clone(&self.log);
        let worker_branch = branch.clone();
        let agent_id = claimed.agent_id.clone();
        let command_id = claimed.command_id;
        let after = self.cursor;
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
            workspaces.mount_when(&worker_branch, &|| {
                mount_still_wanted(&log, &worker_cancel, &agent_id, command_id, after)
            })
        });
        self.mounting.insert(
            command_id,
            PendingMount {
                agent_id: claimed.agent_id.clone(),
                session_id: claimed.session_id.clone(),
                branch: branch.clone(),
                cancel,
                handle,
                cancelled: false,
            },
        );
    }

    /// Join canceled commands' finished mount workers and retry any earlier
    /// cancelled/dropped mounts whose unmount or release record failed.
    /// A database that cannot be reached while catching up propagates
    /// ([`crate::port::is_unreachable`], #360): the pass ends and the loop
    /// reconnects instead of cleaning mounts against a log it could not read.
    pub(super) fn reap_cancelled_mounts(&mut self) -> Result<(), StoreError> {
        let has_done_cancelled = self
            .mounting
            .values()
            .any(|pending| pending.cancelled && pending.handle.is_finished());
        if self.abandoned_mounts.is_empty() && !has_done_cancelled {
            return Ok(());
        }
        let caught_up = match self.catch_up() {
            Ok(()) => true,
            Err(error) if crate::port::is_unreachable(&error.to_string()) => return Err(error),
            Err(_) => false,
        };
        self.retry_abandoned_mounts(caught_up);
        let done: Vec<CommandId> = self
            .mounting
            .iter()
            .filter(|(_, pending)| pending.cancelled && pending.handle.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for id in done {
            let pending = self.mounting.remove(&id).expect("listed above");
            if let Ok(Ok(workspace)) = pending.handle.join() {
                self.release_abandoned_mount(
                    pending.agent_id,
                    pending.session_id,
                    id,
                    workspace,
                    caught_up,
                );
            }
        }
        Ok(())
    }
}
