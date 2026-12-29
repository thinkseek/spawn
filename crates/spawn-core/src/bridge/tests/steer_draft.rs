#![cfg(test)]

//! Regression contract for `master:steer` clearing steer-induced `Drafted` panes
//! while preserving genuine human drafts untouched.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::hosts::{BUSY, READY};
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::command::{CommandAction, NamedKey, Outcome, Submission};
use crate::event::{EventKind, NewEvent, Source};
use crate::id::{CommandId, ExecutionId, IdempotencyKey, Principal, TerminalName, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, KeyGuard, KeySendError, TerminalError, TerminalHost};
use crate::screen::{ScreenState, read_claude_screen};
use crate::time::{ManualClock, Timestamp};
use crate::tui::{KeyChord, KeyChordSequence};

const DRAFTED: &str =
    "❯ [Pasted text #1 +3 lines]\n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";

struct SteerHost {
    inner: Arc<MemoryStore>,
    target: TerminalName,
    chords: Mutex<Vec<String>>,
    ctrl_u_seen: AtomicUsize,
    ready_after_ctrl_u: usize,
    draft_after_escape: bool,
}

impl SteerHost {
    fn new(
        inner: Arc<MemoryStore>,
        target: TerminalName,
        ready_after_ctrl_u: usize,
        draft_after_escape: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            target,
            chords: Mutex::new(Vec::new()),
            ctrl_u_seen: AtomicUsize::new(0),
            ready_after_ctrl_u,
            draft_after_escape,
        })
    }

    fn chords(&self) -> Vec<String> {
        self.chords.lock().expect("chords").clone()
    }

    fn ctrl_u_count(&self) -> usize {
        self.ctrl_u_seen.load(Ordering::SeqCst)
    }
}

impl TerminalHost for SteerHost {
    crate::delegate_terminal_host!(
        inner;
        start, stage_text, submit_staged, send_keys, is_alive,
        capture_tail, capture_snapshot, read_from, write_new, terminate
    );

    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        self.inner
            .send_key_chords(terminal, workspace, keys, expected_guard)?;
        let specs: Vec<String> = keys
            .as_slice()
            .iter()
            .map(KeyChord::to_herdr_spec)
            .collect();
        for spec in &specs {
            if spec == "esc" && self.draft_after_escape && terminal == &self.target {
                self.inner.set_pane(terminal, DRAFTED);
            }
            if spec == "ctrl+u" && terminal == &self.target {
                let seen = self.ctrl_u_seen.fetch_add(1, Ordering::SeqCst) + 1;
                if self.ready_after_ctrl_u > 0 && seen >= self.ready_after_ctrl_u {
                    self.inner.set_pane(terminal, READY);
                }
            }
        }
        self.chords.lock().expect("chords").extend(specs);
        Ok(())
    }
}

struct FailingClearHost {
    inner: Arc<MemoryStore>,
    chords: Mutex<Vec<String>>,
}

impl TerminalHost for FailingClearHost {
    crate::delegate_terminal_host!(
        inner;
        start, stage_text, submit_staged, send_keys, is_alive,
        capture_tail, capture_snapshot, read_from, write_new, terminate
    );

    fn send_key_chords(
        &self,
        _terminal: &TerminalName,
        _workspace: &WorkspaceId,
        keys: &KeyChordSequence,
        _expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        self.chords
            .lock()
            .expect("chords")
            .extend(keys.as_slice().iter().map(KeyChord::to_herdr_spec));
        Err(KeySendError::Terminal(TerminalError(
            "terminal busy".to_string(),
        )))
    }
}

fn steer_bridge(
    clock: Arc<ManualClock>,
    store: &Arc<MemoryStore>,
    host: Arc<dyn TerminalHost>,
    max_wait_attempts: u32,
) -> Bridge {
    let mut config = BridgeConfig::new("tester");
    config.ready_interval = Duration::from_millis(1);
    config.input_wait_retry = Duration::from_millis(1);
    config.input_wait_max_retry = Duration::from_millis(1);
    config.input_wait_max_attempts = max_wait_attempts;
    Bridge::new(store.clone(), store.clone(), store.clone(), host, config).with_clock(clock)
}

fn submit_input(
    store: &Arc<MemoryStore>,
    principal: &str,
    key: &str,
    text: &str,
    tags: &[&str],
) -> CommandId {
    store
        .submit(
            &Principal::new(principal).expect("principal"),
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new(key).expect("key"),
                action: CommandAction::Input {
                    text: text.to_string(),
                    tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
                },
            },
        )
        .expect("submit input")
}

fn submit_escape(store: &Arc<MemoryStore>, key: &str) -> CommandId {
    store
        .submit(
            &Principal::new("human").expect("principal"),
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new(key).expect("key"),
                action: CommandAction::Key {
                    key: NamedKey::Escape,
                },
            },
        )
        .expect("submit escape")
}

fn mark_turn_stopped(store: &Arc<MemoryStore>, start_id: CommandId, tag: &str) {
    store
        .append(NewEvent {
            agent_id: resumable_agent(1),
            session_id: resumable_session(1),
            execution_id: Some(ExecutionId::for_command(start_id)),
            source: Source::Claude,
            source_event_id: Some(tag.to_string()),
            kind: EventKind::TurnStopped {
                input_tokens: None,
                output_tokens: None,
            },
        })
        .expect("append turn.stopped");
}

fn setup_running_session(
    initial_pane: &str,
    ready_after_ctrl_u: usize,
    draft_after_escape: bool,
    max_wait_attempts: u32,
) -> (Arc<MemoryStore>, Arc<SteerHost>, Bridge, TerminalName) {
    assert_eq!(read_claude_screen(DRAFTED).state, ScreenState::Drafted);
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let start_id = submit_resumable_start(&store, 1, "work", READY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(start_id));
    let host = SteerHost::new(
        store.clone(),
        terminal.clone(),
        ready_after_ctrl_u,
        draft_after_escape,
    );
    let mut bridge = steer_bridge(clock, &store, host.clone(), max_wait_attempts);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, start_id).is_some()
    });
    assert_eq!(command_outcome(&store, start_id), Some(Outcome::Succeeded));
    mark_turn_stopped(&store, start_id, "turn-0");
    store.set_pane(&terminal, initial_pane);
    (store, host, bridge, terminal)
}

#[test]
fn master_steer_clears_drafted_pane_after_escape_and_delivers_input() {
    let (store, host, mut bridge, terminal) = setup_running_session(BUSY, 1, true, 2);
    let esc_id = submit_escape(&store, "steer-1:steer");
    let steer_tag = format!("master-steer:{esc_id}");
    let cmd_id = submit_input(
        &store,
        "human",
        "steer-1",
        "redirect to fix the build",
        &["master:steer", &steer_tag],
    );

    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd_id).is_some()
    });
    assert_eq!(command_outcome(&store, esc_id), Some(Outcome::Succeeded));
    assert_eq!(command_outcome(&store, cmd_id), Some(Outcome::Succeeded));
    assert_eq!(host.chords(), vec!["esc", "ctrl+u"]);
    let tail = store
        .capture_tail(&terminal, &WorkspaceId::new("1:/ws/1").unwrap(), 40)
        .unwrap_or_default();
    assert!(
        tail.contains("redirect to fix the build"),
        "expected steer text in pane, got: {tail:?}"
    );
}

#[test]
fn master_steer_clears_multi_line_draft_within_bound_then_delivers() {
    let (store, host, mut bridge, _) = setup_running_session(DRAFTED, 2, false, 2);
    let cmd_id = submit_input(&store, "human", "steer-2", "pivot now", &["master:steer"]);

    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd_id).is_some()
    });
    assert_eq!(command_outcome(&store, cmd_id), Some(Outcome::Succeeded));
    assert_eq!(host.chords(), vec!["ctrl+u", "ctrl+u"]);
}

#[test]
fn master_steer_persistent_draft_is_bounded_and_keeps_attempt_ttl() {
    let (store, host, mut bridge, _) = setup_running_session(DRAFTED, 0, false, 2);
    let cmd_id = submit_input(
        &store,
        "human",
        "steer-stuck",
        "still drafted",
        &["master:steer"],
    );

    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd_id).is_some()
    });
    match command_outcome(&store, cmd_id) {
        Some(Outcome::Failed(why)) => {
            assert!(
                why.contains("waiting input expired before pane became ready")
                    && why.contains("Drafted"),
                "unexpected failure reason: {why}"
            );
        }
        other => panic!("expected Drafted expiry failure, got {other:?}"),
    }
    // Bounded to at most 2 ctrl+u clears per claim attempt (2 claims => 4 max).
    assert!(
        host.ctrl_u_count() > 0 && host.ctrl_u_count() <= 4,
        "expected bounded ctrl+u count in 1..=4, got {}",
        host.ctrl_u_count()
    );
}

#[test]
fn non_steer_inputs_never_send_ctrl_u_and_preserve_human_draft() {
    let cases: &[(&str, &str, &[&str])] = &[
        ("human", "plain-input", &[]),
        ("human", "master-auto", &["master:auto"]),
        ("human", "master-queue", &["master:queue"]),
        ("human", "master-restart", &["master:restart"]),
        ("spawn_supervisor", "spoofed-steer", &["master:steer"]),
    ];
    for (principal, key, tags) in cases {
        let (store, host, mut bridge, _) = setup_running_session(DRAFTED, 1, false, 2);
        let cmd_id = submit_input(&store, principal, key, "do not wipe draft", tags);

        drive_work(&mut bridge, &store, || {
            command_outcome(&store, cmd_id).is_some()
        });
        assert!(
            host.chords().is_empty(),
            "case ({principal}, {key}, {tags:?}) must not send any key chord, got {:?}",
            host.chords()
        );
        match command_outcome(&store, cmd_id) {
            Some(Outcome::Failed(why)) => {
                assert!(
                    why.contains("waiting input expired before pane became ready")
                        && why.contains("Drafted"),
                    "case ({principal}, {key}, {tags:?}) unexpected failure: {why}"
                );
            }
            other => panic!("case ({principal}, {key}, {tags:?}) expected failure, got {other:?}"),
        }
    }
}

#[test]
fn master_steer_clear_error_falls_back_to_waiting_without_infinite_loop() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let start_id = submit_resumable_start(&store, 1, "work", READY);
    let terminal = TerminalName::for_execution(&ExecutionId::for_command(start_id));
    let host = Arc::new(FailingClearHost {
        inner: store.clone(),
        chords: Mutex::new(Vec::new()),
    });
    let mut bridge = steer_bridge(clock, &store, host.clone(), 2);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, start_id).is_some()
    });
    mark_turn_stopped(&store, start_id, "turn-0");
    store.set_pane(&terminal, DRAFTED);

    let cmd_id = submit_input(
        &store,
        "human",
        "steer-err",
        "retry later",
        &["master:steer"],
    );
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd_id).is_some()
    });
    match command_outcome(&store, cmd_id) {
        Some(Outcome::Failed(why)) => assert!(why.contains("Drafted"), "{why}"),
        other => panic!("expected Drafted expiry failure, got {other:?}"),
    }
    assert_eq!(host.chords.lock().expect("chords").len(), 2);
}

#[test]
fn master_steer_does_not_send_ctrl_u_while_busy_then_clears_when_drafted() {
    let (store, host, mut bridge, terminal) = setup_running_session(BUSY, 1, false, 3);
    let cmd_id = submit_input(
        &store,
        "human",
        "steer-busy-then-draft",
        "delayed draft",
        &["master:steer"],
    );

    bridge.work().expect("first claim sees Busy");
    store.expire_leases();
    assert!(
        host.chords().is_empty(),
        "must not send ctrl+u while pane is still Busy"
    );
    assert_eq!(command_outcome(&store, cmd_id), None);

    store.set_pane(&terminal, DRAFTED);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd_id).is_some()
    });
    assert_eq!(command_outcome(&store, cmd_id), Some(Outcome::Succeeded));
    assert_eq!(host.chords(), vec!["ctrl+u"]);
}
