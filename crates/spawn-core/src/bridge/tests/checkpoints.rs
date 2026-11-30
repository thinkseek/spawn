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
use crate::id::{AgentId, BranchName, CommandId, CommitId, SessionId, WorkspaceId};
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

/// A log over the store whose `artifact.committed` appends fail, in order,
/// with the errors it was handed ([`Self::fail_next`]); once they are spent
/// it is the store.
struct FailingCommits {
    store: Arc<MemoryStore>,
    failures: std::sync::Mutex<std::collections::VecDeque<StoreError>>,
}

impl FailingCommits {
    fn fail_next(&self, errors: impl IntoIterator<Item = StoreError>) {
        self.failures.lock().expect("lock").extend(errors);
    }
}

impl EventLog for FailingCommits {
    fn append(&self, event: NewEvent) -> Result<crate::event::Appended, StoreError> {
        if matches!(event.kind, EventKind::ArtifactCommitted { .. })
            && let Some(error) = self.failures.lock().expect("lock").pop_front()
        {
            return Err(error);
        }
        self.store.append(event)
    }

    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<crate::event::EventRecord>, StoreError> {
        self.store.read_global(after, limit)
    }

    fn open_execution(
        &self,
        session: &SessionId,
    ) -> Result<Option<crate::event::EventRecord>, StoreError> {
        self.store.open_execution(session)
    }
}

/// The world's loop restarted over a log that fails the appends it is
/// told to ([`FailingCommits`]), the running session's screen read on every
/// pass: a pass that went on past a lost database reads it.
fn restart_over_failing_commits(world: &mut super::rig::World) -> Arc<FailingCommits> {
    let log = Arc::new(FailingCommits {
        store: world.store.clone(),
        failures: std::sync::Mutex::new(std::collections::VecDeque::new()),
    });
    let mut config = super::rig::World::config(&world.watch);
    config.screen_refresh = std::time::Duration::ZERO;
    world.bridge = Bridge::new(
        log.clone(),
        world.store.clone(),
        world.store.clone(),
        world.terminal.clone(),
        config,
    )
    .with_clock(world.clock.clone());
    world.bridge.recover().expect("recover");
    world.bridge.poll().expect("a pass before the fault");
    log
}

/// A checkpoint's `artifact.committed` of `agent`'s `session` whose append
/// failed, keyed `key`.
fn waiting_checkpoint(agent: &AgentId, session: &SessionId, key: &str) -> NewEvent {
    NewEvent {
        agent_id: agent.clone(),
        session_id: session.clone(),
        execution_id: None,
        source: crate::event::Source::Bridge,
        source_event_id: Some(key.to_string()),
        kind: EventKind::ArtifactCommitted {
            reason: crate::event::CheckpointReason::TurnStopped,
            artifact: crate::event::ArtifactRef {
                project: "shop".into(),
                branch: BranchName::for_agent(agent),
                commit: CommitId::new("0000000000000000000000000000000000000001").expect("commit"),
            },
            files: Vec::new(),
        },
    }
}

fn waiting(bridge: &Bridge, session: &SessionId) -> usize {
    bridge
        .unrecorded_commits_lock()
        .get(session)
        .map_or(0, Vec::len)
}

fn recorded(store: &MemoryStore, key: &str) -> bool {
    store
        .read_global(GlobalPosition(0), 2_000)
        .expect("events")
        .iter()
        .any(|record| record.event.source_event_id.as_deref() == Some(key))
}

#[test]
fn a_lost_database_under_waiting_records_ends_the_pass_and_keeps_them() {
    let mut world = super::rig::World::new();
    let log = restart_over_failing_commits(&mut world);
    // No execution runs in this session: only the pass's flush of the
    // waiting records reaches it.
    let session = resumable_session(1);
    world.bridge.unrecorded_commits_lock().insert(
        session.clone(),
        vec![waiting_checkpoint(&resumable_agent(1), &session, "waits-1")],
    );
    let before = world.terminal.captures();
    log.fail_next([StoreError::Unreachable("cut".into())]);
    let lost = world.bridge.poll();
    assert!(matches!(lost, Err(StoreError::Unreachable(_))), "{lost:?}");
    assert_eq!(
        world.terminal.captures(),
        before,
        "no screen is read once the database is gone"
    );
    assert_eq!(
        waiting(&world.bridge, &session),
        1,
        "the record still waits"
    );
    // The database is back: the next pass appends it.
    world.bridge.poll().expect("the pass after the reconnect");
    assert_eq!(waiting(&world.bridge, &session), 0);
    assert!(recorded(&world.store, "waits-1"));
}

#[test]
fn a_lost_database_under_a_running_sessions_waiting_record_ends_the_pass() {
    let mut world = super::rig::World::new();
    let log = restart_over_failing_commits(&mut world);
    let agent = AgentId::new("agent_one").expect("agent");
    let session = SessionId::new("session_one").expect("session");
    world.bridge.unrecorded_commits_lock().insert(
        session.clone(),
        vec![waiting_checkpoint(&agent, &session, "waits-one")],
    );
    // A refusal holds up only its session: the flush and the session's own
    // retry warn, the pass goes on, and nothing of the session is read.
    log.fail_next([
        StoreError::Backend("refused".into()),
        StoreError::Backend("refused".into()),
    ]);
    let held_up = world.terminal.captures();
    let refused = world.bridge.poll().expect("a refusal is no lost database");
    let warned = refused
        .warnings
        .iter()
        .filter(|warning| warning.contains("a commit record waits"))
        .count();
    assert_eq!(warned, 2, "{:?}", refused.warnings);
    assert_eq!(waiting(&world.bridge, &session), 1);
    assert_eq!(
        world.terminal.captures(),
        held_up,
        "the session whose record the log refuses is not advanced"
    );
    // The flush meets a refusal, then the session's own retry meets the
    // database gone: the pass ends there.
    let before = world.terminal.captures();
    log.fail_next([
        StoreError::Backend("refused".into()),
        StoreError::Unreachable("cut".into()),
    ]);
    let lost = world.bridge.poll();
    assert!(matches!(lost, Err(StoreError::Unreachable(_))), "{lost:?}");
    assert_eq!(world.terminal.captures(), before);
    assert_eq!(
        waiting(&world.bridge, &session),
        1,
        "the record still waits"
    );
    world.bridge.poll().expect("the pass after the reconnect");
    assert_eq!(waiting(&world.bridge, &session), 0);
    assert!(recorded(&world.store, "waits-one"));
}

#[test]
fn a_lost_database_under_a_waiting_record_ends_an_end_attempt() {
    let mut world = super::rig::World::new();
    let log = restart_over_failing_commits(&mut world);
    let agent = AgentId::new("agent_one").expect("agent");
    let session = SessionId::new("session_one").expect("session");
    let active = world
        .bridge
        .sessions
        .get(&session)
        .and_then(|view| view.active.clone())
        .expect("session_one runs");
    world.bridge.unrecorded_commits_lock().insert(
        session.clone(),
        vec![waiting_checkpoint(&agent, &session, "waits-end")],
    );
    let ending = (crate::event::EndCause::Exited, Some(0), None);
    // A refusal: the end is warned and tried again.
    log.fail_next([StoreError::Backend("refused".into())]);
    let mut report = crate::bridge::TickReport::default();
    let refused = world.bridge.end(
        &agent,
        &session,
        &mut active.clone(),
        ending,
        false,
        &mut report,
    );
    assert!(matches!(refused, Ok(false)), "{refused:?}");
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    // The database gone: the attempt ends there, the record still waiting.
    log.fail_next([StoreError::Unreachable("cut".into())]);
    let lost = world.bridge.end(
        &agent,
        &session,
        &mut active.clone(),
        ending,
        false,
        &mut crate::bridge::TickReport::default(),
    );
    assert!(matches!(lost, Err(StoreError::Unreachable(_))), "{lost:?}");
    assert_eq!(waiting(&world.bridge, &session), 1);
}

#[test]
fn a_pass_that_loses_the_database_leaves_the_watch_news_for_the_next() {
    let mut world = super::rig::World::new();
    let log = restart_over_failing_commits(&mut world);
    world.engine_writes(&super::rig::call_line("before", 18));
    world.bridge.poll().expect("a pass before the fault");
    let before = world.engine_events().len();
    assert!(before > 0, "the watch works before the outage");
    let session = resumable_session(1);
    world.bridge.unrecorded_commits_lock().insert(
        session.clone(),
        vec![waiting_checkpoint(
            &resumable_agent(1),
            &session,
            "waits-watch",
        )],
    );
    // The engine writes, the watch says so, and the pass that drains the
    // watch loses the database at its first append.
    world.engine_writes(&super::rig::call_line("during", 19));
    log.fail_next([StoreError::Unreachable("cut".into())]);
    let lost = world.bridge.poll();
    assert!(matches!(lost, Err(StoreError::Unreachable(_))), "{lost:?}");
    // The database is back and the watch says nothing more: the line is
    // read all the same.
    world.bridge.poll().expect("the pass after the reconnect");
    assert!(recorded(&world.store, "waits-watch"));
    let after = world.engine_events().len();
    assert!(after > before, "model events {before} -> {after}");
}
