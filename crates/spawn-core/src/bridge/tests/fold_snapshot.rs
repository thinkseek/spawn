#![cfg(test)]
//! Goal 3 of `thinkseek/spawn#379`: per-session fold snapshots.
//!
//! The exact-equivalence contract: a cold Bridge that restores a persisted
//! snapshot at watermark `k` and folds only the tail `id > k` must reach the
//! same [`Bridge::fold_fingerprint`] as a cold Bridge that folds the whole
//! session ledger from event 0. Corrupt and version-mismatched rows must
//! fall back to the full replay and be healed by the recovery flush.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::Bridge;
use crate::bridge::BridgeConfig;
use crate::bridge::fold_snapshot::FOLD_SNAPSHOT_VERSION;
use crate::event::{CommandStep, EndCause, EventKind, ModelProfile, NewEvent, Source};
use crate::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{EventLog, FoldSnapshotRow, SessionFoldSnapshotStore, StoreError};
use crate::screen::ScreenState;
use crate::time::SystemClock;

/// An in-memory [`SessionFoldSnapshotStore`] with the same monotonic
/// watermark guard as the PostgreSQL compare-and-set upsert.
#[derive(Default)]
struct MemFoldStore {
    rows: std::sync::Mutex<HashMap<String, FoldSnapshotRow>>,
    load_calls: AtomicUsize,
    writes: AtomicUsize,
}

impl SessionFoldSnapshotStore for MemFoldStore {
    fn load_fold_snapshots(&self) -> Result<Vec<FoldSnapshotRow>, StoreError> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.rows.lock().unwrap().values().cloned().collect())
    }

    fn upsert_fold_snapshot(&self, row: &FoldSnapshotRow) -> Result<(), StoreError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        let mut rows = self.rows.lock().unwrap();
        if let Some(existing) = rows.get(&row.session_id)
            && existing.last_event_id > row.last_event_id
        {
            // A stale watermark must not replace a newer fold.
            return Ok(());
        }
        rows.insert(row.session_id.clone(), row.clone());
        Ok(())
    }
}

fn test_config() -> BridgeConfig {
    let mut config = BridgeConfig::new("fold-379-test");
    // The memory queue has no live-owner protocol to exercise here.
    config.recover_worker_leases = false;
    config
}

fn test_store() -> Arc<MemoryStore> {
    Arc::new(MemoryStore::new("fold-379", Arc::new(SystemClock)))
}

fn bridge_over(store: &Arc<MemoryStore>, snapshots: Option<Arc<MemFoldStore>>) -> Bridge {
    let bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        test_config(),
    );
    match snapshots {
        Some(snapshots) => bridge.with_fold_snapshot_store(snapshots),
        None => bridge,
    }
}

fn push(
    store: &MemoryStore,
    agent: &AgentId,
    session: &SessionId,
    execution: Option<&ExecutionId>,
    kind: EventKind,
) {
    store
        .append(NewEvent {
            agent_id: agent.clone(),
            session_id: session.clone(),
            execution_id: execution.cloned(),
            source: Source::Bridge,
            source_event_id: None,
            kind,
        })
        .expect("append the test event");
}

/// The prefix through a live, mid-turn execution: start, accepted command,
/// mount/typing steps, a message, a ready screen and a stopped turn.
fn seed_prefix(
    store: &MemoryStore,
    agent: &AgentId,
    session: &SessionId,
    execution: &ExecutionId,
    workspace: &WorkspaceId,
) {
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::ExecutionStarted {
            engine: crate::driver::DEFAULT.to_string(),
            workspace: workspace.clone(),
            command_id: CommandId(1),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: Some(128),
            launch: None,
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::CommandAccepted {
            command_id: CommandId(1),
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::CommandStepped {
            command_id: CommandId(1),
            step: CommandStep::Mounted,
            workspace: Some(workspace.clone()),
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::CommandStepped {
            command_id: CommandId(1),
            step: CommandStep::Typed,
            workspace: None,
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::MessageReceived {},
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::ScreenObserved {
            state: ScreenState::Ready,
            evidence: "prompt ready".to_string(),
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::TurnStopped {
            input_tokens: Some(11),
            output_tokens: Some(22),
        },
    );
}

/// The tail after the snapshot point: a key press, a busy screen, another
/// turn end, the execution end (which drops the active view) and the
/// command finish.
fn append_tail(store: &MemoryStore, agent: &AgentId, session: &SessionId, execution: &ExecutionId) {
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::CommandStepped {
            command_id: CommandId(1),
            step: CommandStep::Pressed,
            workspace: None,
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::ScreenObserved {
            state: ScreenState::Busy,
            evidence: "turn running".to_string(),
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::TurnStopped {
            input_tokens: Some(3),
            output_tokens: Some(4),
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::ExecutionEnded {
            cause: EndCause::Exited,
            exit_code: Some(0),
            signal: None,
            evidence: None,
        },
    );
    push(
        store,
        agent,
        session,
        Some(execution),
        EventKind::CommandFinished {
            command_id: CommandId(1),
            succeeded: true,
            error: None,
        },
    );
}

fn max_event_id(store: &MemoryStore, session: &SessionId) -> u64 {
    store
        .read_global(crate::event::GlobalPosition(0), 10_000)
        .expect("read the log")
        .into_iter()
        .filter(|record| &record.event.session_id == session)
        .map(|record| record.position.0)
        .max()
        .unwrap_or(0)
}

fn ids() -> (AgentId, SessionId, ExecutionId, WorkspaceId) {
    (
        AgentId::new("agent_379").expect("agent"),
        SessionId::new("session_379").expect("session"),
        ExecutionId::new("exec_379_1").expect("execution"),
        WorkspaceId::new("local:/tmp/iss-379-fold-ws").expect("workspace"),
    )
}

/// Build the prefix log and the snapshot a first recovery persisted.
fn prefix_with_snapshot() -> (Arc<MemoryStore>, Arc<MemFoldStore>, SessionId) {
    let store = test_store();
    let snapshots = Arc::new(MemFoldStore::default());
    let (agent, session, execution, workspace) = ids();
    seed_prefix(&store, &agent, &session, &execution, &workspace);

    let mut first = bridge_over(&store, Some(snapshots.clone()));
    first.recover().expect("prefix recovery");
    let rows = snapshots.rows.lock().unwrap();
    assert_eq!(rows.len(), 1, "one snapshot row per session");
    let row = rows.get(session.as_str()).expect("the session row");
    assert_eq!(row.fold_version, FOLD_SNAPSHOT_VERSION);
    assert!(row.payload.starts_with(
        format!("spawn-session-fold-snapshot {FOLD_SNAPSHOT_VERSION} {session} ").as_bytes()
    ));
    assert_eq!(row.last_event_id, max_event_id(&store, &session));
    drop(rows);
    (store, snapshots, session)
}

#[test]
fn recovery_without_a_tail_sends_no_snapshots() {
    let (store, snapshots, _) = prefix_with_snapshot();
    let before = snapshots.writes.load(Ordering::SeqCst);
    bridge_over(&store, Some(snapshots.clone()))
        .recover()
        .expect("recover");
    assert_eq!(snapshots.writes.load(Ordering::SeqCst), before);
}

#[test]
fn snapshot_plus_tail_folds_exactly_like_full_replay() {
    let (store, snapshots, session) = prefix_with_snapshot();
    let prefix_watermark = snapshots
        .rows
        .lock()
        .unwrap()
        .get(session.as_str())
        .expect("prefix snapshot row")
        .last_event_id;
    let (agent, _, execution, _) = ids();
    append_tail(&store, &agent, &session, &execution);
    let tail_watermark = max_event_id(&store, &session);

    // Oracle: a cold Bridge with no snapshot cache folds all 12 events.
    let mut full = bridge_over(&store, None);
    full.recover().expect("full recovery");
    let full_fingerprint = full.fold_fingerprint();

    // Snapshot path: a fresh Bridge restores the prefix snapshot and folds
    // only the five tail records.
    let loads_before_resume = snapshots.load_calls.load(Ordering::SeqCst);
    let mut resumed = bridge_over(&store, Some(snapshots.clone()));
    resumed.recover().expect("snapshot recovery");
    assert_eq!(
        snapshots.load_calls.load(Ordering::SeqCst) - loads_before_resume,
        1,
        "the recovery loaded the snapshot rows once"
    );
    assert_eq!(
        resumed.fold_watermarks.get(&session),
        Some(&prefix_watermark),
        "the restored watermark must gate the prefix skip"
    );
    assert_eq!(
        resumed.fold_fingerprint(),
        full_fingerprint,
        "snapshot + tail must be the exact fold of event 0"
    );

    // The recovery flushed the refreshed snapshot at the new watermark.
    let rows = snapshots.rows.lock().unwrap();
    let row = rows.get(session.as_str()).expect("the healed row");
    assert_eq!(row.last_event_id, tail_watermark);
    assert_eq!(row.fold_version, FOLD_SNAPSHOT_VERSION);
}

#[test]
fn corrupt_snapshot_falls_back_to_full_replay_and_heals() {
    let (store, snapshots, session) = prefix_with_snapshot();
    let (agent, _, execution, _) = ids();
    append_tail(&store, &agent, &session, &execution);

    let mut full = bridge_over(&store, None);
    full.recover().expect("full recovery");
    let full_fingerprint = full.fold_fingerprint();

    // Damage the persisted envelope bytes.
    {
        let mut rows = snapshots.rows.lock().unwrap();
        let row = rows.get_mut(session.as_str()).expect("row");
        row.payload = b"this is not a snapshot envelope".to_vec();
    }

    let mut resumed = bridge_over(&store, Some(snapshots.clone()));
    resumed.recover().expect("corrupt-snapshot recovery");
    assert_eq!(
        resumed.fold_fingerprint(),
        full_fingerprint,
        "a corrupt snapshot must fall back to the full fold"
    );

    // The recovery overwrote the damaged row with a valid snapshot.
    {
        let rows = snapshots.rows.lock().unwrap();
        let row = rows.get(session.as_str()).expect("healed row");
        assert_eq!(row.fold_version, FOLD_SNAPSHOT_VERSION);
        assert!(row.payload.starts_with(
            format!("spawn-session-fold-snapshot {FOLD_SNAPSHOT_VERSION} ").as_bytes()
        ));
    }

    // A further cold start on the healed snapshot agrees with the full fold.
    let mut again = bridge_over(&store, Some(snapshots.clone()));
    again.recover().expect("recovery on healed snapshot");
    assert_eq!(again.fold_fingerprint(), full_fingerprint);
}

#[test]
fn version_mismatched_snapshot_falls_back_to_full_replay_and_heals() {
    let (store, snapshots, session) = prefix_with_snapshot();
    let (agent, _, execution, _) = ids();
    append_tail(&store, &agent, &session, &execution);

    let mut full = bridge_over(&store, None);
    full.recover().expect("full recovery");
    let full_fingerprint = full.fold_fingerprint();

    // The row's version column names a future format.
    {
        let mut rows = snapshots.rows.lock().unwrap();
        let row = rows.get_mut(session.as_str()).expect("row");
        row.fold_version = FOLD_SNAPSHOT_VERSION + 100;
    }

    let mut resumed = bridge_over(&store, Some(snapshots.clone()));
    resumed.recover().expect("version-mismatch recovery");
    assert_eq!(
        resumed.fold_fingerprint(),
        full_fingerprint,
        "a version-mismatched snapshot must fall back to the full fold"
    );

    let rows = snapshots.rows.lock().unwrap();
    let row = rows.get(session.as_str()).expect("healed row");
    assert_eq!(
        row.fold_version, FOLD_SNAPSHOT_VERSION,
        "the heal flush writes the current version"
    );
}

#[test]
fn stale_watermark_upsert_does_not_regress_the_row() {
    let snapshots = Arc::new(MemFoldStore::default());
    let session = "session_379";
    snapshots
        .upsert_fold_snapshot(&FoldSnapshotRow {
            session_id: session.to_string(),
            fold_version: FOLD_SNAPSHOT_VERSION,
            last_event_id: 12,
            payload: b"new".to_vec(),
        })
        .expect("newer upsert");
    snapshots
        .upsert_fold_snapshot(&FoldSnapshotRow {
            session_id: session.to_string(),
            fold_version: FOLD_SNAPSHOT_VERSION,
            last_event_id: 7,
            payload: b"old".to_vec(),
        })
        .expect("stale upsert is a no-op, not an error");
    let rows = snapshots.rows.lock().unwrap();
    let row = rows.get(session).expect("one row");
    assert_eq!(row.last_event_id, 12);
    assert_eq!(row.payload, b"new");
}
