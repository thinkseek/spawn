#![cfg(test)]
//! The test world: a Bridge over in-memory stores, a manual clock and a
//! scripted terminal host, and the drivers that run it.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::hosts::{Counted, READY};
use super::{Bridge, BridgeConfig};
use crate::command::{CommandAction, Outcome, Submission};
use crate::event::{ENGINE, EventKind, GlobalPosition};
use crate::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
};
use crate::memory::{MemoryStore, MemoryWatch};
use crate::port::{CommandQueue, EventLog};
use crate::time::{ManualClock, Timestamp};

pub(super) fn resumable_agent(number: u64) -> AgentId {
    AgentId::new(format!("agent_start_{number}")).expect("agent")
}

pub(super) fn resumable_session(number: u64) -> SessionId {
    SessionId::new(format!("session_start_{number}")).expect("session")
}

pub(super) fn submit_resumable_start(
    store: &Arc<MemoryStore>,
    number: u64,
    prompt: &str,
    pane: &str,
) -> CommandId {
    let id = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: resumable_agent(number),
                session_id: resumable_session(number),
                idempotency_key: IdempotencyKey::new(format!("start-{number}")).expect("key"),
                action: CommandAction::Start {
                    engine: ENGINE.to_string(),
                    prompt: prompt.to_string(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: None,
                },
            },
        )
        .expect("submit");
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(id)),
        pane,
    );
    id
}

pub(super) fn command_outcome(store: &Arc<MemoryStore>, id: CommandId) -> Option<Outcome> {
    store
        .read_global(GlobalPosition(0), 100_000)
        .expect("read")
        .into_iter()
        .find_map(|record| match record.event.kind {
            EventKind::CommandFinished {
                command_id,
                succeeded,
                error,
                ..
            } if command_id == id => Some(if succeeded {
                Outcome::Succeeded
            } else {
                Outcome::Failed(error.unwrap_or_default())
            }),
            _ => None,
        })
}

/// Drive released claims with no wall-clock sleep. The memory clock is
/// deliberately bypassed by this test-only queue helper.
pub(super) fn drive_work(
    bridge: &mut Bridge,
    store: &Arc<MemoryStore>,
    mut done: impl FnMut() -> bool,
) {
    drive_until(bridge, store, |_| done());
}

pub(super) fn drive_until(
    bridge: &mut Bridge,
    store: &Arc<MemoryStore>,
    mut done: impl FnMut(&Bridge) -> bool,
) {
    for attempt in 0..1_024 {
        if done(bridge) {
            return;
        }
        bridge.work().expect("work");
        store.expire_leases();
        if attempt < 4 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(
        done(bridge),
        "the condition was not reached in 1,024 claims"
    );
}

/// Block until every mount worker the Bridge started has returned (over
/// a store that never gates a mount), so the next pass finds each one
/// finished whatever the load. No clock advances while it waits; the
/// real-time bound only turns a hang into a failure.
fn finish_mount_workers(bridge: &Bridge) {
    let deadline = std::time::Instant::now() + Duration::from_mins(2);
    while bridge
        .mounting
        .values()
        .any(|pending| !pending.handle.is_finished())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "a mount worker never returned"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A Bridge over one memory store, its clock, and a watch the test
/// drives. One start command has run in it: a session whose engine waits
/// at its prompt, its transcript known and watched.
pub(super) struct World {
    pub(super) store: Arc<MemoryStore>,
    pub(super) terminal: Arc<Counted>,
    pub(super) watch: Arc<MemoryWatch>,
    pub(super) clock: Arc<ManualClock>,
    pub(super) bridge: Bridge,
    /// The session's transcript.
    pub(super) path: String,
    /// Screens the log held once the start had settled: a test reads
    /// what was recorded after that.
    pub(super) record: usize,
    /// What the start's own tick reported.
    pub(super) first: Vec<String>,
}

impl World {
    pub(super) fn new() -> Self {
        Self::with_watch(Arc::new(MemoryWatch::new()))
    }

    /// A Bridge whose watch refuses every path: its files are read on
    /// every pass, so it never settles.
    pub(super) fn polled() -> Self {
        Self::build(Arc::new(MemoryWatch::refusing()), false)
    }

    fn with_watch(watch: Arc<MemoryWatch>) -> Self {
        Self::build(watch, true)
    }

    /// A Bridge that copies the transcripts into the store's archive.
    pub(super) fn with_archive() -> Self {
        Self::build_with(Arc::new(MemoryWatch::new()), true, true)
    }

    pub(super) fn config(watch: &Arc<MemoryWatch>) -> BridgeConfig {
        let mut config = BridgeConfig::new("tester");
        config.claude_projects = "/projects".to_string();
        config.screen_quiet = Duration::from_millis(500);
        config.screen_refresh = Duration::from_secs(30);
        config.watch = Some(watch.clone());
        config
    }

    /// The loop restarted: a new Bridge over the same store, archive and
    /// clock, rebuilt from the log (and the archive's records).
    pub(super) fn restart(&mut self) {
        let watch = Arc::new(MemoryWatch::new());
        self.watch = watch.clone();
        self.bridge = Bridge::new(
            self.store.clone(),
            self.store.clone(),
            self.store.clone(),
            self.terminal.clone(),
            Self::config(&watch),
        )
        .with_clock(self.clock.clone())
        .with_transcript_archive(self.store.clone());
        self.bridge.recover().expect("recover");
    }

    pub(super) fn build(watch: Arc<MemoryWatch>, settle: bool) -> Self {
        Self::build_with(watch, settle, false)
    }

    fn build_with(watch: Arc<MemoryWatch>, settle: bool, archive: bool) -> Self {
        let clock: Arc<ManualClock> = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new("shop", clock.clone()));
        let terminal = Arc::new(Counted {
            inner: store.clone(),
            captures: Mutex::new(0),
            delayed: Mutex::new(HashSet::new()),
            keys: Mutex::new(Vec::new()),
            read_paths: Mutex::new(Vec::new()),
            runner_fails: std::sync::atomic::AtomicBool::new(false),
            runner_failures: std::sync::atomic::AtomicUsize::new(0),
            kill_fails: std::sync::atomic::AtomicBool::new(false),
        });
        let mut bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            terminal.clone(),
            Self::config(&watch),
        )
        .with_clock(clock.clone());
        if archive {
            bridge = bridge.with_transcript_archive(store.clone());
        }
        let execution = ExecutionId::for_command(CommandId(1));
        store.set_pane(&TerminalName::for_execution(&execution), READY);
        store
            .submit(
                &Principal::new("tester").expect("principal"),
                &Submission {
                    agent_id: AgentId::new("agent_one").expect("agent"),
                    session_id: SessionId::new("session_one").expect("session"),
                    idempotency_key: IdempotencyKey::new("start").expect("key"),
                    action: CommandAction::Start {
                        engine: ENGINE.to_string(),
                        prompt: String::new(),
                        parent_session_id: None,
                        from: None,
                        model: None,
                        charter: None,
                        model_label: None,
                    },
                },
            )
            .expect("submit");
        let mut first = Vec::new();
        let path = loop {
            if let Some(path) = store
                .read_global(GlobalPosition(0), 100)
                .expect("read")
                .into_iter()
                .find_map(|record| match record.event.kind {
                    EventKind::NativeSessionStarted {
                        transcript_path, ..
                    } => transcript_path,
                    _ => None,
                })
            {
                break path;
            }
            first.extend(bridge.tick().expect("the start's tick").warnings);
            // The mount runs on a worker thread: wait for it before the
            // next pass, so the number of passes, and so the clock this
            // world starts at, do not depend on how soon the thread ran.
            finish_mount_workers(&bridge);
            clock.advance(super::MOUNT_POLL_RETRY);
        };
        let mut world = Self {
            store,
            terminal,
            watch,
            clock,
            bridge,
            path,
            record: 0,
            first,
        };
        // Two readings in a row: the screen at the prompt is recorded.
        if settle {
            world.settle();
        }
        world.record = world.all_screens().len();
        world
    }

    /// One pass of the loop: the Bridge's reading of the log and the
    /// queue, then its reading of the engines' files and screens.
    pub(super) fn tick(&mut self) -> Vec<String> {
        let (report, _) = self.bridge.work().expect("work");
        let mut warnings = report.warnings;
        warnings.extend(self.bridge.poll().expect("poll").warnings);
        warnings
    }

    pub(super) fn pass(&mut self) -> usize {
        let before = self.terminal.captures();
        self.tick();
        self.terminal.captures() - before
    }

    /// Passes until nothing is captured any more.
    pub(super) fn settle(&mut self) {
        for _ in 0..6 {
            if self.pass() == 0 {
                return;
            }
        }
        panic!("the Bridge kept capturing an idle session");
    }

    pub(super) fn advance(&self, millis: u64) {
        self.clock.advance(Duration::from_millis(millis));
    }

    /// Append whole lines of the engine's transcript, as the engine
    /// would, and let the watch say so.
    pub(super) fn engine_writes(&mut self, lines: &str) {
        self.store.append_file(&self.path, lines);
        self.watch.changed(&self.path);
    }

    /// The engine's lines the log holds.
    pub(super) fn engine_events(&self) -> Vec<&'static str> {
        self.store
            .read_global(GlobalPosition(0), 500)
            .expect("read")
            .into_iter()
            .filter(|record| record.event.source == crate::event::Source::Claude)
            .map(|record| record.event.kind.name())
            .collect()
    }

    /// The screen states the Bridge recorded since the start settled.
    pub(super) fn screens(&self) -> Vec<crate::screen::ScreenState> {
        let mut screens = self.all_screens();
        screens.drain(..self.record.min(screens.len()));
        screens
    }

    fn all_screens(&self) -> Vec<crate::screen::ScreenState> {
        self.store
            .read_global(GlobalPosition(0), 500)
            .expect("read")
            .into_iter()
            .filter_map(|record| match record.event.kind {
                EventKind::ScreenObserved { state, .. } => Some(state),
                _ => None,
            })
            .collect()
    }

    pub(super) fn set_pane(&self, pane: &str) {
        self.store.set_pane(
            &TerminalName::for_execution(&ExecutionId::for_command(CommandId(1))),
            pane,
        );
    }
}

/// The engine's line that ends a turn: a checkpoint, and the moment the
/// screen is about to turn back to its prompt.
pub(super) const TURN_LINE: &str =
    "{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"t1\"}\n";

/// Something the engine wrote during the turn (no checkpoint of a turn's
/// end, so nothing is committed).
pub(super) const TOOL_LINE: &str = "{\"type\":\"assistant\",\"uuid\":\"a1\",\"timestamp\":\"2099-01-01T00:00:00.000Z\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"Bash\"}]}}\n";

/// What a2f1ab397 records for [`claude_on_a_host_without_agent_readings_records_what_it_did_before`].
pub(super) const PINNED_SEQUENCE: [&str; 13] = [
    "command.accepted Gateway - cmd_1:accepted",
    "command.step Bridge - cmd_1:mounted",
    "execution.started Bridge exec_1 exec_1:started",
    "session.native_started Bridge exec_1 exec_1:native",
    "command.finished Gateway - cmd_1:finished",
    "screen.observed Bridge exec_1 - Ready \"❯\"",
    "tool.started Claude exec_1 toolu_1:started",
    "screen.observed Bridge exec_1 - Busy \"✽ Effecting… (esc to interrupt)\"",
    "screen.observed Bridge exec_1 - Permission \"❯ 1. main\"",
    "screen.observed Bridge exec_1 - Busy \"✽ Effecting… (esc to interrupt)\"",
    "screen.observed Bridge exec_1 - Busy \"✽ Effecting… (esc to interrupt)\"",
    "turn.stopped Claude exec_1 t1",
    "screen.observed Bridge exec_1 - Ready \"❯\"",
];

/// A terminal killed from outside ends its execution on the next pass,
/// as before: the fleet's liveness is one call per pass, not a capture
/// and not a call per agent.
/// A model call at `seconds` past the epoch, as Claude Code writes one.
pub(super) fn call_line(id: &str, seconds: u32) -> String {
    format!(
        "{{\"type\":\"assistant\",\"uuid\":\"{id}\",\"timestamp\":\"1970-01-01T00:00:{seconds:02}.000Z\",\
             \"message\":{{\"id\":\"msg_{id}\",\"model\":\"m\",\"usage\":{{\"input_tokens\":10,\
             \"output_tokens\":1}}}}}}\n"
    )
}

impl World {
    pub(super) fn agent() -> AgentId {
        AgentId::new("agent_one").expect("agent")
    }

    /// The archive's one progress record.
    pub(super) fn progress(&self) -> crate::transcripts::ArchiveProgress {
        let mut records =
            crate::port::TranscriptArchive::progress(self.store.as_ref()).expect("progress");
        assert_eq!(records.len(), 1, "one native session: {records:?}");
        records.remove(0)
    }

    pub(super) fn settling(&self, until_ms: i64) -> bool {
        crate::transcripts::settling(
            &crate::port::TranscriptArchive::progress(self.store.as_ref()).expect("progress"),
            until_ms,
        )
    }

    /// What the archive holds of the session's transcript.
    pub(super) fn archived(&self) -> String {
        let native = self.progress().native;
        let copies =
            crate::port::TranscriptArchive::copies(self.store.as_ref(), &Self::agent(), &native)
                .expect("copies");
        copies
            .iter()
            .enumerate()
            .map(|(copy, _)| {
                let bytes = crate::port::TranscriptArchive::read(
                    self.store.as_ref(),
                    &Self::agent(),
                    &native,
                    copy,
                    0,
                    usize::MAX,
                )
                .expect("read");
                String::from_utf8(bytes).expect("utf-8")
            })
            .collect()
    }
}
