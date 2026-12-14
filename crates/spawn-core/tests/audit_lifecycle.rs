//! Audit findings about the execution lifecycle and its crash windows.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{READY, drive_ticks, events, start_action, store_with_clock_at, submit_for, term};
use spawn_core::bridge::{Bridge, BridgeConfig, claude_session_id, transcript_path};
use spawn_core::command::{Claimed, CommandAction, Outcome, Submission};
use spawn_core::event::{
    Appended, CommandStep, EventKind, EventRecord, GlobalPosition, NewEvent, Source,
};
use spawn_core::id::{
    AgentId, CommandId, ExecutionId, Principal, SessionId, TerminalName, WorkspaceId,
};
use spawn_core::memory::MemoryStore;
use spawn_core::port::{
    BaseMerge, CommandOwnership, CommandQueue, EventLog, StoreError, TerminalError, TerminalHost,
};
use spawn_core::time::ManualClock;

const BUSY: &str = "✽ Effecting… (27m 12s · ↓ 92.3k tokens)\n❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";
const AT: &str = r#""timestamp":"2099-01-01T00:00:00.000Z""#;

type Rule = Box<dyn Fn(&NewEvent) -> bool + Send>;

struct Rig {
    store: Arc<MemoryStore>,
    clock: Arc<ManualClock>,
    failing_appends: Mutex<Vec<Rule>>,
    failing_finishes: Mutex<usize>,
    typed: Mutex<Vec<String>>,
    staged: Mutex<Option<String>>,
    outcomes: Mutex<Vec<(CommandId, Outcome)>>,
}

impl Rig {
    fn new() -> Arc<Self> {
        let (store, clock) = store_with_clock_at(1_000, 4);
        Arc::new(Self {
            store,
            clock,
            failing_appends: Mutex::default(),
            failing_finishes: Mutex::default(),
            typed: Mutex::default(),
            staged: Mutex::default(),
            outcomes: Mutex::default(),
        })
    }

    fn bridge(self: &Arc<Self>) -> Bridge {
        Bridge::new(
            self.clone(),
            self.clone(),
            self.store.clone(),
            self.clone(),
            BridgeConfig::new("tester"),
        )
        .with_clock(self.clock.clone())
    }

    fn restarted(self: &Arc<Self>) -> Bridge {
        let mut bridge = self.bridge();
        bridge.recover().expect("recover");
        bridge
    }

    fn started(prompt: &str) -> (Arc<Self>, Bridge) {
        let rig = Self::new();
        let mut bridge = rig.bridge();
        rig.start(prompt);
        rig.settle_start(&mut bridge);
        (rig, bridge)
    }

    fn fail_append_once(&self, rule: impl Fn(&NewEvent) -> bool + Send + 'static) {
        self.failing_appends
            .lock()
            .expect("rules")
            .push(Box::new(rule));
    }

    fn fail_finish_once(&self) {
        *self.failing_finishes.lock().expect("finishes") += 1;
    }

    fn typed(&self, text: &str) -> usize {
        self.typed
            .lock()
            .expect("typed")
            .iter()
            .filter(|t| t.contains(text))
            .count()
    }

    fn lease_expires(&self) {
        self.clock.advance(Duration::from_mins(3));
    }

    fn count(&self, name: &str) -> usize {
        events(&self.store)
            .iter()
            .filter(|e| e.kind.name() == name)
            .count()
    }

    fn submit(&self, key: &str, action: CommandAction) {
        submit_for(
            &self.store,
            "tester",
            "agent_one",
            "session_one",
            key,
            action,
        );
    }

    fn input(&self, key: &str, text: &str) {
        self.submit(
            key,
            CommandAction::Input {
                text: text.to_string(),
                tags: Vec::new(),
            },
        );
    }

    fn settle_start(&self, bridge: &mut Bridge) {
        drive_ticks(bridge, &self.store, |_, _| self.outcome(1).is_some()).expect("start");
    }

    fn start(&self, prompt: &str) {
        self.submit("key_start", start_action(prompt, None, None));
    }

    fn transcript(&self, lines: &[String]) {
        let path = transcript_path(
            &BridgeConfig::new("tester").claude_projects,
            &WorkspaceId::new("1:/workspaces/1").expect("valid workspace"),
            &claude_session_id(&ExecutionId::for_command(CommandId(1))),
        );
        self.store.append_file(&path, &(lines.join("\n") + "\n"));
    }

    fn fail_nth_append(&self, n: usize) -> Arc<AtomicUsize> {
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        self.fail_append_once(move |_| counter.fetch_add(1, Ordering::SeqCst) == n);
        seen
    }

    fn clear_failures(&self) {
        self.failing_appends.lock().expect("rules").clear();
        *self.failing_finishes.lock().expect("finishes") = 0;
    }

    fn outcome(&self, command: u64) -> Option<Outcome> {
        self.outcomes
            .lock()
            .expect("outcomes")
            .iter()
            .rev()
            .find(|(id, _)| *id == CommandId(command))
            .map(|(_, outcome)| outcome.clone())
    }

    fn mounted(&self) -> usize {
        let calls = self.store.workspace_calls();
        let mounts = calls.iter().filter(|c| c.starts_with("mount ")).count();
        let unmounts = calls.iter().filter(|c| *c == "unmount").count();
        mounts.saturating_sub(unmounts)
    }

    fn merges(&self) -> usize {
        self.store
            .workspace_calls()
            .iter()
            .filter(|c| c.starts_with("merge"))
            .count()
    }
}

fn turn_end(id: &str) -> String {
    format!(r#"{{"type":"system","subtype":"turn_duration","uuid":"t-{id}",{AT}}}"#)
}

fn prompt(id: &str) -> String {
    format!(r#"{{"type":"user","uuid":"p-{id}",{AT},"message":{{"content":"next"}}}}"#)
}

impl EventLog for Rig {
    fn append(&self, event: NewEvent) -> Result<Appended, StoreError> {
        let mut rules = self.failing_appends.lock().expect("rules");
        if let Some(index) = rules.iter().position(|rule| rule(&event)) {
            let _ = rules.remove(index);
            return Err(StoreError::Backend("the database is down".to_string()));
        }
        drop(rules);
        self.store.append(event)
    }

    fn read_global(
        &self,
        after: GlobalPosition,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        self.store.read_global(after, limit)
    }
}

impl CommandQueue for Rig {
    fn recover_worker(
        &self,
        worker: &str,
    ) -> Result<(Box<dyn CommandOwnership>, usize), StoreError> {
        self.store.recover_worker(worker)
    }
    fn submit(
        &self,
        principal: &Principal,
        submission: &Submission,
    ) -> Result<CommandId, StoreError> {
        self.store.submit(principal, submission)
    }
    fn claim(&self, worker: &str, ttl: Duration) -> Result<Option<Claimed>, StoreError> {
        self.store.claim(worker, ttl)
    }
    fn finish(&self, claimed: &Claimed, outcome: &Outcome) -> Result<(), StoreError> {
        let mut failing = self.failing_finishes.lock().expect("finishes");
        if *failing > 0 {
            *failing -= 1;
            return Err(StoreError::Backend("the database is down".to_string()));
        }
        drop(failing);
        self.store.finish(claimed, outcome)?;
        self.outcomes
            .lock()
            .expect("outcomes")
            .push((claimed.command_id, outcome.clone()));
        Ok(())
    }
}

impl TerminalHost for Rig {
    spawn_core::delegate_terminal_host!(
        store;
        start, send_keys, is_alive, capture_tail, read_from, write_new, terminate
    );
    fn stage_text(
        &self,
        t: &TerminalName,
        w: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        *self.staged.lock().expect("staged") = Some(text.to_string());
        self.store.stage_text(t, w, text)
    }
    fn submit_staged(&self, t: &TerminalName, w: &WorkspaceId) -> Result<(), TerminalError> {
        if let Some(text) = self.staged.lock().expect("staged").take() {
            self.typed.lock().expect("typed").push(text);
        }
        self.store.submit_staged(t, w)
    }
}

#[test]
fn crash_windows_and_utc_overflow_matrix() {
    // M5: store error before start prompt leaves execution prompted or ended
    let rig = Rig::new();
    let mut bridge = rig.bridge();
    rig.start("do the task");
    rig.fail_append_once(|e| {
        e.source_event_id
            .as_deref()
            .is_some_and(|k| k.ends_with(":screen:ready"))
    });
    assert!(drive_ticks(&mut bridge, &rig.store, |_, _| false).is_err());
    rig.lease_expires();
    for _ in 0..3 {
        let _ = bridge.tick();
    }
    assert!(rig.typed("do the task") == 1 || rig.count("execution.ended") > 0);

    // M6: input whose lease expires is typed at most once
    let (rig, mut bridge) = Rig::started("");
    rig.input("key_input", "delete the old table");
    rig.fail_finish_once();
    assert!(bridge.tick().is_err());
    assert_eq!(rig.typed("delete the old table"), 1);
    rig.store.set_pane(&term(2), READY);
    rig.lease_expires();
    bridge.tick().expect("the claim comes back");
    assert_eq!(rig.typed("delete the old table"), 1);

    // M7: crash between unmount and ended finishes cleanly on restart
    let (rig, mut bridge) = Rig::started("");
    rig.submit("key_stop", CommandAction::Stop {});
    rig.fail_append_once(|e| matches!(e.kind, EventKind::ExecutionEnded { .. }));
    assert!(bridge.tick().is_err());
    assert!(rig.store.workspace_calls().iter().any(|c| c == "unmount"));
    drop(bridge);
    let mut bridge = rig.restarted();
    for _ in 0..25 {
        let _ = bridge.tick();
        rig.clock.advance(Duration::from_secs(31));
    }
    assert_eq!(
        (
            rig.count("execution.end_stalled"),
            rig.count("execution.ended")
        ),
        (0, 1)
    );

    // M8: out-of-range utc_ms never panics
    for text in [
        "99999999999999999-11-04T05:46:12.000Z",
        "2026-11-04T99999999999999999:46:12.000Z",
    ] {
        let parsed = std::panic::catch_unwind(|| spawn_core::ingest::utc_ms(text));
        assert!(matches!(parsed, Ok(None)), "{text}: {parsed:?}");
    }
}

#[test]
fn merge_conflict_and_orphan_mount_restart_invariants() {
    // M4a: main does not merge under a turn typed before a restart
    let (rig, mut bridge) = Rig::started("");
    rig.transcript(&[prompt("1"), turn_end("1")]);
    bridge.tick().expect("read the turn");
    bridge.tick().expect("checkpoint and merge");
    let merged = rig.merges();
    rig.input("key_input", "go on");
    bridge.tick().expect("typed: a turn runs");
    rig.store.set_pane(&term(1), BUSY);
    drop(bridge);
    let mut bridge = rig.restarted();
    bridge.tick().expect("first tick after the restart");
    assert_eq!(rig.merges(), merged);

    // M4b: main does not merge on the first busy frame of a turn
    let (rig, mut bridge) = Rig::started("");
    rig.transcript(&[prompt("1"), turn_end("1")]);
    for _ in 0..3 {
        bridge.tick().expect("settle");
    }
    let merged = rig.merges();
    rig.store.set_pane(&term(1), BUSY);
    rig.clock.advance(Duration::from_secs(31));
    bridge.tick().expect("the first busy frame");
    assert_eq!(rig.merges(), merged);

    // L1: same conflict is not re-recorded after restart
    let rig = Rig::new();
    let mut bridge = rig.bridge();
    rig.store.set_base_merge(BaseMerge::Conflicted {
        files: vec!["README.md".to_string()],
        marked: true,
    });
    rig.start("");
    rig.settle_start(&mut bridge);
    rig.transcript(&[prompt("1"), turn_end("1")]);
    bridge.tick().expect("read");
    bridge.tick().expect("conflict");
    assert_eq!(rig.count("merge.conflicted"), 1);
    drop(bridge);
    let mut bridge = rig.restarted();
    bridge.tick().expect("after restart");
    rig.clock.advance(Duration::from_secs(31));
    bridge.tick().expect("idle");
    assert_eq!(rig.count("merge.conflicted"), 1);

    // Restart unmounts an orphaned mount whose start died
    let rig = Rig::new();
    rig.store
        .append(NewEvent {
            agent_id: AgentId::new("agent_one").expect("valid agent"),
            session_id: SessionId::new("session_one").expect("valid session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("cmd_9:mounted".to_string()),
            kind: EventKind::CommandStepped {
                command_id: CommandId(9),
                step: CommandStep::Mounted,
                workspace: Some(WorkspaceId::new("9:/workspaces/9").expect("valid workspace")),
            },
        })
        .expect("append");
    let unmounts = || {
        rig.store
            .workspace_calls()
            .iter()
            .filter(|c| *c == "unmount")
            .count()
    };
    drop(rig.restarted());
    assert_eq!(unmounts(), 1);
    drop(rig.restarted());
    assert_eq!(unmounts(), 1);
}

fn for_each_failure(
    retries: usize,
    setup: impl Fn() -> (Arc<Rig>, Bridge),
    verify: impl Fn(&Rig, &str),
) {
    for restart in [false, true] {
        for failure in std::iter::once(None).chain((0..).map(Some)) {
            let (rig, mut bridge) = setup();
            let seen = failure.map(|n| (n, rig.fail_nth_append(n)));
            if failure.is_none() {
                rig.fail_finish_once();
            }
            for attempt in 0..1_024 {
                let result = bridge.tick();
                let targeted = seen
                    .as_ref()
                    .is_some_and(|(n, s)| s.load(Ordering::SeqCst) > *n);
                if targeted || (failure.is_none() && result.is_err()) || rig.outcome(1).is_some() {
                    break;
                }
                rig.store.expire_leases();
                if attempt < 4 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            if let Some((n, seen)) = seen
                && seen.load(Ordering::SeqCst) <= n
            {
                rig.clear_failures();
                break;
            }
            rig.lease_expires();
            if restart {
                drop(bridge);
                bridge = rig.restarted();
            }
            for _ in 0..retries {
                rig.store.set_pane(&term(1), READY);
                let _ = bridge.tick();
                rig.clock.advance(Duration::from_secs(31));
            }
            drop(bridge);
            verify(&rig, &format!("failure {failure:?}, restart {restart}"));
        }
    }
}

#[test]
fn exhaustive_single_failure_start_input_and_end_matrix() {
    for_each_failure(
        3,
        || {
            let rig = Rig::new();
            rig.start("do the task");
            let bridge = rig.bridge();
            (rig, bridge)
        },
        |rig, at| {
            let typed = rig.typed("do the task");
            let running = rig.count("execution.started") - rig.count("execution.ended");
            assert!(typed <= 1, "{at}: typed {typed} times");
            if running > 0 {
                assert_eq!(typed, 1, "{at}");
                assert_eq!(rig.outcome(1), Some(Outcome::Succeeded), "{at}");
            }
            assert_eq!(rig.mounted(), running, "{at}");
        },
    );

    for_each_failure(
        3,
        || {
            let (rig, bridge) = Rig::started("");
            rig.input("key_input", "delete the old table");
            (rig, bridge)
        },
        |rig, at| {
            let typed = rig.typed("delete the old table");
            assert!(typed <= 1, "{at}: typed {typed} times");
            let outcome = rig.outcome(2);
            assert!(outcome.is_some(), "{at}");
            if outcome == Some(Outcome::Succeeded) {
                assert_eq!(typed, 1, "{at}");
            }
        },
    );

    for_each_failure(
        25,
        || {
            let (rig, bridge) = Rig::started("");
            rig.submit("key_stop", CommandAction::Stop {});
            (rig, bridge)
        },
        |rig, at| {
            assert_eq!(rig.count("execution.end_stalled"), 0, "{at}");
            assert_eq!(rig.count("execution.ended"), 1, "{at}");
            assert_eq!(rig.mounted(), 0, "{at}");
        },
    );
}
