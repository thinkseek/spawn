//! Transient terminal errors spend an attempt and retry; only a dead terminal fails at once.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{drive_ticks, events, start_action, store_with_clock_at, submit_for, term};
use spawn_core::bridge::{Bridge, BridgeConfig, MAY_HAVE_TYPED, PANE_NOT_READY};
use spawn_core::command::CommandAction;
use spawn_core::event::{CommandStep, EventKind};
use spawn_core::id::{CommandId, TerminalName, WorkspaceId};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{Launch, TerminalError, TerminalHost};

struct Flaky {
    inner: Arc<MemoryStore>,
    refuse_captures: AtomicUsize,
    refuse_stages: AtomicUsize,
    die: AtomicBool,
    captures: AtomicUsize,
    typed: Mutex<Vec<String>>,
    staged: Mutex<Option<String>>,
}

impl Flaky {
    fn take(counter: &AtomicUsize) -> bool {
        counter
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }
}

impl TerminalHost for Flaky {
    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        self.inner.start(launch)
    }
    fn stage_text(
        &self,
        t: &TerminalName,
        w: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        if Self::take(&self.refuse_stages) {
            return Err(TerminalError("set-buffer failed: refused".to_string()));
        }
        *self.staged.lock().expect("staged") = Some(text.to_string());
        self.inner.stage_text(t, w, text)
    }
    fn submit_staged(&self, t: &TerminalName, w: &WorkspaceId) -> Result<(), TerminalError> {
        if let Some(text) = self.staged.lock().expect("staged").take() {
            self.typed.lock().expect("typed").push(text);
        }
        self.inner.submit_staged(t, w)
    }
    fn send_keys(
        &self,
        t: &TerminalName,
        w: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        self.inner.send_keys(t, w, keys)
    }
    fn is_alive(&self, t: &TerminalName, w: &WorkspaceId) -> Result<bool, TerminalError> {
        self.inner.is_alive(t, w)
    }
    fn capture_tail(
        &self,
        t: &TerminalName,
        w: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        if self.die.swap(false, Ordering::SeqCst) {
            self.inner.terminate(t, w)?;
        }
        if Self::take(&self.refuse_captures) {
            return Err(TerminalError("capture-pane failed: timed out".to_string()));
        }
        self.inner.capture_tail(t, w, lines)
    }
    fn read_from(
        &self,
        w: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        self.inner.read_from(w, path, offset)
    }
    fn write_new(&self, w: &WorkspaceId, path: &str, bytes: &[u8]) -> Result<bool, TerminalError> {
        self.inner.write_new(w, path, bytes)
    }
    fn terminate(&self, t: &TerminalName, w: &WorkspaceId) -> Result<(), TerminalError> {
        self.inner.terminate(t, w)
    }
}

struct Rig {
    store: Arc<MemoryStore>,
    host: Arc<Flaky>,
    bridge: Bridge,
}

impl Rig {
    fn new() -> Self {
        let (store, clock) = store_with_clock_at(1_000, 1);
        let host = Arc::new(Flaky {
            inner: store.clone(),
            refuse_captures: AtomicUsize::new(0),
            refuse_stages: AtomicUsize::new(0),
            die: AtomicBool::new(false),
            captures: AtomicUsize::new(0),
            typed: Mutex::default(),
            staged: Mutex::default(),
        });
        let mut config = BridgeConfig::new("tester");
        config.ready_attempts = 40;
        config.ready_interval = Duration::ZERO;
        let bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            host.clone(),
            config,
        )
        .with_clock(clock);
        Self {
            store,
            host,
            bridge,
        }
    }

    fn submit(&self, key: &str, action: CommandAction) {
        submit_for(
            &self.store,
            "spawn-dispatch",
            "agent_one",
            "session_one",
            key,
            action,
        );
    }

    fn start(&mut self, prompt: &str) {
        self.submit("key_start", start_action(prompt, None, None));
        drive_ticks(&mut self.bridge, &self.store, |_, s| {
            events(s).iter().any(|e| {
                matches!(
                    e.kind,
                    EventKind::CommandFinished {
                        command_id: CommandId(1),
                        ..
                    }
                )
            })
        })
        .expect("tick");
    }

    fn input(&mut self, key: &str, text: &str) {
        self.submit(
            key,
            CommandAction::Input {
                text: text.to_string(),
                tags: Vec::new(),
            },
        );
        self.bridge.tick().expect("tick");
    }

    fn events(&self) -> Vec<EventKind> {
        events(&self.store).into_iter().map(|e| e.kind).collect()
    }

    fn finished(&self, command: u64) -> (bool, String) {
        self.events()
            .into_iter()
            .find_map(|k| match k {
                EventKind::CommandFinished {
                    command_id,
                    succeeded,
                    error,
                } if command_id == CommandId(command) => {
                    Some((succeeded, error.unwrap_or_default()))
                }
                _ => None,
            })
            .expect("the command finished")
    }

    fn steps(&self, command: u64) -> Vec<CommandStep> {
        self.events()
            .into_iter()
            .filter_map(|k| match k {
                EventKind::CommandStepped {
                    command_id, step, ..
                } if command_id == CommandId(command) => Some(step),
                _ => None,
            })
            .collect()
    }

    fn typed(&self, text: &str) -> usize {
        self.host
            .typed
            .lock()
            .expect("typed")
            .iter()
            .filter(|t| t.contains(text))
            .count()
    }

    fn ended(&self) -> bool {
        self.events()
            .iter()
            .any(|k| matches!(k, EventKind::ExecutionEnded { .. }))
    }
}

#[test]
fn a_start_survives_one_refused_capture() {
    let mut rig = Rig::new();
    rig.host.refuse_captures.store(1, Ordering::SeqCst);
    rig.start("do the task");
    let (ok, err) = rig.finished(1);
    assert!(ok, "{err}");
    assert_eq!(rig.typed("do the task"), 1);
    assert!(!rig.ended());
}

#[test]
fn a_start_survives_one_refused_staging() {
    let mut rig = Rig::new();
    rig.host.refuse_stages.store(1, Ordering::SeqCst);
    rig.start("do the task");
    let (ok, err) = rig.finished(1);
    assert!(ok, "{err}");
    assert_eq!(rig.typed("do the task"), 1);
    assert_eq!(
        rig.steps(1)
            .iter()
            .filter(|s| **s == CommandStep::Typing)
            .count(),
        1
    );
    assert!(!rig.ended());
}

#[test]
fn an_input_survives_one_refused_capture() {
    let mut rig = Rig::new();
    rig.start("");
    rig.host.refuse_captures.store(1, Ordering::SeqCst);
    rig.input("key_input", "delete the old table");
    let (ok, err) = rig.finished(2);
    assert!(ok, "{err}");
    assert_eq!(rig.typed("delete the old table"), 1);
}

#[test]
fn an_input_survives_one_refused_staging() {
    let mut rig = Rig::new();
    rig.start("");
    rig.host.refuse_stages.store(1, Ordering::SeqCst);
    rig.input("key_input", "delete the old table");
    let (ok, err) = rig.finished(2);
    assert!(ok, "{err}");
    assert_eq!(rig.typed("delete the old table"), 1);
    assert_eq!(rig.steps(2), [CommandStep::Typing, CommandStep::Typed]);
}

#[test]
fn an_input_refused_before_typing_is_not_ready_and_says_nothing_typed() {
    let mut rig = Rig::new();
    rig.start("");
    rig.host.refuse_stages.store(100, Ordering::SeqCst);
    rig.input("key_input", "delete the old table");
    let (ok, err) = rig.finished(2);
    assert!(
        !ok && err.contains(PANE_NOT_READY) && !err.contains(MAY_HAVE_TYPED),
        "{err}"
    );
    assert!(rig.steps(2).is_empty());
    assert_eq!(rig.typed("delete the old table"), 0);
    rig.host.refuse_stages.store(0, Ordering::SeqCst);
    rig.input("key_again", "delete the old table");
    let (ok, err) = rig.finished(3);
    assert!(ok, "{err}");
    assert_eq!(rig.typed("delete the old table"), 1);
}

#[test]
fn an_input_whose_captures_keep_failing_is_not_ready() {
    let mut rig = Rig::new();
    rig.start("");
    rig.host.refuse_captures.store(100, Ordering::SeqCst);
    rig.input("key_input", "delete the old table");
    let (ok, err) = rig.finished(2);
    assert!(
        !ok && err.contains(PANE_NOT_READY) && !err.contains("terminal disappeared"),
        "{err}"
    );
    assert!(rig.steps(2).is_empty());
}

#[test]
fn a_start_whose_terminal_is_gone_fails_at_once() {
    let mut rig = Rig::new();
    rig.host.die.store(true, Ordering::SeqCst);
    rig.start("do the task");
    let (ok, err) = rig.finished(1);
    assert!(!ok && err.contains("terminal disappeared"), "{err}");
    assert_eq!(rig.host.captures.load(Ordering::SeqCst), 1);
    assert!(rig.ended());
    assert_eq!(rig.typed("do the task"), 0);
}

#[test]
fn an_input_whose_terminal_is_gone_fails_at_once() {
    let mut rig = Rig::new();
    rig.start("");
    rig.host
        .inner
        .terminate(
            &term(1),
            &WorkspaceId::new("1:/workspaces/1").expect("valid workspace"),
        )
        .expect("kill");
    let before = rig.host.captures.load(Ordering::SeqCst);
    rig.input("key_input", "delete the old table");
    let (ok, err) = rig.finished(2);
    assert!(
        !ok && err.contains("is gone")
            && err.contains("ended as lost")
            && !err.contains(PANE_NOT_READY),
        "{err}"
    );
    assert_eq!(rig.host.captures.load(Ordering::SeqCst) - before, 0);
    assert!(rig.ended());
}
