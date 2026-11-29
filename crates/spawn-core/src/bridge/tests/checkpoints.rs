#![cfg(test)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::fakes::ConcurrentCommits;
use super::hosts::READY;
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::event::{EventKind, GlobalPosition, NewEvent};
use crate::id::{BranchName, CommandId, SessionId, WorkspaceId};
use crate::memory::{MemoryStore, MemoryWatch};
use crate::port::{EventLog, StoreError, WorkspaceStore};
use crate::time::{ManualClock, Timestamp};

#[test]
fn act_runs_turn_checkpoints_concurrently_across_sessions_bounded_to_eight() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let commits = ConcurrentCommits::with_bound(store.clone(), 8);
    let watch = Arc::new(MemoryWatch::new());
    let mut config = BridgeConfig::new("tester");
    config.max_commands_per_tick = 16;
    config.max_concurrent_checkpoints = 8;
    config.watch = Some(watch.clone());
    let mut ids = Vec::new();
    for number in 1..=10 {
        ids.push(submit_resumable_start(&store, number, "", READY));
    }
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        commits.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);

    drive_work(&mut bridge, &store, || {
        ids.iter().all(|id| command_outcome(&store, *id).is_some())
    });

    let mut paths: HashMap<SessionId, String> = HashMap::new();
    let mut workspaces: HashMap<SessionId, WorkspaceId> = HashMap::new();
    for record in store.read_global(GlobalPosition(0), 1_000).expect("read") {
        match record.event.kind {
            EventKind::NativeSessionStarted {
                transcript_path: Some(path),
                ..
            } => {
                paths.insert(record.event.session_id, path);
            }
            EventKind::ExecutionStarted { workspace, .. } => {
                workspaces.insert(record.event.session_id, workspace);
            }
            _ => {}
        }
    }
    assert_eq!(paths.len(), 10);
    assert_eq!(workspaces.len(), 10);

    // Dirty every workspace so every commit produces Commit::Created.
    for number in 1..=10 {
        let session = resumable_session(number);
        store.mark_dirty(&workspaces[&session]);
        let path = &paths[&session];
        store.append_file(
            path,
            &format!(
                "{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"t-{number}\"}}\n"
            ),
        );
        watch.changed(path);
    }

    let _ = bridge.poll().expect("concurrent poll");
    let peak = commits.peak.load(Ordering::SeqCst);
    assert!(peak >= 2, "expected concurrent commits, saw peak {peak}");
    assert_eq!(
        peak, 8,
        "expected peak bounded to configured max_concurrent_checkpoints (8)"
    );

    let events = store.read_global(GlobalPosition(0), 2_000).expect("events");
    for number in 1..=10 {
        let session = resumable_session(number);
        let sess_events: Vec<&EventKind> = events
            .iter()
            .filter(|r| r.event.session_id == session)
            .map(|r| &r.event.kind)
            .collect();
        let art_pos = sess_events
            .iter()
            .position(|k| {
                matches!(
                    k,
                    EventKind::ArtifactCommitted {
                        reason: crate::event::CheckpointReason::TurnStopped,
                        ..
                    }
                )
            })
            .expect("ArtifactCommitted present");
        let stop_pos = sess_events
            .iter()
            .position(|k| matches!(k, EventKind::TurnStopped { .. }))
            .expect("TurnStopped present");
        assert!(
            art_pos < stop_pos,
            "{session}: ArtifactCommitted ({art_pos}) must precede TurnStopped ({stop_pos})"
        );
    }
}

/// A log that, once armed, refuses the next `artifact.committed` with a
/// backend failure (not an unreachable database), then takes everything.
struct RefuseCommitLog {
    inner: Arc<MemoryStore>,
    armed: AtomicBool,
}

impl EventLog for RefuseCommitLog {
    fn append(&self, event: NewEvent) -> Result<crate::event::Appended, crate::port::StoreError> {
        if matches!(event.kind, EventKind::ArtifactCommitted { .. })
            && self.armed.swap(false, Ordering::SeqCst)
        {
            return Err(crate::port::StoreError::Backend(
                "refused artifact.committed".to_string(),
            ));
        }
        self.inner.append(event)
    }

    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<crate::event::EventRecord>, crate::port::StoreError> {
        self.inner.read_global(after, limit)
    }
}

/// The branch head of resumable agent `number`.
fn agent_head(store: &MemoryStore, number: u64) -> crate::id::CommitId {
    store
        .branch_head(&BranchName::for_agent(&resumable_agent(number)))
        .expect("head")
        .expect("branch")
}

/// Dirty each running session's workspace and end its turn in its
/// transcript, told to the watch. Returns the transcripts' paths.
fn end_turns_on_dirty_workspaces(
    store: &MemoryStore,
    watch: &MemoryWatch,
    numbers: &[u64],
) -> HashMap<SessionId, String> {
    let mut paths: HashMap<SessionId, String> = HashMap::new();
    let mut workspaces: HashMap<SessionId, WorkspaceId> = HashMap::new();
    for record in store.read_global(GlobalPosition(0), 1_000).expect("read") {
        match record.event.kind {
            EventKind::NativeSessionStarted {
                transcript_path: Some(path),
                ..
            } => {
                paths.insert(record.event.session_id, path);
            }
            EventKind::ExecutionStarted { workspace, .. } => {
                workspaces.insert(record.event.session_id, workspace);
            }
            _ => {}
        }
    }
    for number in numbers {
        let session = resumable_session(*number);
        store.mark_dirty(&workspaces[&session]);
        store.append_file(
            &paths[&session],
            &format!(
                "{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"t-{number}\"}}\n"
            ),
        );
        watch.changed(&paths[&session]);
    }
    paths
}

#[test]
fn act_that_stops_early_keeps_the_later_sessions_precommitted_checkpoints() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let log = Arc::new(RefuseCommitLog {
        inner: store.clone(),
        armed: AtomicBool::new(false),
    });
    let watch = Arc::new(MemoryWatch::new());
    let mut config = BridgeConfig::new("tester");
    config.watch = Some(watch.clone());
    let numbers = [1_u64, 2, 3];
    let ids: Vec<CommandId> = numbers
        .iter()
        .map(|number| submit_resumable_start(&store, *number, "", READY))
        .collect();
    let mut bridge = Bridge::new(
        log.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);
    drive_work(&mut bridge, &store, || {
        ids.iter().all(|id| command_outcome(&store, *id).is_some())
    });
    let paths = end_turns_on_dirty_workspaces(&store, &watch, &numbers);

    let recorded = || {
        store
            .read_global(GlobalPosition(0), 2_000)
            .expect("events")
            .into_iter()
            .filter(|record| matches!(record.event.kind, EventKind::ArtifactCommitted { .. }))
            .count()
    };
    let before = recorded();
    // Every turn end is precommitted in parallel; the first session's
    // record is refused, so the pass stops there.
    log.armed.store(true, Ordering::SeqCst);
    assert!(
        matches!(bridge.poll(), Err(StoreError::Backend(_))),
        "the refused append stops the pass"
    );
    assert_eq!(recorded(), before, "no checkpoint was recorded yet");
    // Every session's branch moved, and every session's commit waits to
    // be recorded, the later ones' too.
    for number in numbers {
        let session = resumable_session(number);
        let head = agent_head(&store, number);
        let waiting = bridge
            .unrecorded_commits_lock()
            .get(&session)
            .cloned()
            .unwrap_or_default();
        assert!(
            waiting.iter().any(|event| matches!(
                &event.kind,
                EventKind::ArtifactCommitted { artifact, .. } if artifact.commit == head
            )),
            "{session}: its precommitted {head} waits to be recorded: {waiting:?}"
        );
    }

    // The next pass records each checkpoint before its turn's end.
    for number in numbers {
        watch.changed(&paths[&resumable_session(number)]);
    }
    bridge.poll().expect("next poll");
    let events = store.read_global(GlobalPosition(0), 2_000).expect("events");
    for number in numbers {
        let session = resumable_session(number);
        let head = agent_head(&store, number);
        let kinds: Vec<&EventKind> = events
            .iter()
            .filter(|record| record.event.session_id == session)
            .map(|record| &record.event.kind)
            .collect();
        let committed = kinds
            .iter()
            .position(|kind| {
                matches!(
                    kind,
                    EventKind::ArtifactCommitted { artifact, .. } if artifact.commit == head
                )
            })
            .unwrap_or_else(|| panic!("{session}: {head} recorded"));
        let stopped = kinds
            .iter()
            .position(|kind| matches!(kind, EventKind::TurnStopped { .. }))
            .unwrap_or_else(|| panic!("{session}: turn.stopped recorded"));
        assert!(
            committed < stopped,
            "{session}: artifact.committed ({committed}) precedes turn.stopped ({stopped})"
        );
    }
}
