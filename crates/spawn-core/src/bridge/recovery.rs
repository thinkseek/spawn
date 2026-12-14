//! Recovery at start: orphan mounts released, unrecorded commits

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
    pub fn recover(&mut self) -> Result<(), StoreError> {
        self.recover_beside(&mut |_| {})
    }

    /// [`Self::recover`], handing each batch of records its replay reads to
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
        self.restore_fold_snapshots()?;
        self.catch_up_beside(beside)?;
        self.recover_archives();
        self.rederive_unrecorded();
        self.release_orphan_mounts()?;
        if let Err(error) = self.flush_fold_snapshots(false) {
            eprintln!("spawn: fold snapshot flush after recovery failed: {error}");
        }
        Ok(())
    }

    /// This worker's name was taken again on a new database session, as a
    pub fn name_retaken(&mut self) {
        self.engine_check_recorded = None;
    }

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
