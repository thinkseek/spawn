//! Recovery at start: orphan mounts released, unrecorded commits
//! re-derived and flushed.

use std::collections::{HashMap, HashSet};

use super::report::TickReport;
use super::state::Bridge;
use super::steps_state::mount_released_key;
use super::view::SessionView;
use crate::event::{
    ArtifactRef, CheckpointReason, CommandStep, EventKind, EventRecord, GlobalPosition, NewEvent,
    Source,
};
use crate::id::{AgentId, BranchName, CommitId, ExecutionId, SessionId, WorkspaceId};
use crate::port::StoreError;

impl Bridge {
    /// Rebuild state from the whole log. The first recovery exclusively owns
    /// this worker and makes the previous owner's unfinished leases claimable;
    /// a still-live previous owner makes this fail instead of duplicating work.
    /// With [`BridgeConfig::recover_worker_leases`](super::config::BridgeConfig::recover_worker_leases) off it takes no ownership
    /// and expires no lease.
    pub fn recover(&mut self) -> Result<(), StoreError> {
        self.recover_beside(&mut |_| {})
    }

    /// [`Self::recover`], handing each batch of records its replay reads to
    /// `beside`, in the log's order: a second reader of the whole log is
    /// rebuilt from this one reading instead of a replay of its own (the
    /// Observer's, [`crate::observe::Observer::recover_from`]). The records
    /// the recovery itself appends after its replay (a released orphan
    /// mount) are not handed on: that reader reads them from the log at its
    /// next catch-up, as any later record.
    pub fn recover_beside(
        &mut self,
        beside: &mut dyn FnMut(&[EventRecord]),
    ) -> Result<(), StoreError> {
        self.validate_config()?;
        if self.config.recover_worker_leases && self.ownership.is_none() {
            let (ownership, recovered) = self
                .queue
                .recover_worker_for_shard(&self.config.worker, self.config.shard)?;
            self.ownership = Some(ownership);
            if recovered > 0 {
                eprintln!(
                    "spawn: {} recovered {recovered} unfinished command lease(s) left by its previous process",
                    self.config.worker
                );
            }
        }
        self.cursor = GlobalPosition(0);
        self.sessions.clear();
        self.preexisting.clear();
        // Goal 3 of #379: restore per-session fold snapshots when a store is
        // wired and the rows are current; invalid rows are ignored and those
        // sessions fold from event 0 below. The global log read still starts
        // at 0 because the Observer folds the same batches through `beside`.
        self.restore_fold_snapshots()?;
        self.catch_up_beside(beside)?;
        self.recover_archives();
        self.rederive_unrecorded();
        self.release_orphan_mounts()?;
        // Refresh every dirty snapshot at the recovery watermark: this both
        // persists the incremental fold and heals rows that were absent,
        // corrupt or version-mismatched. A save failure only costs the next
        // start's shortcut (the snapshot is a cache, never truth).
        if let Err(error) = self.flush_fold_snapshots(false) {
            eprintln!("spawn: fold snapshot flush after recovery failed: {error}");
        }
        Ok(())
    }

    /// This worker's name was taken again on a new database session, as a
    /// restart takes it (the queue's store reconnected after an outage:
    /// spawn-postgres `PostgresStore::reconnect`). Its registration starts
    /// with no engine check, and the engine check this Bridge recorded last
    /// came from the old session, so its next pass records one afresh, as
    /// the first pass after a restart does. What it folded of the log stays.
    pub fn name_retaken(&mut self) {
        self.engine_check_recorded = None;
    }

    /// A start that mounted its workspace and died before its execution was
    /// recorded (or before the mount's release was) left a mount no
    /// execution owns. After a restart, an unfinished command keeps its mount
    /// for the reclaim; any other recorded mount with no execution started and
    /// no release goes, unless an execution runs in that workspace, and its
    /// release is recorded. An unmount that fails is left for the next restart.
    pub(super) fn release_orphan_mounts(&mut self) -> Result<(), StoreError> {
        let used: HashSet<WorkspaceId> = self
            .sessions
            .values()
            .filter_map(|view| view.active.as_ref())
            .map(|active| active.workspace.clone())
            .collect();
        let mut orphans = Vec::new();
        for (session, view) in &self.sessions {
            if !self.config.shard.owns_session(session) {
                continue;
            }
            for (command, steps) in &view.steps {
                // Compared as the store names them now (an execution's
                // workspace is read that way): one directory, one name.
                if let Some(workspace) = steps.mounted.as_ref()
                    && !steps.released
                    && !steps.started
                    && !view.unfinished.contains(command)
                    && !used.contains(&self.workspaces.canonical(workspace))
                {
                    orphans.push((
                        view.agent_id.clone(),
                        session.clone(),
                        *command,
                        workspace.clone(),
                        steps.mounts.max(1),
                    ));
                }
            }
        }
        for (agent_id, session, command, workspace, mounts) in orphans {
            // A mount the log's open execution uses is no orphan, whatever
            // this view missed: unmounting it would take the directory from
            // under its engine. The execution is followed again instead.
            if let Some(active) = self
                .log
                .open_execution(&session)?
                .and_then(|record| self.track_from_log(&session, &record))
                && (active.execution_id == ExecutionId::for_command(command)
                    || active.workspace == self.workspaces.canonical(&workspace))
            {
                eprintln!(
                    "spawn: {session}: the log holds execution {} open in {}, which this \
                     Bridge's view had not read; it is followed again, its mount kept",
                    active.execution_id, active.workspace
                );
                continue;
            }
            if self.workspaces.unmount(&workspace).is_err() {
                continue;
            }
            self.append(
                &agent_id,
                &session,
                None,
                Source::Bridge,
                Some(mount_released_key(command, mounts)),
                EventKind::CommandStepped {
                    command_id: command,
                    step: CommandStep::MountReleased,
                    workspace: Some(workspace),
                },
            )?;
        }
        self.catch_up()
    }

    /// After a restart, the `artifact.committed` records that were waiting
    /// in memory are gone. Re-derive them: an agent whose branch head is not
    /// the commit the log last recorded for it (its last checkpoint or
    /// merge, or the fork it was created at) took a commit whose record
    /// never reached the log. It waits, as a failed append would, under the
    /// agent's latest session and execution, and the next tick appends it
    /// before anything else of that session.
    ///
    /// The record says what the branch holds, not how it got there: a merge
    /// of main re-derived this way is recorded as a checkpoint, without the
    /// files the merge changed.
    fn rederive_unrecorded(&self) {
        let mut latest: HashMap<&AgentId, (&SessionId, &SessionView, GlobalPosition)> =
            HashMap::new();
        let mut recorded: HashMap<&AgentId, (&CommitId, GlobalPosition)> = HashMap::new();
        for (session, view) in &self.sessions {
            if let Some((commit, at)) = view.recorded_head.as_ref()
                && recorded
                    .get(&view.agent_id)
                    .is_none_or(|(_, known)| at > known)
            {
                recorded.insert(&view.agent_id, (commit, *at));
            }
            let Some((_, started, _)) = view.latest.as_ref() else {
                continue;
            };
            let newer = latest
                .get(&view.agent_id)
                .is_none_or(|(_, _, known)| *started > *known);
            if newer {
                latest.insert(&view.agent_id, (session, view, *started));
            }
        }
        for (agent_id, (session, view, _)) in latest {
            if !self.config.shard.owns_session(session) {
                continue;
            }
            let (Some((recorded, _)), Some((execution, _, ended))) =
                (recorded.get(agent_id), view.latest.as_ref())
            else {
                continue;
            };
            let branch = BranchName::for_agent(agent_id);
            let Ok(Some(head)) = self.workspaces.branch_head(&branch) else {
                continue;
            };
            if &head == *recorded {
                continue;
            }
            let reason = if *ended {
                CheckpointReason::ExecutionEnded
            } else {
                CheckpointReason::TurnStopped
            };
            self.unrecorded_commits_lock()
                .entry(session.clone())
                .or_default()
                .push(NewEvent {
                    agent_id: agent_id.clone(),
                    session_id: session.clone(),
                    execution_id: Some(execution.clone()),
                    source: Source::Bridge,
                    source_event_id: Some(format!("commit:{head}")),
                    kind: EventKind::ArtifactCommitted {
                        reason,
                        artifact: ArtifactRef {
                            project: self.workspaces.project().to_string(),
                            branch,
                            commit: head,
                        },
                        files: Vec::new(),
                    },
                });
        }
    }

    /// Append the waiting commit records of every session, each on its own
    /// ([`Self::record_waiting_commits`]): one that the log keeps refusing
    /// is warned and stays waiting, and the other sessions go on; a lost
    /// database ends the pass.
    pub(super) fn flush_unrecorded(&self, report: &mut TickReport) -> Result<(), StoreError> {
        let waiting: Vec<SessionId> = self
            .unrecorded_commits_lock()
            .keys()
            .filter(|session| self.config.shard.owns_session(session))
            .cloned()
            .collect();
        for session in waiting {
            self.record_waiting_commits(&session, report)?;
        }
        Ok(())
    }
}
