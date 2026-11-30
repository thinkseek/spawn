//! Checkpoints and the commits the Bridge records.

use std::collections::HashMap;

use super::active::Active;
use super::prefetch::{PrecommitOwner, PrecommittedMap};
use super::report::{TickReport, failure_key};
use super::state::Bridge;
use crate::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use crate::id::{AgentId, BranchName, CommitId, ExecutionId, SessionId};
use crate::port::{Commit, StoreError, WORKSPACE_STALE, WorkspaceError};

impl Bridge {
    /// Commit the workspace and record a new commit. Returns whether the
    /// workspace's state is now on its branch, or kept off it by a store
    /// that answered [`WORKSPACE_STALE`] (`follow.stale` then holds why and the
    /// execution ends); false: the commit failed, and was reported if it
    /// started failing or failed for another cause ([`failure_key`]). A
    /// branch the store made again from the workspace ([`Commit::Recreated`])
    /// is logged once and recorded before the checkpoint
    /// ([`Self::record_recreated`]).
    pub(super) fn checkpoint(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &mut Active,
        reason: CheckpointReason,
        precommitted: Option<Result<Commit, WorkspaceError>>,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        let message = format!("spawn checkpoint {}", active.execution_id);
        let outcome = match precommitted {
            Some(outcome) if reason != CheckpointReason::ExecutionEnded => outcome,
            _ => self.workspaces.commit(&active.workspace, &message),
        };
        if outcome.is_ok() && active.follow.commit_failed.take().is_some() {
            report
                .notes
                .push(format!("{session}: commit available again"));
        }
        match outcome {
            Ok(Commit::Unchanged) => {}
            Ok(Commit::Created(commit)) => {
                self.record_checkpoint(agent_id, session, active, reason, commit)?;
            }
            Ok(Commit::Recreated { commit, parent }) => {
                let branch = BranchName::for_agent(agent_id);
                report.warnings.push(match &parent {
                    Some(parent) => format!(
                        "{session}: branch {branch} was gone from its store; made again at \
                         {commit} from the workspace, on {parent}"
                    ),
                    None => format!(
                        "{session}: branch {branch} was gone from its store; made again at \
                         {commit} from the workspace, with no parent (the store has no main)"
                    ),
                });
                self.record_recreated(agent_id, session, &active.execution_id, &commit, parent);
                self.record_checkpoint(agent_id, session, active, reason, commit)?;
            }
            // The store kept the workspace's state off its branch: an
            // unmount loses nothing, and the execution ends.
            Err(WorkspaceError::Refused { code, message }) if code == WORKSPACE_STALE => {
                if active.follow.stale.is_none() {
                    report.warnings.push(format!(
                        "{session}: commit refused {code}: {message} The execution ends."
                    ));
                }
                active.follow.stale = Some(message);
            }
            Err(error) => {
                let key = failure_key(&error);
                if active.follow.commit_failed.as_deref() != Some(key.as_str()) {
                    report.warnings.push(match &error {
                        WorkspaceError::Refused { code, message } => {
                            format!("commit refused {code}: {message}")
                        }
                        WorkspaceError::Unavailable(text) => format!("commit unavailable: {text}"),
                    });
                }
                active.follow.commit_failed = Some(key);
                return Ok(false);
            }
        }
        // Logged once, and carried by the next prompt the Bridge types.
        let notices = self.workspaces.notices(&active.workspace);
        if !notices.is_empty()
            && let Ok(mut warned) = self.warned.lock()
        {
            let seen = warned.entry(session.clone()).or_default();
            for notice in notices {
                if !seen.contains(&notice) {
                    report.warnings.push(format!("{session}: {notice}"));
                    seen.insert(notice);
                }
            }
        }
        Ok(true)
    }

    /// Record the checkpoint `commit` of the active execution
    /// (`artifact.committed`, [`Self::record_commit`]).
    fn record_checkpoint(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &Active,
        reason: CheckpointReason,
        commit: CommitId,
    ) -> Result<(), StoreError> {
        self.queue_commit(self.checkpoint_event(
            agent_id,
            session,
            &active.execution_id,
            reason,
            commit,
        ));
        self.record_unrecorded_commit(session)
    }

    /// The `artifact.committed` of checkpoint `commit` of `execution`, keyed
    /// `commit:<id>`, so a second append of one that did land is a no-op.
    fn checkpoint_event(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        execution: &ExecutionId,
        reason: CheckpointReason,
        commit: CommitId,
    ) -> NewEvent {
        NewEvent {
            agent_id: agent_id.clone(),
            session_id: session.clone(),
            execution_id: Some(execution.clone()),
            source: Source::Bridge,
            source_event_id: Some(format!("commit:{commit}")),
            kind: EventKind::ArtifactCommitted {
                reason,
                artifact: ArtifactRef {
                    project: self.workspaces.project().to_string(),
                    branch: BranchName::for_agent(agent_id),
                    commit,
                },
                files: Vec::new(),
            },
        }
    }

    /// Queue the records of every precommit of this pass no `advance` took
    /// ([`Self::prefetch_and_precommit`]): its branch already moved, so a
    /// pass that stopped early (an append the log refused for an earlier
    /// session) must not lose the commit's `artifact.committed`, which the
    /// next pass would read as [`Commit::Unchanged`] and so never record
    /// before the turn's `turn.stopped`. It waits with the session's commit
    /// records and is appended before anything else of that session. A
    /// failed or empty precommit records nothing: its checkpoint stays due.
    pub(super) fn keep_unconsumed_precommits(
        &self,
        precommitted: PrecommittedMap,
        mut owners: HashMap<SessionId, PrecommitOwner>,
    ) {
        for (session, outcome) in precommitted {
            let Some(owner) = owners.remove(&session) else {
                continue;
            };
            let commit = match outcome {
                Ok(Commit::Created(commit)) => commit,
                Ok(Commit::Recreated { commit, parent }) => {
                    self.record_recreated(
                        &owner.agent_id,
                        &session,
                        &owner.execution,
                        &commit,
                        parent,
                    );
                    commit
                }
                Ok(Commit::Unchanged) | Err(_) => continue,
            };
            self.queue_commit(self.checkpoint_event(
                &owner.agent_id,
                &session,
                &owner.execution,
                owner.reason,
                commit,
            ));
        }
    }

    /// Queue the `artifact.branch_recreated` of a branch the store made
    /// again at `commit` (objective 205): the branch already moved, so it
    /// waits with the session's commit records ([`Self::queue_commit`]), and
    /// the checkpoint's own `artifact.committed`, recorded next, appends
    /// both in order. A log down at the first append loses neither: the
    /// next pass appends both. Keyed `recreated:<id>`, so a second append
    /// of one that did land is a no-op.
    fn record_recreated(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        execution: &ExecutionId,
        commit: &CommitId,
        parent: Option<CommitId>,
    ) {
        self.queue_commit(NewEvent {
            agent_id: agent_id.clone(),
            session_id: session.clone(),
            execution_id: Some(execution.clone()),
            source: Source::Bridge,
            source_event_id: Some(format!("recreated:{commit}")),
            kind: EventKind::ArtifactBranchRecreated {
                artifact: ArtifactRef {
                    project: self.workspaces.project().to_string(),
                    branch: BranchName::for_agent(agent_id),
                    commit: commit.clone(),
                },
                parent,
            },
        });
    }

    /// Put `event` behind the session's waiting commit records, without
    /// appending it yet ([`Self::record_unrecorded_commit`] appends them).
    fn queue_commit(&self, event: NewEvent) {
        self.unrecorded_commits_lock()
            .entry(event.session_id.clone())
            .or_default()
            .push(event);
    }

    pub(super) fn append(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        execution: Option<&ExecutionId>,
        source: Source,
        key: Option<String>,
        kind: EventKind,
    ) -> Result<(), StoreError> {
        self.log.append(NewEvent {
            agent_id: agent_id.clone(),
            session_id: session.clone(),
            execution_id: execution.cloned(),
            source,
            source_event_id: key,
            kind,
        })?;
        Ok(())
    }

    /// Append the `artifact.committed` of a commit the branch already took.
    /// The branch moved first, so an append that fails must not lose the
    /// record: it waits in `unrecorded_commits` and the session's next tick
    /// appends it before anything else ([`Self::record_unrecorded_commit`]).
    /// Its key (`commit:<id>`) makes a second append of one that did land
    /// a no-op.
    pub(super) fn record_commit(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        execution: Option<&ExecutionId>,
        source: Source,
        key: Option<String>,
        kind: EventKind,
    ) -> Result<(), StoreError> {
        let event = NewEvent {
            agent_id: agent_id.clone(),
            session_id: session.clone(),
            execution_id: execution.cloned(),
            source,
            source_event_id: key,
            kind,
        };
        self.queue_commit(event);
        self.record_unrecorded_commit(session)
    }

    /// Append, in order, the commit records of `session` whose append
    /// failed; each leaves the list once the log took it.
    pub(super) fn record_unrecorded_commit(&self, session: &SessionId) -> Result<(), StoreError> {
        loop {
            let Some(event) = self
                .unrecorded_commits_lock()
                .get(session)
                .and_then(|waiting| waiting.first().cloned())
            else {
                return Ok(());
            };
            self.log.append(event)?;
            let mut unrecorded = self.unrecorded_commits_lock();
            if let Some(waiting) = unrecorded.get_mut(session) {
                waiting.remove(0);
                if waiting.is_empty() {
                    unrecorded.remove(session);
                }
            }
        }
    }

    /// [`Self::record_unrecorded_commit`] for a pass that goes on past one
    /// session: true once nothing of `session` waits. A record the log
    /// refuses is warned and holds up only this session (false). A lost
    /// database is no refusal: it ends the pass, and the records wait for
    /// the reconnected Bridge.
    pub(super) fn record_waiting_commits(
        &self,
        session: &SessionId,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        match self.record_unrecorded_commit(session) {
            Ok(()) => Ok(true),
            Err(lost @ StoreError::Unreachable(_)) => Err(lost),
            Err(error) => {
                report.warnings.push(format!(
                    "{session}: a commit record waits, its append failed: {error}"
                ));
                Ok(false)
            }
        }
    }

    pub(super) fn unrecorded_commits_lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<SessionId, Vec<NewEvent>>> {
        self.unrecorded_commits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn has_unrecorded_commits(&self, session: &SessionId) -> bool {
        self.unrecorded_commits_lock()
            .get(session)
            .is_some_and(|waiting| !waiting.is_empty())
    }
}
