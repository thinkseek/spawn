//! An input to a busy session waits for its turn (design §5, objective
//! 015): recorded `waiting`, typed when the pane reads ready, oldest first,
//! at most once, and failed with the reason when the session's execution
//! ends first. Inputs of Spawn's own loops keep their contract: refused at
//! once while the pane is not ready. A key command (backlog P1) never
//! waits: it is pressed at once, overtaking a waiting input, at most once,
//! and leaves the inputs' order and answers alone.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use spawn_core::bridge::{Bridge, BridgeConfig, MAY_HAVE_TYPED, PANE_NOT_READY};
use spawn_core::command::{CommandAction, NamedKey, Submission};
use spawn_core::event::{CommandStep, ENGINE, EventKind, GlobalPosition, NewEvent, Source};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
    WorkspaceId,
};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{CommandQueue, EventLog, Launch, TerminalError, TerminalHost};
use spawn_core::time::{ManualClock, Timestamp};

const READY: &str = "❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";
const BUSY: &str = "✻ Churning… (esc to interrupt)\n❯ ";

/// The memory terminal, keeping every text that was submitted and every
/// key that was sent.
struct Recording {
    inner: Arc<MemoryStore>,
    typed: Mutex<Vec<String>>,
    staged: Mutex<Option<String>>,
    keys: Mutex<Vec<String>>,
}

impl TerminalHost for Recording {
    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        self.inner.start(launch)
    }

    fn stage_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        *self.staged.lock().expect("staged") = Some(text.to_string());
        self.inner.stage_text(terminal, workspace, text)
    }

    fn submit_staged(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        if let Some(text) = self.staged.lock().expect("staged").take() {
            self.typed.lock().expect("typed").push(text);
        }
        self.inner.submit_staged(terminal, workspace)
    }

    fn send_keys(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        self.inner.send_keys(terminal, workspace, keys)?;
        self.keys
            .lock()
            .expect("keys")
            .extend(keys.iter().map(|key| (*key).to_string()));
        Ok(())
    }

    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        self.inner.is_alive(terminal, workspace)
    }

    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        self.inner.capture_tail(terminal, workspace, lines)
    }

    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        self.inner.read_from(workspace, path, offset)
    }

    fn write_new(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError> {
        self.inner.write_new(workspace, path, bytes)
    }

    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.inner.terminate(terminal, workspace)
    }
}

struct Rig {
    store: Arc<MemoryStore>,
    host: Arc<Recording>,
    clock: Arc<ManualClock>,
    config: BridgeConfig,
    bridge: Bridge,
}

fn terminal() -> TerminalName {
    TerminalName::for_execution(&ExecutionId::for_command(CommandId(1)))
}

fn workspace() -> WorkspaceId {
    WorkspaceId::new("1:/workspaces/1").expect("valid workspace")
}

impl Rig {
    /// A live engine at its prompt (started by command 1, with no prompt),
    /// whose waiting inputs are claimed again after `retry`.
    fn new(retry: Duration) -> Self {
        let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
        let store = Arc::new(MemoryStore::new("shop", clock.clone()));
        store.set_pane(&terminal(), READY);
        let host = Arc::new(Recording {
            inner: store.clone(),
            typed: Mutex::default(),
            staged: Mutex::default(),
            keys: Mutex::default(),
        });
        let mut config = BridgeConfig::new("tester");
        config.ready_interval = Duration::ZERO;
        config.input_wait_retry = retry;
        let bridge = Self::bridge(&store, &host, &clock, &config);
        let mut rig = Self {
            store,
            host,
            clock,
            config,
            bridge,
        };
        rig.submit(
            "bb-harness",
            "key_start",
            CommandAction::Start {
                engine: ENGINE.to_string(),
                prompt: String::new(),
                parent_session_id: None,
                from: None,
                model: None,
                charter: None,
                model_label: None,
            },
        );
        for attempt in 0..1_024 {
            rig.tick();
            if rig.finished(1).is_some() {
                break;
            }
            rig.store.expire_leases();
            if attempt < 4 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(rig.finished(1).is_some_and(|(ok, _)| ok), "the start");
        rig
    }

    fn bridge(
        store: &Arc<MemoryStore>,
        host: &Arc<Recording>,
        clock: &Arc<ManualClock>,
        config: &BridgeConfig,
    ) -> Bridge {
        Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            host.clone(),
            config.clone(),
        )
        .with_clock(clock.clone())
    }

    /// The Bridge of a restarted loop: a new one, rebuilt from the log.
    fn restart(&mut self) {
        self.bridge = Self::bridge(&self.store, &self.host, &self.clock, &self.config);
        self.bridge.recover().expect("recover");
    }

    fn submit(&self, principal: &str, key: &str, action: CommandAction) {
        self.store
            .submit(
                &Principal::new(principal).expect("valid principal"),
                &Submission {
                    agent_id: AgentId::new("agent_one").expect("valid agent"),
                    session_id: SessionId::new("session_one").expect("valid session"),
                    idempotency_key: IdempotencyKey::new(key).expect("valid key"),
                    action,
                },
            )
            .expect("submit");
    }

    fn say(&self, principal: &str, key: &str, text: &str) {
        self.submit(
            principal,
            key,
            CommandAction::Input {
                text: text.to_string(),
                tags: Vec::new(),
            },
        );
    }

    fn tick(&mut self) {
        self.bridge.tick().expect("tick");
    }

    fn pane(&self, pane: &str) {
        self.store.set_pane(&terminal(), pane);
    }

    /// The engine's turn for what was typed: busy, then at its prompt again,
    /// each read by the Bridge on two ticks (a screen is recorded once two
    /// readings agree).
    fn turn(&mut self) {
        self.pane(BUSY);
        self.tick();
        self.tick();
        self.pane(READY);
        self.tick();
        self.tick();
    }

    fn events(&self) -> Vec<EventKind> {
        self.store
            .read_global(GlobalPosition(0), 10_000)
            .expect("read")
            .into_iter()
            .map(|record| record.event.kind)
            .collect()
    }

    /// `(succeeded, error)` of the command's finish, if it finished.
    fn finished(&self, command: u64) -> Option<(bool, String)> {
        self.events().into_iter().find_map(|kind| match kind {
            EventKind::CommandFinished {
                command_id,
                succeeded,
                error,
                ..
            } if command_id == CommandId(command) => Some((succeeded, error.unwrap_or_default())),
            _ => None,
        })
    }

    fn steps(&self, command: u64) -> Vec<CommandStep> {
        self.events()
            .into_iter()
            .filter_map(|kind| match kind {
                EventKind::CommandStepped {
                    command_id, step, ..
                } if command_id == CommandId(command) => Some(step),
                _ => None,
            })
            .collect()
    }

    /// What was typed, as typed: each text with its marker.
    fn typed_raw(&self) -> Vec<String> {
        self.host.typed.lock().expect("typed").clone()
    }

    /// What was typed, each text without the marker it must end with
    /// (`[spawn message #<command>]`), then the line that says how to answer
    /// it: both after a space, on the text's own line, when the text is one
    /// line; the marker on a line of its own after a blank line, and the
    /// answer on the next, when it is several. The place does not depend on
    /// what the pane reads.
    fn typed(&self) -> Vec<String> {
        self.typed_raw()
            .iter()
            .map(|text| {
                let at = text
                    .rfind("[spawn message #")
                    .unwrap_or_else(|| panic!("{text:?} ends with no marker"));
                let (before, rest) = text.split_at(at);
                let close = rest
                    .find(']')
                    .unwrap_or_else(|| panic!("{text:?} ends with no marker"));
                let after = &rest[close + 1..];
                let several = before
                    .strip_suffix("\n\n")
                    .filter(|body| body.contains('\n'));
                let (body, answer) = if let Some(body) = several {
                    let answer = after.strip_prefix('\n').unwrap_or_else(|| {
                        panic!("{text:?}: the answer line follows the marker's own line")
                    });
                    (body, answer)
                } else {
                    let body = before.strip_suffix(' ').unwrap_or_else(|| {
                        panic!("{text:?}: a one-line text carries its marker after a space")
                    });
                    let answer = after.strip_prefix(' ').unwrap_or_else(|| {
                        panic!("{text:?}: a one-line text carries its answer line after a space")
                    });
                    assert!(
                        !body.contains('\n'),
                        "{text:?}: a text of several lines carries its marker on a line of its own"
                    );
                    (body, answer)
                };
                assert!(
                    answer.contains("spawn ack ") && !answer.contains('\n'),
                    "{text:?} ends with no answer line"
                );
                body.to_string()
            })
            .collect()
    }

    fn press(&self, principal: &str, key: &str, named: NamedKey) {
        self.submit(principal, key, CommandAction::Key { key: named });
    }

    fn keys(&self) -> Vec<String> {
        self.host.keys.lock().expect("keys").clone()
    }
}

/// An input to a busy pane is recorded `waiting` once and left unfinished,
/// with nothing typed, however often it is tried; once the pane reads
/// ready it is typed, once, and succeeds.
#[test]
fn an_input_to_a_busy_pane_waits_then_is_typed_once_the_pane_is_ready() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.pane(BUSY);
    rig.say("human", "note-one", "the note");
    for _ in 0..4 {
        rig.tick();
    }
    assert_eq!(rig.finished(2), None, "it waits, unfinished");
    assert_eq!(rig.steps(2), [CommandStep::Waiting], "recorded once");
    assert!(rig.typed().is_empty(), "nothing typed into a busy pane");

    rig.pane(READY);
    rig.tick();
    assert_eq!(rig.finished(2), Some((true, String::new())));
    assert_eq!(
        rig.steps(2),
        [
            CommandStep::Waiting,
            CommandStep::Typing,
            CommandStep::Typed
        ]
    );
    assert_eq!(rig.typed(), ["the note"]);
    for _ in 0..3 {
        rig.tick();
    }
    assert_eq!(rig.typed(), ["the note"], "typed once");
}

/// A one-line input into a pane that reads lines carries its marker on its
/// line, and the answer line after it: pasted, it is one line, and the
/// engine takes it at the Bridge's Enter, marker and answer and all. On a
/// line of its own the marker (and the answer line) made the paste several
/// submissions, the text taken before the Enter (003, rev-e's
/// analysis-003-flake.md).
#[test]
fn a_one_line_input_into_a_pane_that_reads_lines_carries_its_marker_on_its_line() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.pane(READY);
    rig.say("human", "note-one", "edit-large");
    rig.tick();
    assert_eq!(rig.finished(2), Some((true, String::new())));
    let answer_two = spawn_core::message::answer_line(CommandId(2));
    assert_eq!(
        rig.typed_raw(),
        [format!("edit-large [spawn message #2] {answer_two}")]
    );
    // One line, so the pane takes the paste as one submission, at the Enter.
    assert!(!rig.typed_raw()[0].contains('\n'));
}

/// An input of several lines ends with its marker on a line of its own,
/// after a blank line, and the answer line on the next: the text's own line
/// breaks are lines whatever the marker does, and the marker stays apart
/// from the last of them.
#[test]
fn an_input_of_several_lines_carries_its_marker_on_a_line_of_its_own() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.pane(READY);
    rig.say("human", "note-two", "first line\nsecond line");
    rig.tick();
    assert_eq!(rig.finished(2), Some((true, String::new())));
    assert_eq!(
        rig.typed_raw(),
        [format!(
            "first line\nsecond line\n\n[spawn message #2]\n{}",
            spawn_core::message::answer_line(CommandId(2))
        )]
    );
}

/// Two waiting inputs are typed oldest first, each on a ready reading of
/// its own: the second waits while the first's turn runs, even though the
/// pane read ready right before the first was typed.
#[test]
fn two_waiting_inputs_are_typed_oldest_first_each_on_its_own_ready_reading() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.pane(BUSY);
    rig.say("human", "note-one", "first note");
    rig.say("spawn_supervisor", "note-two", "second note");
    rig.tick();
    rig.tick();
    assert_eq!(rig.steps(2), [CommandStep::Waiting]);
    assert_eq!(rig.steps(3), [CommandStep::Waiting]);

    rig.pane(READY);
    rig.tick();
    assert_eq!(rig.typed(), ["first note"], "the older one first, alone");
    assert_eq!(rig.finished(3), None, "the second waits for an answer");
    // The pane still shows the prompt the first was typed at: that ready
    // reading was consumed by it.
    rig.tick();
    assert_eq!(rig.typed(), ["first note"]);

    rig.turn();
    // Commands come before the screen in a tick: the next tick types it.
    rig.tick();
    assert_eq!(rig.typed(), ["first note", "second note"]);
    assert_eq!(rig.finished(2), Some((true, String::new())));
    assert_eq!(rig.finished(3), Some((true, String::new())));
}

/// The dispatcher's input to a busy pane fails at once as not ready and is
/// never recorded waiting; one sent behind a waiting input is refused, not
/// typed first, though the pane reads ready.
#[test]
fn a_dispatcher_input_is_refused_at_once_and_never_typed_before_a_waiting_one() {
    let mut rig = Rig::new(Duration::from_mins(1));
    rig.pane(BUSY);
    rig.say("spawn-dispatch", "deliver-7-0", "the task");
    rig.tick();
    let (succeeded, error) = rig.finished(2).expect("refused at once");
    assert!(!succeeded);
    assert!(
        error.contains(&format!("pane state Busy {PANE_NOT_READY}")),
        "{error}"
    );
    assert!(rig.steps(2).is_empty(), "never waiting: {:?}", rig.steps(2));

    rig.say("human", "note", "the note");
    rig.tick();
    assert_eq!(rig.steps(3), [CommandStep::Waiting]);
    // The pane is ready, but the human's input waits for its next claim.
    rig.pane(READY);
    rig.say("spawn-dispatch", "deliver-7-0-retry-1", "the task");
    rig.tick();
    let (succeeded, error) = rig.finished(4).expect("refused at once");
    assert!(!succeeded);
    assert!(error.contains(PANE_NOT_READY), "{error}");
    assert!(
        error.contains("cmd_3"),
        "names the input it waits behind: {error}"
    );
    assert!(
        rig.typed().is_empty(),
        "the dispatcher's input was not typed first"
    );

    rig.clock.advance(Duration::from_mins(1));
    rig.tick();
    assert_eq!(rig.typed(), ["the note"]);
}

/// A stop behind a waiting input is claimed and handled at once; the input
/// fails, never typed, saying the session was stopped. A later resume does
/// not revive it.
#[test]
fn a_stop_behind_a_waiting_input_is_handled_and_the_input_fails_as_stopped() {
    let mut rig = Rig::new(Duration::from_mins(1));
    rig.pane(BUSY);
    rig.say("human", "note", "the note");
    rig.tick();
    assert_eq!(rig.steps(2), [CommandStep::Waiting]);
    rig.submit("human", "stop", CommandAction::Stop {});
    rig.tick();
    assert_eq!(rig.finished(3), Some((true, String::new())), "the stop");
    let (succeeded, error) = rig.finished(2).expect("failed in the stop's tick");
    assert!(!succeeded);
    assert!(error.contains("stopped"), "{error}");
    assert!(!rig.steps(2).contains(&CommandStep::Typing));
    assert!(rig.typed().is_empty());
}

/// An engine that ends by itself (its terminal lost here) fails what waits
/// for it, with the cause.
#[test]
fn an_execution_that_ends_fails_its_waiting_input_with_the_cause() {
    let mut rig = Rig::new(Duration::from_mins(1));
    rig.pane(BUSY);
    rig.say("human", "note", "the note");
    rig.tick();
    assert_eq!(rig.steps(2), [CommandStep::Waiting]);
    rig.store
        .terminate(&terminal(), &workspace())
        .expect("the terminal goes");
    rig.tick();
    let (succeeded, error) = rig.finished(2).expect("failed in the end's tick");
    assert!(!succeeded);
    assert!(
        error.contains("the session's execution ended (lost) before the input was typed"),
        "{error}"
    );
    assert!(rig.typed().is_empty());
}

/// A restarted Bridge reads the waiting from the log: it keeps waiting and
/// types the input once the pane is ready, once.
#[test]
fn a_bridge_rebuilt_from_the_log_keeps_waiting_and_types_once() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.pane(BUSY);
    rig.say("human", "note", "the note");
    rig.tick();
    assert_eq!(rig.steps(2), [CommandStep::Waiting]);
    rig.restart();
    rig.tick();
    assert_eq!(rig.finished(2), None, "still waiting after the restart");
    assert_eq!(rig.steps(2), [CommandStep::Waiting], "not recorded again");
    rig.pane(READY);
    rig.tick();
    rig.tick();
    assert_eq!(rig.finished(2), Some((true, String::new())));
    assert_eq!(rig.typed(), ["the note"]);
}

/// A waiting input whose typing began and was never recorded done (the
/// Bridge died mid-typing) is never typed again: it fails as one that may
/// have been typed.
#[test]
fn a_waiting_input_with_typing_and_no_typed_fails_as_may_have_typed() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.pane(BUSY);
    rig.say("human", "note", "the note");
    rig.tick();
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("valid agent"),
            session_id: SessionId::new("session_one").expect("valid session"),
            execution_id: Some(ExecutionId::for_command(CommandId(1))),
            source: Source::Bridge,
            source_event_id: Some("cmd_2:typing".to_string()),
            kind: EventKind::CommandStepped {
                command_id: CommandId(2),
                step: CommandStep::Typing,
                workspace: None,
            },
        })
        .expect("the typing a dead Bridge recorded");
    rig.restart();
    rig.pane(READY);
    rig.tick();
    let (succeeded, error) = rig.finished(2).expect("failed");
    assert!(!succeeded);
    assert!(error.contains(MAY_HAVE_TYPED), "{error}");
    assert!(rig.typed().is_empty(), "never typed again");
}

/// A key is pressed at once in a busy pane, where an input waits: an Esc
/// sent after a person's waiting input overtakes it, with its own steps,
/// and the input is still typed once the pane reads ready (the key typed
/// nothing and answered nothing).
#[test]
fn a_key_is_pressed_at_once_in_a_busy_pane_and_overtakes_a_waiting_input() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.pane(BUSY);
    rig.say("human", "note-one", "the note");
    rig.tick();
    assert_eq!(rig.steps(2), [CommandStep::Waiting]);
    rig.press("human", "key-esc", NamedKey::Escape);
    rig.tick();
    assert_eq!(
        rig.finished(3),
        Some((true, String::new())),
        "the key, at once"
    );
    assert_eq!(rig.steps(3), [CommandStep::Pressing, CommandStep::Pressed]);
    assert_eq!(rig.keys(), ["Escape"]);
    assert_eq!(rig.finished(2), None, "the input still waits");
    assert!(rig.typed().is_empty());

    rig.pane(READY);
    rig.tick();
    assert_eq!(rig.finished(2), Some((true, String::new())));
    assert_eq!(rig.typed(), ["the note"]);
    assert_eq!(rig.keys(), ["Escape"], "pressed once");
}

/// A key leaves the inputs' rule alone: an input sent right after a key on
/// a ready pane is typed at once. Had the key recorded `typed`, the input
/// would wait for an answer (a turn) that a key never starts.
#[test]
fn a_key_does_not_hold_the_input_after_it() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.press("human", "key-down", NamedKey::Down);
    rig.press("human", "key-enter", NamedKey::Enter);
    rig.pane(READY);
    rig.say("human", "note-one", "after the keys");
    for _ in 0..3 {
        rig.tick();
        rig.pane(READY);
    }
    assert_eq!(rig.keys(), ["Down", "Enter"], "in the order sent");
    assert_eq!(rig.finished(2), Some((true, String::new())));
    assert_eq!(rig.finished(3), Some((true, String::new())));
    assert_eq!(rig.finished(4), Some((true, String::new())));
    assert_eq!(rig.steps(4), [CommandStep::Typing, CommandStep::Typed]);
    assert_eq!(rig.typed(), ["after the keys"]);
}

/// At most once: a key whose `pressing` was recorded and whose `pressed`
/// was not (the Bridge stopped between) is not sent again; it fails saying
/// it may have reached the pane.
#[test]
fn a_key_that_may_have_been_pressed_is_not_pressed_again() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.press("human", "key-y", NamedKey::Y);
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("valid agent"),
            session_id: SessionId::new("session_one").expect("valid session"),
            execution_id: Some(ExecutionId::for_command(CommandId(1))),
            source: Source::Bridge,
            source_event_id: Some("2:pressing".to_string()),
            kind: EventKind::CommandStepped {
                command_id: CommandId(2),
                step: CommandStep::Pressing,
                workspace: None,
            },
        })
        .expect("append");
    rig.restart();
    rig.tick();
    let (ok, error) = rig.finished(2).expect("finished");
    assert!(!ok);
    assert!(
        error.contains("the key y may have reached the pane"),
        "{error}"
    );
    assert!(rig.keys().is_empty(), "not sent again");
}

/// A key for a session that runs nothing fails with the reason and
/// presses nothing.
#[test]
fn a_key_for_a_stopped_session_fails_with_the_reason() {
    let mut rig = Rig::new(Duration::ZERO);
    rig.submit("human", "stop", CommandAction::Stop {});
    rig.tick();
    assert!(rig.finished(2).is_some_and(|(ok, _)| ok), "the stop");
    rig.press("spawn_supervisor", "key-esc", NamedKey::Escape);
    rig.tick();
    let (ok, error) = rig.finished(3).expect("finished");
    assert!(!ok);
    assert!(
        error.contains("session_one runs no execution: a key needs a running engine"),
        "{error}"
    );
    assert!(rig.steps(3).is_empty());
    assert!(rig.keys().is_empty());
}

/// Issue #145 Part 1: when an input is ingested mid-turn (or on a ready pane
/// whose brief Busy state was missed between scrapes), structured completion
/// signals (`message.taken`, `message.acted` with `execution_id: None`, or
/// `turn.stopped`) clear the unanswered-input latch even with zero
/// `screen.observed(Busy)` events, while an earlier command's `acted` or a
/// lack of any post-typing completion signal keeps the anti-double-send guard
/// intact.
#[test]
fn structured_completion_without_busy_screen_unlocks_next_input() {
    let mut rig = Rig::new(Duration::ZERO);
    let exec = ExecutionId::for_command(CommandId(1));
    rig.pane(READY);

    // 1. First dispatcher input succeeds on the ready pane (command 2).
    rig.say("spawn-dispatch", "dispatch-digest-1", "first digest");
    rig.tick();
    assert_eq!(rig.finished(2), Some((true, String::new())));
    assert_eq!(rig.typed(), ["first digest"]);

    // 2. Before any busy screen or completion signal arrives, the next
    // dispatcher input (command 3) is refused to avoid double-typing into
    // the same ready reading.
    rig.say("spawn-dispatch", "dispatch-digest-2", "too early");
    rig.tick();
    let (ok, err) = rig.finished(3).expect("refused at once");
    assert!(!ok);
    assert!(err.contains(PANE_NOT_READY), "{err}");
    assert!(err.contains("has not been answered yet"), "{err}");

    // 3. A late `message.acted` for an earlier command (command 1, as in
    // #145) does NOT clear command 2's unanswered-input guard.
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("agent"),
            session_id: SessionId::new("session_one").expect("session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("1:acted".to_string()),
            kind: EventKind::MessageActed {
                command_id: CommandId(1),
                outcome: "done".to_string(),
                why: None,
            },
        })
        .expect("append earlier acted");
    rig.say("spawn-dispatch", "dispatch-digest-3", "still too early");
    rig.tick();
    let (ok, err) = rig.finished(4).expect("still refused");
    assert!(!ok);
    assert!(err.contains("has not been answered yet"), "{err}");

    // 4. Exact #145 completion sequence with ZERO `ScreenObserved(Busy)` and
    // ZERO `MessageReceived`: `message.taken(2)` -> `message.acted(2)`
    // (`execution_id: None`) -> `turn.stopped`.
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("agent"),
            session_id: SessionId::new("session_one").expect("session"),
            execution_id: Some(exec.clone()),
            source: Source::Claude,
            source_event_id: Some("taken-2".to_string()),
            kind: EventKind::MessageTaken {
                command_id: CommandId(2),
            },
        })
        .expect("append taken");
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("agent"),
            session_id: SessionId::new("session_one").expect("session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("2:acted".to_string()),
            kind: EventKind::MessageActed {
                command_id: CommandId(2),
                outcome: "done".to_string(),
                why: None,
            },
        })
        .expect("append acted");
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("agent"),
            session_id: SessionId::new("session_one").expect("session"),
            execution_id: Some(exec),
            source: Source::Claude,
            source_event_id: Some("turn-stop-2".to_string()),
            kind: EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
        })
        .expect("append turn stopped");

    // 5. Next dispatcher input delivers immediately without waiting for Busy.
    rig.say("spawn-dispatch", "dispatch-digest-4", "second digest");
    rig.tick();
    assert_eq!(rig.finished(5), Some((true, String::new())));
    assert_eq!(rig.typed(), ["first digest", "second digest"]);
}

/// Each structured signal (`message.taken(cmd)`, `message.acted(cmd)` with
/// `execution_id: None`, and `turn.stopped` after typing) independently unlocks
/// the next input without any `screen.observed(Busy)` event and survives a
/// Bridge restart rebuilt from the event log.
#[test]
fn individual_completion_signals_unlock_and_survive_bridge_restart() {
    let mut rig = Rig::new(Duration::ZERO);
    let exec = ExecutionId::for_command(CommandId(1));
    rig.pane(READY);

    // Case A: `message.taken(2)` alone + Bridge restart.
    rig.say("spawn-dispatch", "k-a1", "msg a1");
    rig.tick();
    assert_eq!(rig.finished(2), Some((true, String::new())));
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("agent"),
            session_id: SessionId::new("session_one").expect("session"),
            execution_id: Some(exec.clone()),
            source: Source::Claude,
            source_event_id: Some("taken-only-2".to_string()),
            kind: EventKind::MessageTaken {
                command_id: CommandId(2),
            },
        })
        .expect("taken 2");
    rig.restart();
    rig.say("spawn-dispatch", "k-b1", "msg b1");
    rig.tick();
    assert_eq!(rig.finished(3), Some((true, String::new())));

    // Case B: `message.acted(3)` with `execution_id: None` alone + Bridge restart.
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("agent"),
            session_id: SessionId::new("session_one").expect("session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("3:acted".to_string()),
            kind: EventKind::MessageActed {
                command_id: CommandId(3),
                outcome: "done".to_string(),
                why: None,
            },
        })
        .expect("acted 3");
    rig.restart();
    rig.say("spawn-dispatch", "k-c1", "msg c1");
    rig.tick();
    assert_eq!(rig.finished(4), Some((true, String::new())));

    // Case C: `turn.stopped` alone (zero MessageReceived) + Bridge restart.
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("agent"),
            session_id: SessionId::new("session_one").expect("session"),
            execution_id: Some(exec),
            source: Source::Claude,
            source_event_id: Some("stop-only-4".to_string()),
            kind: EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
        })
        .expect("turn stop 4");
    rig.restart();
    rig.say("spawn-dispatch", "k-d1", "msg d1");
    rig.tick();
    assert_eq!(rig.finished(5), Some((true, String::new())));
    assert_eq!(rig.typed(), ["msg a1", "msg b1", "msg c1", "msg d1"]);
}
