//! Recovery at start: orphan mounts released, unrecorded commits

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use super::report::TickReport;
use super::state::Bridge;
use super::steps_state::mount_released_key;
use super::tick::EmptyCheckPolicy;
use super::view::SessionView;
use crate::event::{
    ArtifactRef, CheckpointReason, CommandStep, EventKind, EventRecord, GlobalPosition, NewEvent,
    Source,
};
use crate::id::{AgentId, BranchName, CommitId, ExecutionId, SessionId, WorkspaceId};
use crate::port::StoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VouchPhase {
    PreReplaySnapshots {},
    PostReplay {},
}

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
        if self.config.lease_recovery == super::config::LeaseRecovery::TakeOver
            && self.ownership.is_none()
        {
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
        self.vouch_recovered_engines(VouchPhase::PreReplaySnapshots {})?;
        self.catch_up_beside(beside)?;
        self.vouch_recovered_engines(VouchPhase::PostReplay {})?;
        self.recover_archives();
        self.rederive_unrecorded();
        self.release_orphan_mounts()?;
        if let Err(error) = self.flush_fold_snapshots(false) {
            eprintln!("spawn: fold snapshot flush after recovery failed: {error}");
        }
        Ok(())
    }

    fn vouch_recovered_engines(&mut self, phase: VouchPhase) -> Result<(), StoreError> {
        if self.ownership.is_none() {
            return Ok(());
        }
        let empty_policy = match phase {
            VouchPhase::PreReplaySnapshots {} => {
                if self.fold_watermarks.is_empty()
                    || !self.sessions.iter().any(|(session, view)| {
                        self.config.shard.owns_session(session) && view.active.is_some()
                    })
                {
                    return Ok(());
                }
                EmptyCheckPolicy::SkipIfEmpty {}
            }
            VouchPhase::PostReplay {} => EmptyCheckPolicy::Record {},
        };
        let mut report = TickReport::default();
        self.lookup_failed.store(false, Ordering::SeqCst);
        let runners = self.fleet_runners();
        self.record_engine_check_with(runners.as_ref(), &mut report, empty_policy)?;
        for warning in &report.warnings {
            eprintln!("spawn: {warning}");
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use crate::bridge::{Bridge, BridgeConfig};
    use crate::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
    use crate::id::{AgentId, CommandId, ExecutionId, SessionId, TerminalName, WorkspaceId};
    use crate::memory::MemoryStore;
    use crate::port::{
        EventLog, FoldSnapshotRow, Launch, SessionFoldSnapshotStore, StoreError, TerminalHost,
    };
    use crate::time::SystemClock;

    #[derive(Default)]
    struct MemoryFoldSnapshots(Mutex<HashMap<String, FoldSnapshotRow>>);

    impl SessionFoldSnapshotStore for MemoryFoldSnapshots {
        fn load_fold_snapshots(&self) -> Result<Vec<FoldSnapshotRow>, StoreError> {
            Ok(self
                .0
                .lock()
                .expect("snapshots")
                .values()
                .cloned()
                .collect())
        }

        fn upsert_fold_snapshot(&self, row: &FoldSnapshotRow) -> Result<(), StoreError> {
            self.0
                .lock()
                .expect("snapshots")
                .insert(row.session_id.clone(), row.clone());
            Ok(())
        }
    }

    fn record_live_execution(
        store: &Arc<MemoryStore>,
        agent: &str,
        session: &str,
        exec: &str,
        workspace: &str,
    ) -> ExecutionId {
        let execution_id = ExecutionId::new(exec).expect("exec");
        let workspace_id = WorkspaceId::new(workspace).expect("workspace");
        let terminal = TerminalName::for_execution(&execution_id);
        store
            .start(&Launch {
                terminal: terminal.clone(),
                workspace: workspace_id.clone(),
                cwd: "/tmp".to_string(),
                program: ENGINE.to_string(),
                arguments: Vec::new(),
                environment: Vec::new(),
            })
            .expect("start terminal");
        store.set_pane(&terminal, "❯ ");
        store
            .append(NewEvent {
                agent_id: AgentId::new(agent).expect("agent"),
                session_id: SessionId::new(session).expect("session"),
                execution_id: Some(execution_id.clone()),
                source: Source::Bridge,
                source_event_id: Some(format!("{exec}:started")),
                kind: EventKind::ExecutionStarted {
                    engine: ENGINE.to_string(),
                    workspace: workspace_id,
                    command_id: CommandId(1),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .expect("append started");
        execution_id
    }

    #[test]
    fn recover_beside_vouches_snapshotted_engines_before_replay_and_updates_after_replay() {
        const WORKER: &str = "orb-fast-recovery";
        let store = Arc::new(MemoryStore::new("spawn", Arc::new(SystemClock)));
        let snapshots = Arc::new(MemoryFoldSnapshots::default());

        let exec_sup = record_live_execution(
            &store,
            "agent_supervisor",
            "session_supervisor",
            "exec_sup_1",
            "agent_supervisor:/tmp/ws_sup",
        );

        // First bridge recovers and flushes the fold snapshot for exec_sup.
        let mut first = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            BridgeConfig::new(WORKER),
        )
        .with_fold_snapshot_store(snapshots.clone());
        first.recover().expect("first recover");
        assert_eq!(store.engine_checks(WORKER), vec![vec![exec_sup.clone()]]);
        drop(first);

        // A second live execution starts AFTER the snapshot was flushed.
        let exec_ops = record_live_execution(
            &store,
            "agent_resident_ops",
            "session_resident_ops",
            "exec_ops_2",
            "agent_resident_ops:/tmp/ws_ops",
        );

        // Restarted bridge vouches exec_sup from the fold snapshot BEFORE replay
        // delivers events to `beside`, then updates to include exec_ops after replay.
        let mut restarted = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            BridgeConfig::new(WORKER),
        )
        .with_fold_snapshot_store(snapshots);
        let mut checks_during_replay = Vec::new();
        restarted
            .recover_beside(&mut |_batch| {
                checks_during_replay.push(store.engine_checks(WORKER));
            })
            .expect("restarted recover");
        assert!(
            !checks_during_replay.is_empty(),
            "replay must observe at least one batch"
        );
        assert_eq!(
            checks_during_replay[0],
            vec![vec![exec_sup.clone()]],
            "snapshotted live execution must be vouched BEFORE log replay runs"
        );
        let mut expected_all = vec![exec_ops, exec_sup];
        expected_all.sort();
        assert_eq!(
            store.engine_checks(WORKER).last(),
            Some(&expected_all),
            "post-replay vouch must include executions started after the last snapshot"
        );
    }
}
