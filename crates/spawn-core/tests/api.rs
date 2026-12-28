//! Public API tests for spawn-core.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{READY, drive_ticks, events, start_action, store_with_clock_at, submit_for, term};
use spawn_core::bridge::{
    Bridge, BridgeConfig, TickReport, claude_arguments, claude_session_id, claude_settings,
    transcript_path,
};
use spawn_core::command::{CommandAction, NamedKey, Outcome};
use spawn_core::contract;
use spawn_core::driver::NativeSession;
use spawn_core::event::{
    Appended, CommandStep, ENGINE, EndCause, EventKind, EventRecord, GlobalPosition, ModelProfile,
    NewEvent, SessionSeq, Source,
};
use spawn_core::id::{
    AgentId, BranchName, CommandId, ExecutionId, SessionId, TerminalName, WorkspaceId,
};
use spawn_core::mask::Mask;
use spawn_core::memory::MemoryStore;
use spawn_core::observation::{SemanticState, WaitReason};
use spawn_core::observe::{NO_JUDGE, Observer};
use spawn_core::port::{
    ArchiveMask, CommandQueue, EventLog, StoreError, TerminalHost, TranscriptArchive,
    WorkspaceStore,
};
use spawn_core::screen::{ScreenState, read_claude_screen};
use spawn_core::time::ManualClock;
use spawn_core::transcripts::{ARCHIVE_MARKER, MASK_CHANGED};

const BUSY: &str = "✽ Effecting… (27m 12s · ↓ 92.3k tokens)\n❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";
const FINISHED: &str = "✻ Sautéed for 6s · done 11:27 PM · 5 shells still running\n❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";
const HOOK_ERROR: &str = "⎿ UserPromptSubmit hook error\nFailed with non-blocking status code: /bin/sh: /Users/bytedance/.botmux/bin/botmux: No such file or directory\n❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";
const PERMISSION: &str = "Do you want to allow this tool call?\n❯ 1. Yes\n  2. No";
const SCREEN_READER: &str =
    "$ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\nbypass permissions on\nultracode";
const SCREEN_READER_BUSY: &str = "you: run sleep 20\nThought for 2s (ctrl+o to expand)\ntool: Bash (sleep 20)\nRunning…  (16s)\n(ctrl+b ctrl+b (twice) to run in background)\nNucleating…\ndeepseek-ai/DeepSeek-V4.1-Flash · 余量未知\nbypass permissions on (shift+tab to cycle)\nultracode\n$";
const SCREEN_READER_QUEUED: &str = "you: run sleep 20\ntool: Bash (sleep 20)\nRunning…  (16s)\nyou: SECOND\nctrl+x ctrl+s to send now\nNucleating…\ndeepseek-ai/DeepSeek-V4.1-Flash · 余量未知\nbypass permissions on (shift+tab to cycle)\nultracode\n$";
const SCREEN_READER_DONE: &str = "you: SECOND\nclaude: DONE\nCrunched for 24s · done 9:20 PM\ndeepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 318 tok/s\nbypass permissions on (shift+tab to cycle)\nultracode\n$";
const TS: &str = r#""timestamp":"2099-01-01T00:00:00.000Z""#;
const ROTATED_ONE: &str = "made-up-rotation-one-0123456789";
const ROTATED_TWO: &str = "made-up-rotation-two-9876543210";

fn store_with_clock() -> (Arc<MemoryStore>, Arc<ManualClock>) {
    store_with_clock_at(1_000, 0)
}

fn store() -> Arc<MemoryStore> {
    store_with_clock().0
}

fn agent() -> AgentId {
    AgentId::new("agent_one").expect("valid agent")
}

fn session() -> SessionId {
    SessionId::new("session_one").expect("valid session")
}

fn any_workspace() -> WorkspaceId {
    WorkspaceId::new("1:/workspaces/1").expect("valid workspace")
}

fn ready_panes(store: &MemoryStore, count: u64) {
    for cmd in 1..=count {
        store.set_pane(&term(cmd), READY);
    }
}

fn bridge_cfg(store: &Arc<MemoryStore>, cfg: BridgeConfig) -> Bridge {
    Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        cfg,
    )
}

fn bridge(store: &Arc<MemoryStore>) -> Bridge {
    bridge_cfg(store, BridgeConfig::new("tester"))
}

fn bridge_named(store: &Arc<MemoryStore>, name: &str) -> Bridge {
    bridge_cfg(store, BridgeConfig::new(name))
}

fn archiving_bridge(store: &Arc<MemoryStore>) -> Bridge {
    bridge(store).with_transcript_archive(store.clone())
}

fn fast_fail_bridge(store: &Arc<MemoryStore>) -> Bridge {
    let mut config = BridgeConfig::new("tester");
    config.ready_attempts = 2;
    config.ready_interval = Duration::from_millis(1);
    bridge_cfg(store, config)
}

fn start_cmd(prompt: &str) -> CommandAction {
    start_action(prompt, None, None)
}

fn resume_action(prompt: Option<&str>) -> CommandAction {
    CommandAction::Resume {
        prompt: prompt.map(str::to_string),
        model: None,
    }
}

fn submit(store: &MemoryStore, key: &str, action: CommandAction) -> CommandId {
    submit_for(store, "tester", "agent_one", "session_one", key, action)
}

fn submit_start(store: &MemoryStore, prompt: &str) -> CommandId {
    submit(store, "key_start", start_cmd(prompt))
}

fn stop(store: &MemoryStore) {
    submit(store, "key_stop", CommandAction::Stop {});
}

fn resume(store: &MemoryStore, key: &str) {
    submit(store, key, resume_action(Some("go on")));
}

fn pane_tail(store: &MemoryStore, cmd: u64) -> String {
    store
        .capture_tail(&term(cmd), &any_workspace(), 40)
        .expect("pane exists")
}

fn count_name(store: &MemoryStore, name: &str) -> usize {
    names(store).into_iter().filter(|n| *n == name).count()
}

fn assert_start_fails(pane: Option<&str>) -> (Arc<MemoryStore>, String) {
    let store = store();
    let mut bridge = fast_fail_bridge(&store);
    if let Some(p) = pane {
        store.set_pane(&term(1), p);
    }
    submit_start(&store, "list the files");
    tick(&mut bridge, &store);
    let err = last_command_failure_error(&store).expect("the start failed");
    (store, err)
}

fn append_ev(
    store: &MemoryStore,
    execution_id: Option<ExecutionId>,
    source: Source,
    source_event_id: Option<&str>,
    kind: EventKind,
) {
    EventLog::append(
        store,
        NewEvent {
            agent_id: agent(),
            session_id: session(),
            execution_id,
            source,
            source_event_id: source_event_id.map(str::to_string),
            kind,
        },
    )
    .expect("append succeeds");
}

fn tick(bridge: &mut Bridge, store: &Arc<MemoryStore>) -> TickReport {
    drive_ticks(bridge, store, |r, _| r.commands == 0).expect("tick succeeds")
}

fn tick_fresh(store: &Arc<MemoryStore>) -> TickReport {
    let mut bridge = bridge(store);
    bridge.recover().expect("recover succeeds");
    tick(&mut bridge, store)
}

fn names(store: &MemoryStore) -> Vec<&'static str> {
    events(store).iter().map(|e| e.kind.name()).collect()
}

fn ended(store: &MemoryStore) -> Vec<EndCause> {
    events(store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ExecutionEnded { cause, .. } => Some(cause),
            _ => None,
        })
        .collect()
}

fn ended_with_code(store: &MemoryStore) -> Option<(EndCause, Option<i32>)> {
    events(store).into_iter().find_map(|e| match e.kind {
        EventKind::ExecutionEnded {
            cause, exit_code, ..
        } => Some((cause, exit_code)),
        _ => None,
    })
}

fn command_failures(store: &MemoryStore) -> Vec<String> {
    events(store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::CommandFinished {
                succeeded: false,
                error,
                ..
            } => error,
            _ => None,
        })
        .collect()
}

fn last_command_failure_error(store: &MemoryStore) -> Option<String> {
    command_failures(store).pop()
}

fn assert_warns(report: &TickReport, needle: &str) {
    assert!(
        report.warnings.iter().any(|w| w.contains(needle)),
        "{:?}",
        report.warnings
    );
}

fn ws_call_count(store: &MemoryStore, pred: impl Fn(&str) -> bool) -> usize {
    store.workspace_calls().iter().filter(|c| pred(c)).count()
}

fn transcript_of_latest(store: &MemoryStore) -> (String, String) {
    let evs = events(store);
    let native = evs
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::NativeSessionStarted {
                native_session_id, ..
            } => Some(native_session_id.clone()),
            _ => None,
        })
        .expect("a native session");
    let workspace = evs
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::ExecutionStarted { workspace, .. } => Some(workspace.clone()),
            _ => None,
        })
        .expect("an execution");
    let path = transcript_path(
        &BridgeConfig::new("tester").claude_projects,
        &workspace,
        &native,
    );
    (native, path)
}

fn stop_and_resume(
    store: &Arc<MemoryStore>,
    bridge: &mut Bridge,
    prompt: Option<&str>,
) -> TickReport {
    submit(store, "key_stop", CommandAction::Stop {});
    tick(bridge, store);
    submit(store, "key_resume", resume_action(prompt));
    tick(bridge, store)
}

fn launch_flag_value(store: &MemoryStore, flag: &str) -> Option<String> {
    let launch = store.launches().pop().expect("a launch");
    launch
        .arguments
        .windows(2)
        .find(|p| p[0] == flag)
        .map(|p| p[1].clone())
}

fn assert_masked(store: &MemoryStore, native: &str, must_have: &str, forbidden: &[&str]) -> String {
    let text = archived(store, native);
    assert!(text.contains(must_have), "{text}");
    for secret in forbidden {
        assert!(!text.contains(secret), "leaked {secret}: {text}");
    }
    text
}

fn following() -> (Arc<MemoryStore>, Bridge, String) {
    let store = store();
    ready_panes(&store, 1);
    let mut bridge = bridge(&store);
    submit_start(&store, "work");
    tick(&mut bridge, &store);
    let (_, path) = transcript_of_latest(&store);
    (store, bridge, path)
}

fn tool_line(uuid: &str, tool: &str) -> String {
    format!(
        "{{\"type\":\"assistant\",\"uuid\":\"{uuid}\",{TS},\
         \"message\":{{\"content\":[{{\"type\":\"tool_use\",\"id\":\"{tool}\",\"name\":\"Bash\"}}]}}}}\n"
    )
}

fn turn_end(uuid: &str) -> String {
    format!("{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"{uuid}\",{TS}}}\n")
}

fn user_line(uuid: &str, text: &str) -> String {
    format!(
        "{{\"type\":\"user\",\"uuid\":\"{uuid}\",{TS},\"message\":{{\"content\":\"{text}\"}}}}\n"
    )
}

fn said_line(uuid: &str, text: &str) -> String {
    format!(
        "{{\"type\":\"assistant\",\"uuid\":\"{uuid}\",{TS},\"message\":{{\"content\":\"{text}\"}}}}\n"
    )
}

fn tools_started(store: &MemoryStore) -> Vec<String> {
    events(store)
        .into_iter()
        .filter(|e| e.source == Source::Claude && e.kind.name() == "tool.started")
        .map(|e| e.source_event_id.unwrap_or_default())
        .collect()
}

fn reread(report: &TickReport) -> usize {
    report
        .warnings
        .iter()
        .filter(|w| w.contains("reading it again from the start"))
        .count()
}

fn commits(store: &MemoryStore) -> usize {
    ws_call_count(store, |c| c == "commit")
}

#[test]
fn ids_arguments_and_memory_backend_contracts() {
    assert!(AgentId::new("").is_err());
    assert!(AgentId::new("x".repeat(257)).is_err());
    assert!(AgentId::new("agent_one").is_ok());
    assert!(TerminalName::new("spawn-exec_1").is_ok());
    let workspace = WorkspaceId::new("1:/workspaces/3").expect("valid workspace");
    assert_eq!(
        (workspace.sandbox(), workspace.path()),
        ("1", "/workspaces/3")
    );
    assert!(WorkspaceId::new("1:workspaces/3").is_err());

    let arguments = claude_arguments(
        NativeSession::Resume("native-1"),
        &claude_settings(None, ModelProfile::Default),
    );
    assert_eq!(
        arguments[..2],
        ["--allow-dangerously-skip-permissions", "--settings"]
    );
    let settings = &arguments[2];
    assert!(
        !settings.contains("hooks"),
        "events come from the transcript"
    );
    assert!(settings.contains("skipDangerousModePermissionPrompt"));
    assert_eq!(arguments[3..], ["--resume", "native-1"]);
    let fresh = claude_arguments(NativeSession::New("native-2"), settings);
    assert_eq!(fresh[3..], ["--session-id", "native-2"]);

    let store = store();
    let concrete: &MemoryStore = store.as_ref();
    contract::event_log("mem_evt", concrete);
    contract::one_execution("mem_one", concrete);
    contract::command_queue("mem_cmd", concrete, concrete);
    contract::workspace_store("mem_ws", concrete);
    contract::terminal("mem_tty", concrete);
    contract::terminal_files("mem_files", concrete, "/scratch");
    contract::transcript_archive("mem_archive", concrete);
}

#[test]
fn events_round_trip_through_json() {
    let kinds = [
        EventKind::MessageReceived {},
        EventKind::ToolStarted {
            tool_name: "Bash".to_string(),
            tool_use_id: "tool_1".to_string(),
            summary: None,
            summary_whole: false,
        },
        EventKind::CommandAccepted {
            command_id: CommandId(7),
        },
        EventKind::ExecutionEnded {
            cause: EndCause::Exited,
            exit_code: Some(0),
            signal: None,
            evidence: None,
        },
    ];
    for kind in kinds {
        let value = serde_json::to_value(&kind).expect("serialize");
        assert!(value.get("name").is_some(), "kind carries a name tag");
        let back: EventKind = serde_json::from_value(value).expect("deserialize");
        assert_eq!(back, kind);
        assert_eq!(back.name(), kind.name());
    }
    assert_eq!(Source::parse("claude"), Some(Source::Claude));
    assert_eq!(Source::Gateway.as_str(), "gateway");
    assert!(Source::parse("nope").is_none());

    let started = serde_json::json!({
        "name": "execution.started",
        "detail": {"engine": "codex", "terminal": "spawn-exec_1", "workspace": "1:/w", "command_id": 1},
    });
    assert!(matches!(
        serde_json::from_value::<EventKind>(started),
        Ok(EventKind::ExecutionStarted { engine, .. }) if engine == "codex"
    ));

    let old = serde_json::json!({
        "name": "execution.started",
        "detail": {"engine": ENGINE, "terminal": "spawn-exec_1", "workspace": "1:/w", "command_id": 1},
    });
    let read: EventKind = serde_json::from_value(old).expect("an old record reads");
    let written = serde_json::to_value(&read).expect("serialize");
    assert!(written["detail"].get("terminal").is_none(), "{written}");
    assert_eq!(
        serde_json::from_value::<EventKind>(written).expect("reads back"),
        read
    );
    assert_eq!(
        TerminalName::for_execution(&ExecutionId::new("exec_1").expect("valid")).as_str(),
        "spawn-exec_1"
    );

    let native = serde_json::json!({
        "name": "session.native_started",
        "detail": {"engine": ENGINE, "native_session_id": "n1", "transcript_path": null},
    });
    let read: EventKind = serde_json::from_value(native.clone()).expect("an old record reads");
    assert!(matches!(
        &read,
        EventKind::NativeSessionStarted {
            engine_version: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(&read).expect("serialize"), native);

    let versioned = EventKind::NativeSessionStarted {
        engine: ENGINE.to_string(),
        native_session_id: "n1".to_string(),
        transcript_path: None,
        engine_version: Some("2.1.318".to_string()),
    };
    let written = serde_json::to_value(&versioned).expect("serialize");
    assert_eq!(written["detail"]["engine_version"], "2.1.318");
    assert_eq!(
        serde_json::from_value::<EventKind>(written).expect("reads back"),
        versioned
    );

    let start = |engine: &str| {
        serde_json::from_value::<CommandAction>(
            serde_json::json!({"type": "start", "engine": engine, "prompt": "x"}),
        )
    };
    assert!(start(ENGINE).is_ok());
    assert!(start("codex").is_ok());
    let refused = start("opencode").expect_err("opencode is not an engine");
    assert!(
        refused.to_string().contains("unknown engine opencode"),
        "{refused}"
    );
    let unnamed = serde_json::json!({"type": "start", "prompt": "x"});
    assert!(matches!(
        serde_json::from_value::<CommandAction>(unnamed),
        Ok(CommandAction::Start { engine, .. }) if engine == ENGINE
    ));
}

#[test]
fn screen_reads_the_tail_not_the_history() {
    for (pane, expected) in [
        (READY, ScreenState::Ready),
        (BUSY, ScreenState::Busy),
        (FINISHED, ScreenState::Ready),
        (HOOK_ERROR, ScreenState::Error),
        (PERMISSION, ScreenState::Permission),
        ("❯ hello", ScreenState::Drafted),
        (SCREEN_READER, ScreenState::Ready),
        (SCREEN_READER_BUSY, ScreenState::Busy),
        (SCREEN_READER_QUEUED, ScreenState::Busy),
        (SCREEN_READER_DONE, ScreenState::Ready),
        ("$ hello\ndeepseek-ai", ScreenState::Drafted),
        ("$HOME/x", ScreenState::Unknown),
        ("", ScreenState::Unknown),
        ("no prompt here", ScreenState::Unknown),
        (
            "\u{1b}[2K\u{1b}[1m✽ Effecting…\u{1b}[0m\n\u{1b}[2K❯ \n  model line",
            ScreenState::Busy,
        ),
        ("\u{1b}[2K❯ \u{1b}[0m\n  model line", ScreenState::Ready),
    ] {
        assert_eq!(read_claude_screen(pane).state, expected, "{pane:?}");
    }

    assert!(!read_claude_screen(BUSY).state.accepts_input());
    assert!(read_claude_screen(READY).state.accepts_input());
    let failed = "you: work\nAPI Error: 529 {\"type\":\"error\"}\n\n❯ ";
    assert_eq!(read_claude_screen(failed).state, ScreenState::Error);
    assert!(read_claude_screen(failed).state.accepts_input());

    let mut history = String::from("✽ Effecting… (27m 12s)\n");
    for line in 0..60 {
        let _ = std::fmt::Write::write_fmt(&mut history, format_args!("old output line {line}\n"));
    }
    history.push_str(READY);
    assert_eq!(read_claude_screen(&history).state, ScreenState::Ready);

    let padded = format!("Welcome to Claude Code\n\n{READY}{}", "\n".repeat(60));
    assert_eq!(read_claude_screen(&padded).state, ScreenState::Ready);
}

#[test]
fn bridge_lifecycle_start_stop_and_refold_contracts() {
    let store = store();
    ready_panes(&store, 3);
    submit_start(&store, "first");
    tick_fresh(&store);
    stop(&store);
    let report = tick_fresh(&store);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(ended(&store), vec![EndCause::Stopped]);
    submit(&store, "key_again", start_cmd("second"));
    tick_fresh(&store);
    assert!(command_failures(&store).is_empty(), "{:?}", names(&store));
    assert_eq!(count_name(&store, "command.finished"), 3);
    store
        .terminate(&term(3), &any_workspace())
        .expect("kill succeeds");
    tick_fresh(&store);
    tick_fresh(&store);
    assert_eq!(ended(&store), vec![EndCause::Stopped, EndCause::Lost]);

    let s2 = self::store();
    let mut b2 = bridge(&s2);
    ready_panes(&s2, 1);
    submit_start(&s2, "list the files");
    let report = tick(&mut b2, &s2);
    assert!(report.commands >= 1 && report.warnings.is_empty());
    assert_eq!(
        names(&s2),
        [
            "command.accepted",
            "command.step",
            "execution.started",
            "session.native_started",
            "screen.observed",
            "message.typed",
            "command.step",
            "command.step",
            "command.finished",
        ]
    );
    let pane = pane_tail(&s2, 1);
    assert!(
        pane.contains("list the files [spawn message #1]") && pane.contains("spawn ack 1 done"),
        "{pane}"
    );
    assert_eq!(b2.session_count(), 1);
    let launch = s2.launches().pop().expect("a launch");
    let workspace = launch
        .environment
        .iter()
        .find(|(name, _)| name == "SPAWN_WORKSPACE")
        .map(|(_, value)| value.as_str());
    assert_eq!(workspace, Some(launch.workspace.path()));
    s2.mark_dirty(&any_workspace());
    stop(&s2);
    tick(&mut b2, &s2);
    assert!(names(&s2).contains(&"artifact.committed"));
    assert!(!s2.is_alive(&term(1), &any_workspace()).expect("alive"));
}

struct Unread(Arc<MemoryStore>);

impl EventLog for Unread {
    fn append(&self, event: NewEvent) -> Result<Appended, StoreError> {
        EventLog::append(self.0.as_ref(), event)
    }

    fn read_global(
        &self,
        _after: GlobalPosition,
        _limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        Ok(Vec::new())
    }
}

#[test]
fn a_second_bridge_that_missed_the_start_is_refused_by_the_log() {
    let store = store();
    let first = term(1);
    store.set_pane(&first, READY);
    submit_start(&store, "first");
    tick_fresh(&store);

    submit(&store, "key_again", start_cmd("second"));
    let mut other = Bridge::new(
        Arc::new(Unread(store.clone())),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("other"),
    );
    tick(&mut other, &store);

    let failures = command_failures(&store);
    assert_eq!(failures.len(), 1, "{:?}", names(&store));
    assert!(failures[0].contains("already runs"), "{failures:?}");
    assert_eq!(count_name(&store, "execution.started"), 1);
    assert_eq!(store.launches().len(), 1, "no second engine");
    assert_eq!(ws_call_count(&store, |c| c == "unmount"), 1);
    assert!(store.is_alive(&first, &any_workspace()).expect("alive"));
    assert!(tick_fresh(&store).warnings.is_empty());
    assert!(ended(&store).is_empty());
}

#[test]
fn the_bridge_follows_the_transcript_the_screen_and_the_exit_without_hooks() {
    let store = store();
    let mut bridge = bridge(&store);
    let execution = ExecutionId::for_command(CommandId(1));
    let terminal = term(1);
    store.set_pane(&terminal, READY);
    submit_start(&store, "list the files");
    tick(&mut bridge, &store);

    let (native, path) = events(&store)
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::NativeSessionStarted {
                native_session_id,
                transcript_path,
                ..
            } => Some((native_session_id, transcript_path.expect("a path"))),
            _ => None,
        })
        .expect("the start records the native session");
    assert_eq!(native, claude_session_id(&execution));
    store.append_file(
        &path,
        &format!(
            "{}\
             {{\"type\":\"user\",\"uuid\":\"u1\",{TS},\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_9\"}}]}}}}\n\
             {{\"type\":\"system\",\"subtype\":\"turn_dur",
            tool_line("a1", "toolu_9")
        ),
    );
    tick(&mut bridge, &store);
    tick(&mut bridge, &store);
    let engine_events = |s: &MemoryStore| -> Vec<&'static str> {
        events(s)
            .into_iter()
            .filter(|e| e.source == Source::Claude)
            .map(|e| e.kind.name())
            .collect()
    };
    assert_eq!(
        engine_events(&store),
        vec!["tool.started", "tool.completed"]
    );
    store.append_file(&path, &format!("ation\",\"uuid\":\"s1\",{TS}}}\n"));
    tick(&mut bridge, &store);
    assert_eq!(
        engine_events(&store),
        vec!["tool.started", "tool.completed", "turn.stopped"]
    );

    store.set_pane(
        &terminal,
        "✽ Effecting… (esc to interrupt)\n❯ \n  model line",
    );
    let busy = |s: &MemoryStore| {
        events(s)
            .into_iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    EventKind::ScreenObserved {
                        state: ScreenState::Busy,
                        ..
                    }
                )
            })
            .count()
    };
    tick(&mut bridge, &store);
    assert_eq!(busy(&store), 0, "one reading is not a fact yet");
    tick(&mut bridge, &store);
    assert_eq!(busy(&store), 1);
    tick(&mut bridge, &store);
    assert_eq!(busy(&store), 1, "an unchanged screen is not recorded again");

    store.append_file(
        &format!("{}/.spawn/exit-{execution}", any_workspace().path()),
        "3",
    );
    tick(&mut bridge, &store);
    assert_eq!(ended_with_code(&store), Some((EndCause::Exited, Some(3))));
}

#[test]
fn the_engine_version_is_read_from_the_transcript_once_per_execution() {
    let store = store();
    ready_panes(&store, 1);
    submit_start(&store, "list the files");
    tick_fresh(&store);
    let path = events(&store)
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::NativeSessionStarted {
                transcript_path, ..
            } => transcript_path,
            _ => None,
        })
        .expect("the start records the transcript");
    store.append_file(
        &path,
        &format!(
            "{{\"type\":\"user\",\"uuid\":\"u1\",{TS},\"version\":\"2.1.318\",\"message\":{{\"content\":\"go\"}}}}\n\
             {{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"s1\",{TS},\"version\":\"2.1.318\"}}\n"
        ),
    );
    tick_fresh(&store);
    tick_fresh(&store);
    let versions: Vec<(Source, Option<String>)> = events(&store)
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::NativeSessionStarted { engine_version, .. } => {
                Some((e.source, engine_version))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        versions,
        vec![
            (Source::Bridge, None),
            (Source::Claude, Some("2.1.318".to_string()))
        ]
    );
}

#[test]
fn a_resume_restores_a_deleted_transcript_from_the_archive() {
    let store = store();
    ready_panes(&store, 3);
    let mut bridge = archiving_bridge(&store);
    submit_start(&store, "first");
    tick(&mut bridge, &store);
    let (native, first) = transcript_of_latest(&store);
    store.append_file(&first, &(user_line("u1", "go") + &turn_end("s1")));
    tick(&mut bridge, &store);
    bridge
        .tick()
        .expect("checkpoint the turn end, and copy the transcript");
    let lengths = store.copies(&agent(), &native).expect("copies");
    assert_eq!(lengths.len(), 1, "copied at the turn end");

    let rewritten = user_line("u1", "GO");
    store.replace_file(&first, rewritten.as_bytes());
    stop(&store);
    tick(&mut bridge, &store);
    assert_eq!(ended(&store), vec![EndCause::Stopped]);
    assert_eq!(
        store.copies(&agent(), &native).expect("copies"),
        vec![lengths[0], u64::try_from(rewritten.len()).expect("fits")]
    );

    store.remove_file(&first);
    resume(&store, "key_resume");
    assert_warns(&tick(&mut bridge, &store), "restored");
    let (_, resumed) = transcript_of_latest(&store);
    assert_eq!(
        store
            .read_from(&any_workspace(), &resumed, 0)
            .expect("read"),
        Some(rewritten.into_bytes())
    );
    assert_eq!(
        launch_flag_value(&store, "--resume").as_deref(),
        Some(native.as_str())
    );
}

fn assert_reread(
    bridge: &mut Bridge,
    store: &Arc<MemoryStore>,
    want_reread: usize,
    want_tools: usize,
) {
    let report = tick(bridge, store);
    assert_eq!(reread(&report), want_reread, "{:?}", report.warnings);
    assert_eq!(tools_started(store).len(), want_tools);
}

#[test]
fn transcript_shrink_replace_and_batch_checkpoint_contracts() {
    let (shrank, mut b1, p1) = following();
    shrank.append_file(
        &p1,
        &(tool_line("a1", "toolu_1") + &tool_line("a2", "toolu_2")),
    );
    assert_reread(&mut b1, &shrank, 0, 2);
    shrank.replace_file(&p1, tool_line("b1", "toolu_3").as_bytes());
    assert_reread(&mut b1, &shrank, 1, 3);
    shrank.append_file(&p1, &tool_line("b2", "toolu_4"));
    assert_reread(&mut b1, &shrank, 0, 4);
    tick(&mut b1, &shrank);
    assert_eq!(tools_started(&shrank).len(), 4);

    let (longer, mut b2, p2) = following();
    let first = tool_line("a1", "toolu_1") + &tool_line("a2", "toolu_2");
    longer.append_file(&p2, &first);
    assert_reread(&mut b2, &longer, 0, 2);
    let restored = tool_line("z1", "toolu_0") + &first + &tool_line("a3", "toolu_3");
    longer.replace_file(&p2, restored.as_bytes());
    assert_reread(&mut b2, &longer, 1, 4);
    tick(&mut b2, &longer);
    let started = tools_started(&longer);
    let mut unique = started.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), started.len(), "no line twice: {started:?}");

    let (same, mut b3, p3) = following();
    same.append_file(&p3, &tool_line("a1", "toolu_1"));
    tick(&mut b3, &same);
    let other = tool_line("c9", "toolu_9");
    assert_eq!(other.len(), tool_line("a1", "toolu_1").len());
    same.replace_file(&p3, other.as_bytes());
    assert_reread(&mut b3, &same, 1, 2);
    same.append_file(&p3, &tool_line("c8", "toolu_8"));
    assert_reread(&mut b3, &same, 0, 3);

    let turns = |count: usize| -> String {
        (1..=count)
            .map(|n| {
                tool_line(&format!("a{n}"), &format!("toolu_{n}")) + &turn_end(&format!("s{n}"))
            })
            .collect()
    };
    let stopped = |s: &MemoryStore| {
        events(s)
            .iter()
            .filter(|e| e.kind.name() == "turn.stopped")
            .count()
    };
    let commits_of = |count: usize| -> (usize, usize) {
        let (store, mut bridge, path) = following();
        store.append_file(&path, &turns(count));
        let before = commits(&store);
        tick(&mut bridge, &store);
        let first = commits(&store) - before;
        assert_eq!(stopped(&store), count);
        store.replace_file(&path, (turn_end("s0") + &turns(count)).as_bytes());
        let before = commits(&store);
        let report = tick(&mut bridge, &store);
        assert_eq!(reread(&report), 1, "{:?}", report.warnings);
        assert_eq!(stopped(&store), count + 1);
        (first, commits(&store) - before)
    };
    assert_eq!(commits_of(1), commits_of(5));
    assert_eq!(commits_of(5).0, 1);
}

#[test]
fn a_resume_and_a_restart_follow_on_without_reading_again() {
    let store = store();
    ready_panes(&store, 3);
    let mut bridge = archiving_bridge(&store);
    submit_start(&store, "work");
    tick(&mut bridge, &store);
    let (_, path) = transcript_of_latest(&store);
    let long: String = (1..=50)
        .map(|n| tool_line(&format!("a{n:02}"), &format!("toolu_{n:02}")))
        .collect();
    store.append_file(&path, &long);
    tick(&mut bridge, &store);
    assert_eq!(
        reread(&stop_and_resume(&store, &mut bridge, Some("go on"))),
        0
    );
    let (_, resumed) = transcript_of_latest(&store);
    assert_ne!(
        resumed, path,
        "restored into the new workspace from the archive"
    );
    store.append_file(&resumed, &tool_line("b1", "toolu_b1"));
    for _ in 0..2 {
        assert_eq!(reread(&tick(&mut bridge, &store)), 0);
    }
    assert_eq!(tools_started(&store).len(), 51);

    let restart = |s: &Arc<MemoryStore>| {
        let mut b = archiving_bridge(s);
        b.recover().expect("recover");
        b
    };
    drop(bridge);
    let mut bridge = restart(&store);
    store.append_file(&resumed, &tool_line("b2", "toolu_b2"));
    for _ in 0..2 {
        assert_eq!(reread(&tick(&mut bridge, &store)), 0);
    }
    assert_eq!(tools_started(&store).len(), 52);

    drop(bridge);
    let mut bridge = restart(&store);
    store.replace_file(&resumed, tool_line("c1", "toolu_c1").as_bytes());
    let report = tick(&mut bridge, &store);
    assert_eq!(reread(&report), 1, "{:?}", report.warnings);
    assert_eq!(tools_started(&store).len(), 53);
}

#[test]
fn resume_missing_empty_and_stored_native_session_contracts() {
    let (gone, mut b1, first) = following();
    gone.append_file(&first, &user_line("u1", "go"));
    tick(&mut b1, &gone);
    stop_and_resume(&gone, &mut b1, None);
    let failure = last_command_failure_error(&gone).expect("the resume failed");
    assert!(failure.contains("start the agent blank"), "{failure}");
    assert_eq!(gone.launches().len(), 1, "no engine was started blank");
    assert_eq!(
        gone.workspace_calls().last().map(String::as_str),
        Some("unmount")
    );

    let empty = store();
    ready_panes(&empty, 3);
    let mut b2 = bridge(&empty);
    submit_start(&empty, "first");
    tick(&mut b2, &empty);
    let (native, _) = transcript_of_latest(&empty);
    assert_warns(
        &stop_and_resume(&empty, &mut b2, Some("go on")),
        "wrote no transcript",
    );
    assert_eq!(launch_flag_value(&empty, "--resume"), None);
    let fresh = launch_flag_value(&empty, "--session-id").expect("a native session of its own");
    assert_ne!(fresh, native);
    assert!(pane_tail(&empty, 3).contains("go on"));

    let stored = store();
    let mut b3 = bridge(&stored);
    append_ev(
        &stored,
        None,
        Source::Claude,
        None,
        EventKind::NativeSessionStarted {
            engine: ENGINE.to_string(),
            native_session_id: "native-7".to_string(),
            transcript_path: None,
            engine_version: None,
        },
    );
    stored.append_file(
        &transcript_path(
            &BridgeConfig::new("tester").claude_projects,
            &any_workspace(),
            "native-7",
        ),
        &user_line("u1", "go"),
    );
    ready_panes(&stored, 1);
    submit(&stored, "key_resume", resume_action(Some("继续")));
    tick(&mut b3, &stored);
    let accepted = events(&stored)
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::CommandAccepted { command_id } => Some(command_id),
            _ => None,
        })
        .expect("the command was accepted");
    let started = events(&stored)
        .into_iter()
        .find(|e| e.kind.name() == "execution.started")
        .expect("resume started an execution");
    assert_eq!(accepted, CommandId(1));
    assert_eq!(
        started.execution_id,
        Some(ExecutionId::for_command(CommandId(1)))
    );
    assert!(pane_tail(&stored, 1).contains("继续"));
    assert_eq!(
        launch_flag_value(&stored, "--resume").as_deref(),
        Some("native-7")
    );
}

#[test]
fn exit_race_and_ready_wait_failure_contracts() {
    let (ex, mut eb, _) = following();
    let execution = ExecutionId::for_command(CommandId(1));
    ex.exit_on_next_check(
        &term(1),
        &format!("{}/.spawn/exit-{execution}", any_workspace().path()),
        "0",
    );
    tick(&mut eb, &ex);
    assert_eq!(ended_with_code(&ex), Some((EndCause::Exited, Some(0))));

    let (untyped, _) = assert_start_fails(None);
    assert!(names(&untyped).ends_with(&["execution.ended", "command.finished"]));

    let (_, redacted) = assert_start_fails(Some(
        "Detected a custom API key in your environment\n\n\
         ANTHROPIC_API_KEY: sk-ant-...Zq9xW3vT0aBcDeFgHiJk\n\n\
         Do you want to use this API key?\n\
         \u{276f} 1. Yes\n  2. No (recommended)\n",
    ));
    assert!(
        redacted.starts_with("pane never became ready, last state "),
        "{redacted}"
    );
    assert!(
        redacted.contains("; last pane: Detected a custom API key")
            && redacted.contains("Do you want to use this API key?"),
        "{redacted}"
    );
    assert!(
        !redacted.contains("Zq9x"),
        "the key's tail leaked: {redacted}"
    );

    let (_, blank) = assert_start_fails(Some("\n   \n"));
    assert!(
        blank.starts_with("pane never became ready") && !blank.contains("; last pane:"),
        "{blank}"
    );

    let (busy, _) = assert_start_fails(Some(BUSY));
    assert!(matches!(
        events(&busy).pop().expect("an event").kind,
        EventKind::CommandFinished {
            succeeded: false,
            ..
        }
    ));
}

#[test]
fn observer_writes_only_on_change() {
    let store = store();
    let mut observer = Observer::new(store.clone());

    append_ev(
        &store,
        Some(ExecutionId::for_command(CommandId(1))),
        Source::Bridge,
        None,
        EventKind::ExecutionStarted {
            engine: ENGINE.to_string(),
            workspace: any_workspace(),
            command_id: CommandId(1),
            fork: None,
            model: ModelProfile::Default,
            transcript_from: None,
            launch: None,
        },
    );
    append_ev(
        &store,
        None,
        Source::Claude,
        Some("t1:started"),
        EventKind::ToolStarted {
            tool_name: "Bash".to_string(),
            tool_use_id: "t1".to_string(),
            summary: None,
            summary_whole: false,
        },
    );

    assert_eq!(observer.tick().expect("tick succeeds"), 1);
    let recorded = events(&store)
        .into_iter()
        .find(|e| e.kind.name() == "observation.recorded")
        .expect("an observation exists");
    match recorded.kind {
        EventKind::ObservationRecorded { observation } => {
            assert_eq!(observation.state, SemanticState::Working);
        }
        other => panic!("unexpected {other:?}"),
    }

    assert_eq!(
        observer.tick().expect("tick succeeds"),
        0,
        "no change, no write"
    );
    let mut next = Observer::new(store.clone());
    next.recover().expect("recover succeeds");
    assert_eq!(next.tick().expect("tick succeeds"), 0);

    append_ev(
        &store,
        None,
        Source::Claude,
        None,
        EventKind::TurnStopped {
            input_tokens: None,
            output_tokens: None,
        },
    );
    assert_eq!(observer.tick().expect("tick succeeds"), 1);
    match events(&store).pop().expect("an event").kind {
        EventKind::ObservationRecorded { observation } => {
            assert_eq!(observation.state, SemanticState::Waiting);
            assert!(observation.based_on_seq >= SessionSeq(1));
            assert_eq!(observation.judge, NO_JUDGE);
            assert!(observation.ambiguity.is_some());
            assert_eq!(observation.reason, Some(WaitReason::JudgeUnavailable));
            assert!(observation.attention);
            assert_eq!(
                observation.attention_reason.as_deref(),
                Some("judge_unavailable")
            );
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn lease_ttl_expires_and_takes_the_command_again() {
    let (store, clock) = store_with_clock();
    let id = submit(&store, "key_1", start_cmd("x"));

    let first = store
        .claim("w1", Duration::from_mins(1))
        .expect("claim")
        .expect("ready");
    assert_eq!(first.command_id, id);
    assert_eq!(first.attempt, 1);
    assert!(
        store
            .claim("w2", Duration::from_mins(1))
            .expect("claim")
            .is_none()
    );

    clock.advance(Duration::from_secs(61));
    let second = store
        .claim("w2", Duration::from_mins(1))
        .expect("claim")
        .expect("the expired lease is taken again");
    assert_eq!(second.attempt, 2);
    assert!(store.finish(&first, &Outcome::Succeeded).is_err());
    store
        .finish(&second, &Outcome::Succeeded)
        .expect("the current attempt finishes");
}

struct Rotating {
    state: Mutex<RotatingState>,
}

struct RotatingState {
    value: String,
    had: bool,
    rotate_after_next: Option<String>,
    built: Option<(String, Arc<Mask>)>,
}

impl Rotating {
    fn new(value: &str) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(RotatingState {
                value: value.to_string(),
                had: true,
                rotate_after_next: None,
                built: None,
            }),
        })
    }
    fn rotate(&self, value: &str) {
        self.state.lock().expect("lock").value = value.to_string();
    }
    fn had(&self, had: bool) {
        self.state.lock().expect("lock").had = had;
    }
    fn rotate_after_next(&self, value: &str) {
        self.state.lock().expect("lock").rotate_after_next = Some(value.to_string());
    }
}

impl ArchiveMask for Rotating {
    fn mask(&self) -> Result<Arc<Mask>, String> {
        let mut state = self.state.lock().expect("lock");
        if !state.had {
            return Err("/made-up/cred/spawn.env is unreadable".to_string());
        }
        let mask = match &state.built {
            Some((value, mask)) if *value == state.value => mask.clone(),
            _ => {
                let mask = Arc::new(Mask::new(
                    &[(
                        "spawn.env:API_TOKEN".to_string(),
                        state.value.as_bytes().to_vec(),
                    )],
                    ARCHIVE_MARKER,
                ));
                state.built = Some((state.value.clone(), mask.clone()));
                mask
            }
        };
        if let Some(next) = state.rotate_after_next.take() {
            state.value = next;
        }
        Ok(mask)
    }

    fn current(&self, mask: &Arc<Mask>) -> bool {
        let state = self.state.lock().expect("lock");
        state.had
            && state
                .built
                .as_ref()
                .is_some_and(|(value, built)| *value == state.value && Arc::ptr_eq(built, mask))
    }
}

fn masked_following() -> (Arc<MemoryStore>, Bridge, Arc<Rotating>, String, String) {
    let store = store();
    ready_panes(&store, 3);
    let source = Rotating::new(ROTATED_ONE);
    let mut bridge = archiving_bridge(&store).with_archive_mask(source.clone());
    submit_start(&store, "first");
    tick(&mut bridge, &store);
    let (native, path) = transcript_of_latest(&store);
    (store, bridge, source, native, path)
}

fn archived(store: &MemoryStore, native: &str) -> String {
    let copies = store.copies(&agent(), native).expect("copies");
    (0..copies.len())
        .map(|copy| {
            String::from_utf8(
                store
                    .read(&agent(), native, copy, 0, usize::MAX)
                    .expect("read"),
            )
            .expect("utf-8")
        })
        .collect()
}

#[test]
fn masked_archive_failure_and_rotation_contracts() {
    let (store, mut bridge, source, native, path) = masked_following();
    store.append_file(&path, &said_line("u1", ROTATED_ONE));
    tick(&mut bridge, &store);
    tick(&mut bridge, &store);
    let first = assert_masked(
        &store,
        &native,
        "[REDACTED:spawn.env:API_TOKEN]",
        &[ROTATED_ONE],
    );
    source.had(false);
    store.append_file(&path, &said_line("u2", ROTATED_ONE));
    assert_warns(&tick(&mut bridge, &store), "the credential mask");
    assert_warns(
        &stop_and_resume(&store, &mut bridge, Some("go on")),
        "the credential mask",
    );
    assert_eq!(ended(&store), vec![EndCause::Stopped]);
    let (_, resumed) = transcript_of_latest(&store);
    store.append_file(&resumed, &said_line("u3", ROTATED_ONE));
    tick(&mut bridge, &store);
    assert_eq!(archived(&store, &native), first);
    source.had(true);
    for _ in 0..3 {
        tick(&mut bridge, &store);
    }
    assert_masked(&store, &native, "u3", &[ROTATED_ONE]);

    let (s2, mut b2, src2, nat2, p2) = masked_following();
    s2.append_file(&p2, &said_line("u1", ROTATED_ONE));
    tick(&mut b2, &s2);
    stop(&s2);
    tick(&mut b2, &s2);
    src2.rotate(ROTATED_TWO);
    resume(&s2, "key_resume");
    tick(&mut b2, &s2);
    let (_, res2) = transcript_of_latest(&s2);
    s2.append_file(&res2, &said_line("u2", ROTATED_TWO));
    tick(&mut b2, &s2);
    tick(&mut b2, &s2);
    assert_masked(&s2, &nat2, "u2", &[ROTATED_TWO, ROTATED_ONE]);

    let (s3, mut b3, src3, nat3, p3) = masked_following();
    s3.append_file(&p3, &said_line("u1", ROTATED_ONE));
    tick(&mut b3, &s3);
    let before = archived(&s3, &nat3);
    src3.rotate_after_next(ROTATED_TWO);
    s3.append_file(&p3, &said_line("u2", ROTATED_TWO));
    assert_warns(&tick(&mut b3, &s3), MASK_CHANGED);
    assert_eq!(archived(&s3, &nat3), before, "nothing copied that pass");
    tick(&mut b3, &s3);
    assert_masked(&s3, &nat3, "u2", &[ROTATED_TWO]);
}

fn claim_2m(store: &MemoryStore) -> Option<spawn_core::command::Claimed> {
    store
        .claim("spawn-worker", Duration::from_mins(2))
        .expect("claim succeeds")
}

#[test]
fn lease_recovery_worker_ownership_and_no_recovery_bridge_contracts() {
    let (store, clock) = store_with_clock();
    submit(&store, "crash_recovery", start_cmd("run once"));
    let abandoned = claim_2m(&store).expect("first claim");
    assert_eq!(abandoned.attempt, 1);
    let mut restarted = bridge_named(&store, "spawn-worker");
    restarted.recover().expect("restart recovery succeeds");
    let mut recovery_ms = None;
    for elapsed in 0..=120_000 {
        if let Some(reclaimed) = claim_2m(&store) {
            assert_eq!(
                (reclaimed.command_id, reclaimed.attempt),
                (abandoned.command_id, 2)
            );
            assert!(store.finish(&abandoned, &Outcome::Succeeded).is_err());
            store
                .finish(&reclaimed, &Outcome::Succeeded)
                .expect("finishes once");
            recovery_ms = Some(elapsed);
            break;
        }
        clock.advance(Duration::from_millis(1));
    }
    assert_eq!(recovery_ms, Some(0));

    let s2 = self::store();
    submit(&s2, "crash_recovery", start_cmd("run once"));
    let mut old = bridge_named(&s2, "spawn-worker");
    old.recover().expect("old worker owns its name");
    let abandoned = claim_2m(&s2).expect("first claim");
    let mut replacement = bridge_named(&s2, "spawn-worker");
    let error = replacement.recover().expect_err("must refuse replacement");
    assert!(error.to_string().contains("still owned"), "{error}");
    assert!(claim_2m(&s2).is_none());
    drop(old);
    replacement
        .recover()
        .expect("ownership dies with the old worker");
    let reclaimed = claim_2m(&s2).expect("recovery releases the abandoned lease");
    assert_eq!(reclaimed.attempt, abandoned.attempt + 1);
    assert!(s2.finish(&abandoned, &Outcome::Succeeded).is_err());
    s2.finish(&reclaimed, &Outcome::Succeeded)
        .expect("one current attempt finishes");

    let s3 = self::store();
    submit(&s3, "crash_recovery", start_cmd("run once"));
    let held = claim_2m(&s3).expect("first claim");
    let mut config = BridgeConfig::new("spawn-worker");
    config.lease_recovery = spawn_core::bridge::LeaseRecovery::Skip;
    let mut tick_bridge = bridge_cfg(&s3, config);
    tick_bridge
        .recover()
        .expect("a one-shot tick recovers its view");
    assert!(claim_2m(&s3).is_none());
    s3.finish(&held, &Outcome::Succeeded)
        .expect("live holder's attempt is current");
    let mut resident = bridge_named(&s3, "spawn-worker");
    resident
        .recover()
        .expect("the loop owns the worker beside a live tick");
    drop(tick_bridge);
}

fn drive_until_finished(bridge: &mut Bridge, store: &Arc<MemoryStore>, expected: usize) {
    drive_ticks(bridge, store, |_, s| {
        events(s)
            .into_iter()
            .filter(|e| matches!(e.kind, EventKind::CommandFinished { .. }))
            .count()
            == expected
    })
    .expect("replacement tick succeeds");
}

fn stage_crashed_mounted_start(store: &Arc<MemoryStore>) -> (CommandId, WorkspaceId) {
    let id = submit(store, "crash_recovery", start_cmd("run once"));
    let branch = BranchName::for_agent(&agent());
    store.ensure_branch(&branch, None).expect("create branch");
    let workspace = store.mount(&branch).expect("mount before the crash");
    append_ev(
        store,
        None,
        Source::Bridge,
        Some(&format!("{id}:mounted")),
        EventKind::CommandStepped {
            command_id: id,
            step: CommandStep::Mounted,
            workspace: Some(workspace.clone()),
        },
    );
    assert_eq!(claim_2m(store).expect("first claim").attempt, 1);
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(id)),
        READY,
    );
    (id, workspace)
}

#[test]
fn a_crashed_start_keeps_its_mount_events_and_executes_only_once() {
    let store = store();
    let (_id, workspace) = stage_crashed_mounted_start(&store);
    let before = store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read events");

    let mut restarted = bridge_named(&store, "spawn-worker");
    restarted.recover().expect("recover the crashed worker");
    assert!(
        store.is_mounted(&workspace),
        "an unfinished start keeps its mount"
    );
    drive_until_finished(&mut restarted, &store, 1);

    let after = store
        .read_global(GlobalPosition(0), 1_000)
        .expect("read events");
    assert_eq!(
        &after[..before.len()],
        before.as_slice(),
        "no pre-crash event is lost"
    );
    assert_eq!(
        after
            .iter()
            .filter(|r| matches!(r.event.kind, EventKind::ExecutionStarted { .. }))
            .count(),
        1
    );
    let launches = store.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].workspace, workspace);
    assert_eq!(ws_call_count(&store, |c| c.starts_with("mount ")), 1);

    submit(&store, "stop_after_recovery", CommandAction::Stop {});
    drive_until_finished(&mut restarted, &store, 2);
    assert!(!store.is_mounted(&workspace));
    assert_eq!(ws_call_count(&store, |c| c == "unmount"), 1);
}

#[test]
fn friction_analyst_threshold_and_patrol_wake_cooldown_contract() {
    use spawn_core::grading::friction_analyst::{
        FrictionAnalystConfig, bucket_crosses_threshold, plan_patrol_friction_wakes,
    };
    use spawn_core::grading::{FrictionBucket, FrictionBucketTotal, FrictionSummary};
    use std::collections::BTreeMap;

    let mk = |bucket, incidents, affected_tasks, wasted_secs| FrictionBucketTotal {
        bucket,
        incidents,
        affected_tasks,
        wasted_secs,
    };
    let cfg = FrictionAnalystConfig::default();
    let hf = FrictionBucket::ControllerHostFault {};
    let lc = FrictionBucket::LeaseOrPatchCap {};
    assert!(bucket_crosses_threshold(&mk(hf, 3, 1, 600), &cfg));
    assert!(!bucket_crosses_threshold(&mk(hf, 3, 2, 599), &cfg));
    assert!(!bucket_crosses_threshold(&mk(hf, 5, 3, 0), &cfg));
    assert!(!bucket_crosses_threshold(&mk(hf, 6, 1, 0), &cfg));
    assert!(bucket_crosses_threshold(&mk(hf, 6, 2, 0), &cfg));

    let summary = FrictionSummary {
        incidents: 10,
        affected_tasks: 4,
        judged_affected_tasks: 4,
        wasted_secs: 900,
        judged_tasks: 8,
        top: vec![mk(hf, 4, 2, 900), mk(lc, 6, 2, 0)],
    };
    let now = 200_000;
    let mut last = BTreeMap::new();
    assert_eq!(
        plan_patrol_friction_wakes(&summary, &last, now, &cfg).len(),
        2
    );
    last.insert(hf.as_str().to_string(), now - 3600);
    let after_cool = plan_patrol_friction_wakes(&summary, &last, now, &cfg);
    assert_eq!(after_cool.len(), 1);
    assert_eq!(after_cool[0].bucket, lc);
    last.insert(hf.as_str().to_string(), now - 24 * 3600);
    assert_eq!(
        plan_patrol_friction_wakes(&summary, &last, now, &cfg).len(),
        2
    );
}

#[test]
fn friction_buckets_and_of_gate_event_semantics() {
    use serde_json::json;
    use spawn_core::control::{ControlRecord, replay_task_episodes};
    use spawn_core::grading::{AttemptFailureKind, FrictionBucket};

    assert_eq!(
        FrictionBucket::ALL.map(FrictionBucket::as_str),
        [
            "handoff_schema_reject",
            "lease_or_patch_cap",
            "prompt_safety_trip",
            "controller_host_fault",
            "drift_and_stall",
        ]
    );
    for b in FrictionBucket::ALL {
        assert!(!b.remediation().is_empty(), "{}", b.as_str());
    }
    let lease = Some(AttemptFailureKind::SystemFriction {
        bucket: FrictionBucket::LeaseOrPatchCap {},
    });
    let host = Some(AttemptFailureKind::SystemFriction {
        bucket: FrictionBucket::ControllerHostFault {},
    });
    let qual = Some(AttemptFailureKind::AgentQuality {});
    assert_eq!(
        AttemptFailureKind::of_gate_event("rejected", Some("landing_infra"), None),
        lease
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event(
            "rejected",
            None,
            Some("verify_chain refused task #1: bad sig")
        ),
        lease
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event(
            "rejected",
            None,
            Some("  graft quarantine rejected: policy")
        ),
        lease
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event("rejected", None, Some("unit test failed")),
        qual
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event("stale", None, None),
        lease
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event("conflict", None, None),
        lease
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event("incompatible", None, None),
        lease
    );
    for v in ["aborted", "no_room", "host_fault"] {
        assert_eq!(AttemptFailureKind::of_gate_event(v, None, None), host);
    }
    assert_eq!(
        AttemptFailureKind::of_gate_event("accepted", None, None),
        None
    );

    // Episode replay parity: landing_infra rejected does not increment quality_rejections.
    let stream: Vec<(i64, i64, ControlRecord)> = [
        (
            1,
            json!({"type": "mission.added", "id": 1, "text": "m", "origin": "human"}),
        ),
        (
            2,
            json!({"type": "task.assigned", "id": 10, "mission_id": 1, "kind": "ephemeral", "agent_id": "a", "session_id": "s", "brief": "b"}),
        ),
        (
            3,
            json!({"type": "task.gated", "id": 10, "verdict": "rejected", "refusal_kind": "landing_infra", "revision": 0, "note": "verify_chain refused"}),
        ),
    ]
    .into_iter()
    .map(|(seq, v)| (seq, seq * 1000, serde_json::from_value(v).expect("record")))
    .collect();
    let episodes = replay_task_episodes(&stream);
    let ep = episodes.iter().find(|e| e.task_id == 10).expect("episode");
    assert_eq!(ep.rework, 1);
    assert_eq!(ep.quality_rejections, 0);
}

#[test]
fn replay_preserves_first_delivery_and_excludes_non_quality_refusals() {
    use serde_json::{Value, json};
    use spawn_core::control::{ControlRecord, TaskEpisode, replay_task_episodes};

    let rec = |seq: i64, at_ms: i64, v: Value| {
        (
            seq,
            at_ms,
            serde_json::from_value::<ControlRecord>(v).expect("record"),
        )
    };
    let assign = |seq: i64, id: i64| {
        rec(
            seq,
            1_000,
            json!({"type": "task.assigned", "id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a", "session_id": "s", "brief": "b"}),
        )
    };
    let stream = vec![
        rec(
            1,
            1_000,
            json!({"type": "mission.added", "id": 1, "text": "m", "origin": "human"}),
        ),
        assign(2, 10),
        rec(
            3,
            2_000,
            json!({"type": "task.delivered", "id": 10, "command_id": 1}),
        ),
        rec(
            4,
            3_000,
            json!({"type": "task.reviewed", "id": 10, "accepted": false, "revision": 0, "by": "remote-report-refused", "note": "handoff too large"}),
        ),
        rec(
            5,
            4_000,
            json!({"type": "task.delivered", "id": 10, "command_id": 2}),
        ),
        rec(
            6,
            5_000,
            json!({"type": "task.reviewed", "id": 10, "accepted": false, "revision": 1, "by": "owner", "note": "fix logic"}),
        ),
        rec(
            7,
            6_000,
            json!({"type": "task.reviewed", "id": 10, "accepted": false, "revision": 2, "by": "remote-report-refused", "quality": true, "note": "explicit quality"}),
        ),
        assign(8, 11),
        rec(
            9,
            7_000,
            json!({"type": "task.gated", "id": 11, "verdict": "rejected", "revision": 0, "reason": "base does not build"}),
        ),
        rec(
            10,
            8_000,
            json!({"type": "task.gated", "id": 11, "verdict": "rejected", "revision": 1, "note": "verify_chain refused task #11: untrusted_verifier_digest"}),
        ),
        rec(
            11,
            9_000,
            json!({"type": "task.gated", "id": 11, "verdict": "rejected", "revision": 2, "reason": "verify_chain: untrusted_verifier_digest"}),
        ),
        rec(
            12,
            10_000,
            json!({"type": "task.gated", "id": 11, "verdict": "rejected", "revision": 3, "note": "graft quarantine rejected: policy"}),
        ),
        rec(
            13,
            11_000,
            json!({"type": "task.gated", "id": 11, "verdict": "rejected", "revision": 4, "reason": "cargo test failed"}),
        ),
    ];
    let eps = replay_task_episodes(&stream);
    let ep10 = eps.iter().find(|e| e.task_id == 10).unwrap();
    assert_eq!(ep10.first_delivered_at_ms, Some(2_000));
    assert_eq!(ep10.delivered_at_ms, Some(4_000));
    assert_eq!(ep10.first_delivered_at_ms(), Some(2_000));
    assert_eq!(ep10.rework, 3);
    assert_eq!(ep10.quality_rejections, 2);

    // Checkpoint JSON serialized before first_delivered_at_ms falls back to earliest TaskDelivered stage.
    let mut legacy_json = serde_json::to_value(ep10).unwrap();
    legacy_json
        .as_object_mut()
        .unwrap()
        .remove("first_delivered_at_ms");
    let legacy_ep: TaskEpisode = serde_json::from_value(legacy_json).unwrap();
    assert_eq!(legacy_ep.first_delivered_at_ms, None);
    assert_eq!(legacy_ep.first_delivered_at_ms(), Some(2_000));

    let ep11 = eps.iter().find(|e| e.task_id == 11).unwrap();
    assert_eq!(ep11.rework, 5);
    assert_eq!(ep11.quality_rejections, 1);
}

#[test]
fn verify_chain_module_path_is_not_treated_as_infra() {
    use spawn_core::control::is_gate_infra_refusal;
    assert!(!is_gate_infra_refusal(
        None,
        Some("verify_chain::tests::foo failed"),
        None
    ));
    assert!(is_gate_infra_refusal(
        None,
        Some("\tverify_chain: untrusted_verifier_digest"),
        None
    ));
}

#[test]
fn of_gate_event_with_note_and_of_review_by_semantics() {
    use spawn_core::grading::{AttemptFailureKind, FrictionBucket};

    let lease = Some(AttemptFailureKind::SystemFriction {
        bucket: FrictionBucket::LeaseOrPatchCap {},
    });
    let handoff = Some(AttemptFailureKind::SystemFriction {
        bucket: FrictionBucket::HandoffSchemaReject {},
    });
    let safety = Some(AttemptFailureKind::SystemFriction {
        bucket: FrictionBucket::PromptSafetyTrip {},
    });
    let quality = Some(AttemptFailureKind::AgentQuality {});

    assert_eq!(
        AttemptFailureKind::of_gate_event_with_note(
            "rejected",
            None,
            Some("gate stopped"),
            Some("  \tbase does not build"),
        ),
        lease
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event_with_note(
            "rejected",
            None,
            Some("gate stopped"),
            Some("verify_chain: untrusted_verifier_digest"),
        ),
        lease
    );
    assert_eq!(
        AttemptFailureKind::of_gate_event_with_note(
            "rejected",
            None,
            Some("verify_chain::tests::foo failed"),
            None,
        ),
        quality
    );
    assert_eq!(
        AttemptFailureKind::of_review_by(false, None, None, Some("remote-report-refused")),
        handoff
    );
    assert_eq!(
        AttemptFailureKind::of_review_by(
            false,
            None,
            Some("classifier_trip"),
            Some("remote-report-refused"),
        ),
        safety
    );
    assert_eq!(
        AttemptFailureKind::of_review_by(false, None, None, Some("owner")),
        quality
    );
    assert_eq!(
        AttemptFailureKind::of_review_by(false, Some(true), None, Some("remote-report-refused"),),
        quality
    );
}

#[test]
fn input_and_key_fail_closed_while_the_execution_is_ending() {
    let store = store();
    ready_panes(&store, 1);
    let mut bridge = bridge(&store);
    submit_start(&store, "work");
    tick(&mut bridge, &store);
    let execution = ExecutionId::for_command(CommandId(1));
    store.fail_commits(true);
    store.append_file(
        &format!("{}/.spawn/exit-{execution}", any_workspace().path()),
        "0",
    );
    let report = tick(&mut bridge, &store);
    assert!(ended(&store).is_empty(), "{:?}", report.warnings);

    let submitted = store.submitted_held().len();
    submit(
        &store,
        "ending_input",
        CommandAction::Input {
            text: "late".to_string(),
            tags: Vec::new(),
        },
    );
    let report = tick(&mut bridge, &store);
    let failure = last_command_failure_error(&store).expect("input must fail closed");
    assert!(failure.contains("is ending"), "{failure}");
    assert_eq!(store.submitted_held().len(), submitted);
    assert!(report.commands > 0);

    submit(
        &store,
        "ending_key",
        CommandAction::Key {
            key: NamedKey::Escape,
        },
    );
    let _ = tick(&mut bridge, &store);
    let failure = last_command_failure_error(&store).expect("key must fail closed");
    assert!(failure.contains("is ending"), "{failure}");
    assert!(store.key_chord_batches().is_empty());
}
