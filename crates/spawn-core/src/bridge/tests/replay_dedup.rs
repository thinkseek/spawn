#![cfg(test)]
//! Restart replay dedup (incident 2026-12-06, `bridge.poll` 550 s storm):
//! a restarted Bridge recovers a log that already holds `Source::Claude`
//! transcript events, then reads the transcript again from offset 0. The
//! folded event keys must make the replay a no-op for appends and
//! checkpoints, while a genuinely new tail line is still ingested once.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::Bridge;
use super::rig::World;
use crate::event::{EventKind, EventRecord, GlobalPosition, NewEvent, Source};
use crate::id::{BranchName, CommitId, SessionId, WorkspaceId};
use crate::memory::{MemoryStore, MemoryWatch};
use crate::port::{Branch, Commit, EventLog, StoreError, WorkspaceError, WorkspaceStore};

/// Counts every `EventLog::append` call the restarted Bridge makes, with
/// separate counters for Claude transcript events and checkpoint records.
/// The inner store still applies the log's own `(session, source, key)`
/// dedup, so the counters measure the calls the fix eliminates.
struct CountingLog {
    inner: Arc<MemoryStore>,
    append_calls: AtomicUsize,
    claude_append_calls: AtomicUsize,
    artifact_append_calls: AtomicUsize,
}

impl CountingLog {
    fn new(inner: Arc<MemoryStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            append_calls: AtomicUsize::new(0),
            claude_append_calls: AtomicUsize::new(0),
            artifact_append_calls: AtomicUsize::new(0),
        })
    }

    fn reset(&self) {
        self.append_calls.store(0, Ordering::SeqCst);
        self.claude_append_calls.store(0, Ordering::SeqCst);
        self.artifact_append_calls.store(0, Ordering::SeqCst);
    }
}

impl EventLog for CountingLog {
    fn append(&self, event: NewEvent) -> Result<crate::event::Appended, StoreError> {
        self.append_calls.fetch_add(1, Ordering::SeqCst);
        if event.source == Source::Claude {
            self.claude_append_calls.fetch_add(1, Ordering::SeqCst);
        }
        if matches!(event.kind, EventKind::ArtifactCommitted { .. }) {
            self.artifact_append_calls.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.append(event)
    }

    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        self.inner.read_global(after, limit)
    }
}

/// Counts `WorkspaceStore::commit` calls (the checkpoint git precommits).
struct CountingWorkspaces {
    inner: Arc<MemoryStore>,
    commit_calls: AtomicUsize,
}

impl WorkspaceStore for CountingWorkspaces {
    fn project(&self) -> &str {
        self.inner.project()
    }

    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError> {
        self.inner.ensure_branch(branch, from)
    }

    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.inner.mount(branch)
    }

    fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId {
        self.inner.canonical(workspace)
    }

    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError> {
        self.commit_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.commit(workspace, message)
    }

    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.inner.unmount(workspace)
    }

    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.inner.is_mounted(workspace)
    }

    fn notices(&self, workspace: &WorkspaceId) -> Vec<String> {
        self.inner.notices(workspace)
    }

    fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]) {
        self.inner.notices_told(workspace, notices);
    }

    fn branch_head(&self, branch: &BranchName) -> Result<Option<CommitId>, WorkspaceError> {
        self.inner.branch_head(branch)
    }
}

/// Run one production-style pass on a Bridge built directly (the rig's
/// `World::tick` drives its own bridge; the restarted bridge is separate).
fn pass(bridge: &mut Bridge) {
    bridge.work().expect("work pass");
    bridge.poll().expect("poll pass");
}

fn follow_offset(bridge: &Bridge, session: &SessionId) -> Option<u64> {
    bridge
        .sessions
        .get(session)
        .and_then(|view| view.active.as_ref())
        .map(|active| active.follow.offset)
}

fn log_keys(store: &MemoryStore, session: &SessionId, source: Source) -> HashSet<String> {
    store
        .read_global(GlobalPosition(0), 10_000)
        .expect("read log")
        .into_iter()
        .filter(|record| record.event.session_id == *session && record.event.source == source)
        .filter_map(|record| record.event.source_event_id)
        .collect()
}

#[test]
#[allow(clippy::too_many_lines)] // phase 1 record, phase 2 restart replay, phase 3 new tail
fn restart_replay_of_recorded_claude_events_is_append_and_checkpoint_free() {
    // Phase 1: the settled World has one live session (`session_one` /
    // `agent_one` / `exec_1`) with its transcript path known and watched.
    let mut world = World::new();
    let session = SessionId::new("session_one").expect("session id");
    let workspace = world
        .store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read start log")
        .into_iter()
        .find_map(|record| match record.event.kind {
            EventKind::ExecutionStarted { workspace, .. } if record.event.session_id == session => {
                Some(workspace)
            }
            _ => None,
        })
        .expect("execution.started workspace");
    // Dirty the workspace so phase 1's first turn checkpoint creates a
    // commit and records `artifact.committed` before the turn.stopped.
    world.store.mark_dirty(&workspace);

    // A transcript full of events the previous Bridge already recorded:
    // two turn ends with stable keys plus tool/message lines between them.
    let replay = format!(
        "{tool1}\n{turn1}\n{tool2}\n{turn2}\n{text}\n",
        tool1 = r#"{"type":"assistant","uuid":"replay-a1","timestamp":"2099-01-01T00:00:00.000Z","message":{"content":[{"type":"tool_use","id":"replay-toolu-1","name":"Bash"}]}}"#,
        turn1 = r#"{"type":"system","subtype":"turn_duration","uuid":"replay-turn-1"}"#,
        tool2 = r#"{"type":"assistant","uuid":"replay-a2","timestamp":"2099-01-01T00:00:01.000Z","message":{"content":[{"type":"tool_use","id":"replay-toolu-2","name":"Read"}]}}"#,
        turn2 = r#"{"type":"system","subtype":"turn_duration","uuid":"replay-turn-2"}"#,
        text = r#"{"type":"assistant","uuid":"replay-a3","message":{"content":[{"type":"text","text":"the old turn's final words"}]}}"#,
    );
    let replay_len = replay.len() as u64;
    world.engine_writes(&replay);

    // Drive the original Bridge until it has ingested the whole replay.
    for _ in 0..32 {
        world.tick();
        if follow_offset(&world.bridge, &session) == Some(replay_len) {
            break;
        }
    }
    assert_eq!(
        follow_offset(&world.bridge, &session),
        Some(replay_len),
        "phase-1 Bridge must advance its follow offset to the replay EOF"
    );
    let old_keys = log_keys(&world.store, &session, Source::Claude);
    assert!(
        old_keys.contains("replay-turn-1") && old_keys.contains("replay-turn-2"),
        "phase 1 must record the replay turn keys: {old_keys:?}"
    );
    assert!(
        old_keys.len() >= 4,
        "expected at least four recorded Claude keys, got {old_keys:?}"
    );

    // Phase 2: the loop restarts — a brand-new Bridge over the same store,
    // clock, terminal host and a fresh watch, recovering from the log. This
    // mirrors `World::restart()` but with counting log/workspace wrappers.
    let counting_log = CountingLog::new(world.store.clone());
    let counting_ws = Arc::new(CountingWorkspaces {
        inner: world.store.clone(),
        commit_calls: AtomicUsize::new(0),
    });
    let watch2 = Arc::new(MemoryWatch::new());
    let mut bridge2 = Bridge::new(
        counting_log.clone(),
        world.store.clone(),
        counting_ws.clone(),
        world.terminal.clone(),
        World::config(&watch2),
    )
    .with_clock(world.clock.clone())
    .with_transcript_archive(world.store.clone());
    bridge2.recover().expect("restart recovery");
    // After recovery the rebuilt follow position starts at 0 (the incident:
    // `active.follow.offset` begins at 0 on restart).
    assert_eq!(
        follow_offset(&bridge2, &session),
        Some(0),
        "restarted Bridge must start following the transcript at offset 0"
    );
    counting_log.reset();
    counting_ws.commit_calls.store(0, Ordering::SeqCst);

    // Drive the restarted Bridge through the offset-0 replay to EOF.
    let mut reached_eof = false;
    for _ in 0..32 {
        pass(&mut bridge2);
        if follow_offset(&bridge2, &session) == Some(replay_len) {
            reached_eof = true;
            break;
        }
    }
    assert!(
        reached_eof,
        "restarted Bridge must read the offset-0 replay through to EOF"
    );

    // The storm is gone: every replayed Claude event was already in the log,
    // so the restarted Bridge made ZERO Claude append calls and ZERO
    // checkpoint commits/records for the old turns.
    assert_eq!(
        counting_log.claude_append_calls.load(Ordering::SeqCst),
        0,
        "replay must not call log.append for recorded Claude events"
    );
    assert_eq!(
        counting_log.artifact_append_calls.load(Ordering::SeqCst),
        0,
        "replay must not record redundant artifact.committed checkpoints"
    );
    assert_eq!(
        counting_ws.commit_calls.load(Ordering::SeqCst),
        0,
        "replay must not run redundant workspace commits"
    );
    // The folded seen set carries every old key for later passes.
    let seen = bridge2
        .sessions
        .get(&session)
        .map_or(0, |view| view.seen_claude_events.len());
    assert!(
        seen >= old_keys.len(),
        "view must retain the folded keys: {seen}"
    );

    // Phase 3: the engine writes a genuinely NEW tail line after the restart.
    // It must be ingested and appended exactly once (the dedup must not swallow
    // unseen events), and its turn checkpoint runs.
    let tail_line = r#"{"type":"system","subtype":"turn_duration","uuid":"replay-tail-turn-1"}"#;
    world
        .store
        .append_file(&world.path, &format!("{tail_line}\n"));
    watch2.changed(&world.path);
    let mut tail_recorded = false;
    for _ in 0..32 {
        pass(&mut bridge2);
        tail_recorded =
            log_keys(&world.store, &session, Source::Claude).contains("replay-tail-turn-1");
        if tail_recorded {
            break;
        }
    }
    assert!(
        tail_recorded,
        "a newly written tail turn line must still be appended"
    );
    assert_eq!(
        counting_log.claude_append_calls.load(Ordering::SeqCst),
        1,
        "only the new tail line may produce one Claude append call"
    );
    assert!(
        counting_ws.commit_calls.load(Ordering::SeqCst) >= 1,
        "the new unseen turn must run its checkpoint commit"
    );
}
