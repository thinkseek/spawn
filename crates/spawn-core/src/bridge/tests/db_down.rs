//! #360 contract tests: a database that cannot be reached must propagate
//! [`StoreError::Unreachable`] out of the Bridge's best-effort side-record
//! paths instead of being compressed into a warning or an `is_ok()` and
//! continuing the pass against a dead log.
//!
//! Each test arms a wrapper store that answers every log read/append with
//! the `database unreachable` error and asserts the specific swallow site
//! now fails closed. The wrappers delegate to the in-memory store when the
//! fault is disarmed, so the same worlds build and settle exactly as the
//! rest of the Bridge suite.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::rig::World;
use crate::bridge::report::TickReport;
use crate::command::Claimed;
use crate::event::{Appended, EventRecord, GlobalPosition, NewEvent};
use crate::id::{AgentId, CommandId, SessionId};
use crate::memory::MemoryStore;
use crate::port::{
    ArchiveError, EventLog, ServerSeen, StoreError, TerminalServer, TranscriptArchive,
};
use crate::transcripts::ArchiveProgress;

/// A log over the memory store that can be switched to a fully unreachable
/// database. When `down` is set, `append` and `read_global` return
/// [`StoreError::Unreachable`] (whose text carries the `database unreachable`
/// prefix [`crate::port::is_unreachable`] matches); otherwise it delegates.
struct DownLog {
    inner: Arc<MemoryStore>,
    down: AtomicBool,
}

impl DownLog {
    fn new(inner: Arc<MemoryStore>, down: bool) -> Arc<Self> {
        Arc::new(Self {
            inner,
            down: AtomicBool::new(down),
        })
    }

    fn cut() -> StoreError {
        StoreError::Unreachable("simulated database outage".to_string())
    }
}

impl EventLog for DownLog {
    fn append(&self, event: NewEvent) -> Result<Appended, StoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Self::cut());
        }
        EventLog::append(self.inner.as_ref(), event)
    }

    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(Self::cut());
        }
        EventLog::read_global(self.inner.as_ref(), after, limit)
    }
}

/// A transcript archive over the memory archive whose `put_progress` reports
/// an unreachable store (the archive progress record is a DB-adjacent write
/// at the bridge border). Every other method delegates.
struct DownArchive {
    inner: Arc<MemoryStore>,
}

impl TranscriptArchive for DownArchive {
    fn copies(&self, agent: &AgentId, native: &str) -> Result<Vec<u64>, ArchiveError> {
        TranscriptArchive::copies(self.inner.as_ref(), agent, native)
    }

    fn read(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>, ArchiveError> {
        TranscriptArchive::read(self.inner.as_ref(), agent, native, copy, offset, limit)
    }

    fn append(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        at: u64,
        bytes: &[u8],
    ) -> Result<(), ArchiveError> {
        TranscriptArchive::append(self.inner.as_ref(), agent, native, copy, at, bytes)
    }

    fn put_progress(
        &self,
        _progress: &ArchiveProgress,
        _durable: bool,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError(
            "database unreachable: the archive progress store is down".to_string(),
        ))
    }

    fn progress(&self) -> Result<Vec<ArchiveProgress>, ArchiveError> {
        TranscriptArchive::progress(self.inner.as_ref())
    }

    fn source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
    ) -> Result<Option<crate::transcripts::CopySource>, ArchiveError> {
        TranscriptArchive::source(self.inner.as_ref(), agent, native, copy)
    }

    fn put_source(
        &self,
        agent: &AgentId,
        native: &str,
        copy: usize,
        source: &crate::transcripts::CopySource,
    ) -> Result<(), ArchiveError> {
        TranscriptArchive::put_source(self.inner.as_ref(), agent, native, copy, source)
    }
}

fn session_one() -> SessionId {
    SessionId::new("session_one").expect("session")
}

fn agent_one() -> AgentId {
    AgentId::new("agent_one").expect("agent")
}

/// The loop-facing contract: once the log is unreachable, a `work()` pass
/// ends with the unreachable error instead of continuing. The CLI loop maps
/// this to `Sessions::Lost` and reconnects (#360).
#[test]
fn a_dead_log_ends_work_with_unreachable() {
    let mut world = World::new();
    let log = DownLog::new(world.store.clone(), true);
    world.bridge.log = log;
    let error = world
        .bridge
        .work()
        .expect_err("a dead database must end the work pass");
    assert!(
        crate::port::is_unreachable(&error.to_string()),
        "expected an unreachable error, got {error:?}"
    );
    assert!(matches!(error, StoreError::Unreachable(_)));
}

/// mounting.rs `reap_cancelled_mounts` used `self.catch_up().is_ok()`,
/// turning a lost database into `caught_up = false` and continuing mount
/// cleanup against a log it could not read. It now propagates.
#[test]
fn reaping_cancelled_mounts_propagates_unreachable_catch_up() {
    let mut world = World::new();
    let log = DownLog::new(world.store.clone(), true);
    world.bridge.log = log;
    // Reuse the settled session's valid workspace id (WorkspaceId has a
    // sandbox:path format); the sweep fails at catch-up before touching it.
    let ws = world
        .bridge
        .sessions
        .get(&session_one())
        .and_then(|view| view.active.as_ref())
        .map(|active| active.workspace.clone())
        .expect("session_one has an active workspace");
    world
        .bridge
        .abandoned_mounts
        .push(crate::bridge::mounts::AbandonedMount {
            agent_id: agent_one(),
            session_id: session_one(),
            command_id: CommandId(900_100_001),
            workspace: ws,
            unmounted: false,
            recorded_generation: None,
        });
    let error = world
        .bridge
        .reap_cancelled_mounts()
        .expect_err("catch-up failure must propagate");
    assert!(crate::port::is_unreachable(&error.to_string()), "{error:?}");
}

/// prompting.rs `record_terminal_server` warned and continued when the
/// `execution.terminal_started` append failed; an unreachable log now ends
/// the launch path so the record is retried after reconnect.
#[test]
fn recording_the_terminal_server_propagates_unreachable_append() {
    let mut world = World::new();
    let session = session_one();
    let active = world
        .bridge
        .sessions
        .get(&session)
        .and_then(|view| view.active.clone())
        .expect("session_one runs");
    // Make the terminal host answer with a server so the method reaches the
    // append instead of returning at `Answers(None)`.
    world
        .store
        .set_terminal_server(ServerSeen::Answers(Some(TerminalServer {
            pid: 4242,
            started_at_ms: 1_000,
        })));
    world.bridge.terminals = world.store.clone();
    let log = DownLog::new(world.store.clone(), true);
    world.bridge.log = log;
    let claimed = Claimed {
        command_id: CommandId(1),
        attempt: 1,
        agent_id: agent_one(),
        session_id: session.clone(),
        principal: "tester".to_string(),
        created_at_ms: 1_000,
        action: serde_json::json!({"type": "key", "key": "enter"}),
    };
    let mut report = TickReport::default();
    let error = world
        .bridge
        .record_terminal_server(&claimed, &active, &mut report)
        .expect_err("the terminal-server record must not swallow a dead DB");
    assert!(crate::port::is_unreachable(&error.to_string()), "{error:?}");
}

/// archive.rs `record_archive_pass` pushed a warning on a failed archive
/// state append and kept the pending event in memory; an unreachable append
/// now propagates so the pass ends and the pending key is retried.
#[test]
fn recording_archive_state_propagates_unreachable_append() {
    let mut world = World::new();
    let session = session_one();
    let native = world
        .bridge
        .sessions
        .get(&session)
        .and_then(|view| view.native.clone())
        .unwrap_or_else(|| "native-session-one".to_string());
    let log = DownLog::new(world.store.clone(), true);
    world.bridge.log = log;
    // Seed an archive-state entry with no last-told failure so a Failed
    // pass builds a pending `archive.failed` event and reaches the append.
    world
        .bridge
        .archive_events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            (agent_one(), native.clone()),
            crate::bridge::archive_state::ArchiveEvents::default(),
        );
    let pass = crate::bridge::archive_state::Pass::Failed("transcript read failed".to_string());
    let mut report = TickReport::default();
    let error = world
        .bridge
        .record_archive_pass(
            &agent_one(),
            &session,
            Some(&crate::id::ExecutionId::for_command(CommandId(1))),
            &native,
            &pass,
            &mut report,
        )
        .expect_err("archive state append failure must propagate when the DB is unreachable");
    assert!(crate::port::is_unreachable(&error.to_string()), "{error:?}");
}

/// archive.rs `keep_archive` warned when `put_progress` failed; an archive
/// port that reports the database unreachable now propagates as
/// [`StoreError::Unreachable`] instead of continuing.
#[test]
fn keeping_archive_propagates_unreachable_progress_write() {
    let mut world = World::with_archive();
    let session = session_one();
    let mut active = world
        .bridge
        .sessions
        .get(&session)
        .and_then(|view| view.active.clone())
        .expect("session_one runs");
    // The log stays healthy (the copy/state appends succeed); only the
    // archive progress port reports the database as unreachable.
    let log = DownLog::new(world.store.clone(), false);
    world.bridge.log = log;
    world.bridge.transcripts = Some(Arc::new(DownArchive {
        inner: world.store.clone(),
    }));
    let mut report = TickReport::default();
    let error = world
        .bridge
        .keep_archive(&agent_one(), &session, &mut active, false, &mut report)
        .expect_err("an unreachable archive progress write must fail the pass");
    assert!(matches!(error, StoreError::Unreachable(_)), "{error:?}");
    assert!(crate::port::is_unreachable(&error.to_string()), "{error:?}");
}

/// The fail-closed helper itself recognises the prefix the SQL/store layers
/// put on every [`StoreError::Unreachable`] text, including when a `during`
/// wrapper leads with context.
#[test]
fn is_unreachable_matches_the_prefixed_text() {
    assert!(crate::port::is_unreachable(
        &StoreError::Unreachable("cut".into()).to_string()
    ));
    let wrapped = StoreError::Unreachable("cut".into()).during("record archive progress");
    assert!(crate::port::is_unreachable(&wrapped.to_string()));
    assert!(!crate::port::is_unreachable(
        &StoreError::Backend("refused".into()).to_string()
    ));
    assert!(!crate::port::is_unreachable("connection reset by peer"));
}
