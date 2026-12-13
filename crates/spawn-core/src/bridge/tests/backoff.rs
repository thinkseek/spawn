#![cfg(test)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::fakes::RecordedQueue;
use super::hosts::{BUSY, READY};
use super::rig::{
    command_outcome, drive_until, drive_work, resumable_agent, resumable_session,
    submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::command::{CommandAction, Outcome, Submission};
use crate::event::{EventKind, NewEvent, Source};
use crate::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
    WorkspaceId,
};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, Launch, TerminalError, TerminalHost};
use crate::time::{ManualClock, Timestamp};

struct SteppingTerminal {
    inner: Arc<MemoryStore>,
    clock: Arc<ManualClock>,
    step_on: Mutex<Option<(TerminalName, u64)>>,
}

impl SteppingTerminal {
    fn new(inner: Arc<MemoryStore>, clock: Arc<ManualClock>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            clock,
            step_on: Mutex::new(None),
        })
    }

    fn arm(&self, terminal: TerminalName, millis: u64) {
        *self.step_on.lock().expect("step_on") = Some((terminal, millis));
    }
}

impl TerminalHost for SteppingTerminal {
    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        self.inner.start(launch)
    }
    fn stage_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.inner.stage_text(terminal, workspace, text)
    }
    fn submit_staged(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.inner.submit_staged(terminal, workspace)
    }
    fn send_keys(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        self.inner.send_keys(terminal, workspace, keys)
    }
    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        self.inner.is_alive(terminal, workspace)
    }
    fn runner(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<crate::port::Runner, TerminalError> {
        self.inner.runner(terminal, workspace)
    }
    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        let advance_ms = {
            let mut slot = self.step_on.lock().expect("step_on");
            if slot.as_ref().is_some_and(|(target, _)| target == terminal) {
                slot.take().map(|(_, millis)| millis)
            } else {
                None
            }
        };
        if let Some(millis) = advance_ms {
            self.clock.advance(Duration::from_millis(millis));
        }
        self.inner.capture_tail(terminal, workspace, lines)
    }
    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<crate::tui::TuiSnapshot>, TerminalError> {
        let snap = self.inner.capture_snapshot(terminal, workspace)?;
        if snap.is_some() {
            let advance_ms = {
                let mut slot = self.step_on.lock().expect("step_on");
                if slot.as_ref().is_some_and(|(target, _)| target == terminal) {
                    slot.take().map(|(_, millis)| millis)
                } else {
                    None
                }
            };
            if let Some(millis) = advance_ms {
                self.clock.advance(Duration::from_millis(millis));
            }
        }
        Ok(snap)
    }
    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &crate::tui::KeyChordSequence,
        expected_guard: Option<crate::port::KeyGuard>,
    ) -> Result<(), crate::port::KeySendError> {
        self.inner
            .send_key_chords(terminal, workspace, keys, expected_guard)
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

fn assert_prompt_backoff_sequence(ready_interval_ms: u64, expected_ms: &[u64]) {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let queue = RecordedQueue::new(store.clone());
    let mut config = BridgeConfig::new("tester");
    config.ready_interval = Duration::from_millis(ready_interval_ms);
    config.ready_attempts = expected_ms.len() + 2;
    let cmd_id = submit_resumable_start(&store, 1, "work", BUSY);
    let mut bridge = Bridge::new(
        store.clone(),
        queue.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock);
    drive_until(&mut bridge, &store, |b| b.prompting.contains_key(&cmd_id));
    let mut observed: Vec<u64> = queue
        .take_releases()
        .into_iter()
        .filter(|(id, _)| *id == cmd_id)
        .map(|(_, d)| u64::try_from(d.as_millis()).expect("ms"))
        .next_back()
        .into_iter()
        .collect();
    while observed.len() < expected_ms.len() {
        store.expire_leases();
        bridge.work().expect("work");
        for (id, d) in queue.take_releases() {
            if id == cmd_id {
                observed.push(u64::try_from(d.as_millis()).expect("ms"));
            }
        }
    }
    assert_eq!(observed, expected_ms, "ready_interval={ready_interval_ms}");
}

#[test]
fn prompt_retry_uses_progressive_backoff_and_work_subtracts_elapsed_on_release() {
    // Part A: progressive backoff sequence capped by ready_interval
    assert_prompt_backoff_sequence(250, &[25, 50, 100, 250, 250]);
    assert_prompt_backoff_sequence(40, &[25, 40, 40]);

    // Part B: elapsed time during work() is subtracted when releasing earlier waiting commands
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let queue = RecordedQueue::new(store.clone());
    let terminals = SteppingTerminal::new(store.clone(), clock.clone());
    let mut config = BridgeConfig::new("tester");
    config.max_commands_per_tick = 16;
    config.ready_interval = Duration::from_millis(250);
    config.ready_attempts = 30;
    let cmd1 = submit_resumable_start(&store, 1, "work-1", BUSY);
    let cmd2 = submit_resumable_start(&store, 2, "work-2", BUSY);
    let mut bridge = Bridge::new(
        store.clone(),
        queue.clone(),
        store.clone(),
        terminals.clone(),
        config,
    )
    .with_clock(clock);

    drive_until(&mut bridge, &store, |b| {
        b.prompting.get(&cmd1).is_some_and(|p| p.attempts >= 4)
            && b.prompting.get(&cmd2).is_some_and(|p| p.attempts >= 4)
    });
    let _ = queue.take_releases();
    store.expire_leases();
    terminals.arm(
        TerminalName::for_execution(&ExecutionId::for_command(cmd2)),
        15,
    );
    let (report, _) = bridge.work().expect("work with elapsed advance");
    assert_eq!(report.commands, 2);
    let rels: HashMap<CommandId, u64> = queue
        .take_releases()
        .into_iter()
        .map(|(id, d)| (id, u64::try_from(d.as_millis()).expect("ms")))
        .collect();
    // Both are past attempt 4 so prompt_retry returns ready_interval (250ms); cmd1 waited 15ms while cmd2 ran capture_tail.
    assert_eq!(rels.get(&cmd1), Some(&235));
    assert_eq!(rels.get(&cmd2), Some(&250));
}

#[test]
fn waiting_input_backoff_and_max_attempts_and_ttl_expiry() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let queue = RecordedQueue::new(store.clone());
    let mut config = BridgeConfig::new("tester");
    assert_eq!(
        (1..=7)
            .map(|a| config.input_wait_backoff(a).as_secs())
            .collect::<Vec<_>>(),
        vec![1, 2, 4, 8, 16, 32, 60]
    );
    config.input_wait_max_attempts = 4;
    config.input_wait_ttl = Duration::from_secs(30);
    let start_id = submit_resumable_start(&store, 1, "", READY);
    let mut bridge = Bridge::new(
        store.clone(),
        queue.clone(),
        store.clone(),
        store.clone(),
        config,
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, start_id).is_some()
    });
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(start_id)),
        BUSY,
    );
    let nudge_id = store
        .submit(
            &Principal::new("spawn_supervisor").expect("p"),
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new("nudge-1").expect("k"),
                action: CommandAction::Input {
                    text: "continue".into(),
                    tags: vec![],
                },
            },
        )
        .expect("submit");
    for expected_secs in [1_u64, 2, 4] {
        store.expire_leases();
        bridge.work().expect("wait");
        assert_eq!(
            queue.take_releases().last().map(|(_, d)| d.as_secs()),
            Some(expected_secs)
        );
    }
    store.expire_leases();
    bridge.work().expect("expire by attempts");
    assert_eq!(
        command_outcome(&store, nudge_id),
        Some(Outcome::Failed(
            "cancelled: waiting nudge expired before pane became ready".into()
        ))
    );
    let human_id = store
        .submit(
            &Principal::new("human").expect("p"),
            &Submission {
                agent_id: resumable_agent(1),
                session_id: resumable_session(1),
                idempotency_key: IdempotencyKey::new("human-1").expect("k"),
                action: CommandAction::Input {
                    text: "hello".into(),
                    tags: vec![],
                },
            },
        )
        .expect("submit");
    clock.advance(Duration::from_secs(31));
    bridge.work().expect("expire by ttl");
    assert!(matches!(
        command_outcome(&store, human_id),
        Some(Outcome::Failed(ref msg)) if msg.contains("waiting input expired")
    ));
}

#[test]
fn waiting_nudge_cancels_on_duplicate_progress_or_liveness_cooldown() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("tester"),
    )
    .with_clock(clock.clone());
    let starts: Vec<CommandId> = [1_u64, 2, 3]
        .into_iter()
        .map(|n| submit_resumable_start(&store, n, "", READY))
        .collect();
    drive_work(&mut bridge, &store, || {
        starts
            .iter()
            .all(|id| command_outcome(&store, *id).is_some())
    });
    for id in starts {
        store.set_pane(
            &TerminalName::for_execution(&ExecutionId::for_command(id)),
            BUSY,
        );
    }
    let sup = Principal::new("spawn_supervisor").expect("p");
    let nudge = |n: u64, key: &str| Submission {
        agent_id: resumable_agent(n),
        session_id: resumable_session(n),
        idempotency_key: IdempotencyKey::new(key).expect("k"),
        action: CommandAction::Input {
            text: "continue".into(),
            tags: vec![],
        },
    };
    let n1a = store.submit(&sup, &nudge(1, "dup-a")).expect("s");
    bridge.work().expect("w");
    let n1b = store.submit(&sup, &nudge(1, "dup-b")).expect("s");
    bridge.work().expect("w");
    assert!(command_outcome(&store, n1a).is_none());
    assert_eq!(
        command_outcome(&store, n1b),
        Some(Outcome::Failed(
            "cancelled: coalesced duplicate busy nudge".into()
        ))
    );
    let n2 = store.submit(&sup, &nudge(2, "prog")).expect("s");
    bridge.work().expect("w");
    clock.advance(Duration::from_millis(200));
    store
        .append(NewEvent {
            agent_id: resumable_agent(2),
            session_id: resumable_session(2),
            execution_id: None,
            source: Source::Claude,
            source_event_id: Some("msg-1".into()),
            kind: EventKind::MessageReceived {},
        })
        .expect("msg");
    store.expire_leases();
    bridge.work().expect("w");
    assert_eq!(
        command_outcome(&store, n2),
        Some(Outcome::Failed(
            "cancelled: superseded by worker progress".into()
        ))
    );
    store
        .append(NewEvent {
            agent_id: AgentId::new("agent_control").expect("a"),
            session_id: SessionId::new("session_control").expect("s"),
            execution_id: None,
            source: Source::Control,
            source_event_id: Some("clr-3".into()),
            kind: EventKind::ControlRecorded {
                record: serde_json::json!({
                    "type": "execution.cleared", "session_id": resumable_session(3).as_str()
                }),
            },
        })
        .expect("ctl");
    let n3 = store.submit(&sup, &nudge(3, "cool")).expect("s");
    bridge.work().expect("w");
    assert_eq!(
        command_outcome(&store, n3),
        Some(Outcome::Failed(
            "cancelled: suppressed during liveness recovery cooldown".into()
        ))
    );
}
