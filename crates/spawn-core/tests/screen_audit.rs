//! Pane text that is not engine UI never decides the screen state.

mod common;

use spawn_core::screen::{ScreenState, is_trust_dialog, read_claude_screen};

const IDLE_FOOTER: &str = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 318 tok/s\nbypass permissions on (shift+tab to cycle)\nultracode\n$";

fn idle_after(transcript: &str) -> String {
    format!("{transcript}\n{IDLE_FOOTER}")
}

#[test]
fn non_ui_pane_text_and_activity_region() {
    for transcript in [
        "you: install the tools\ntool: Bash (apt-get install jq)\n\
         Do you want to continue? [Y/n] Abort.\n\
         claude: apt wants a confirmation; I stopped there.\nCrunched for 4s · done 9:20 PM",
        "tool: Read (docs/cleanup.md)\n1. Yes, delete it and continue\n\
         2. No, keep the branch\nclaude: Done.\nCrunched for 2s · done 9:20 PM",
        "tool: Bash (./client --once)\nError: connection refused, retrying in 5s\n\
         claude: The server is not up yet.\nCrunched for 7s · done 9:20 PM",
        "tool: Bash (sed -n 35,45p crates/spawn-core/src/screen.rs)\n\
         const SCREEN_READER_BUSY: [&str; 4] = [\n    \"Running…\",\n    \"Nucleating…\",\n\
         claude: Those are the busy markers.\nCrunched for 3s · done 9:20 PM",
        "claude: I saw API Error: 529 earlier, and Pondering… in the docs.\n\
         Crunched for 2s · done 9:20 PM",
    ] {
        assert_eq!(
            read_claude_screen(&idle_after(transcript)).state,
            ScreenState::Ready
        );
    }

    let redraw = "you: what does the Bridge answer at start?\n\
                  tool: Bash (grep -n TRUST_ANSWER crates/spawn-core/src/screen.rs)\n\
                  220:const TRUST_ANSWER: &str = \"Yes, I trust this folder\";\n\
                  claude: It answers the trust dialog with y and Enter.\n\
                  Crunched for 2s · done 9:20 PM\n";
    assert!(!is_trust_dialog(redraw));

    let busy = "you: build it\ntool: Bash (cargo build)\nPondering…\n\
                deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                bypass permissions on (shift+tab to cycle)\nultracode\n$";
    assert_eq!(read_claude_screen(busy).state, ScreenState::Busy);
    let failed = idle_after("you: build it\nAPI Error: 529 overloaded_error");
    assert_eq!(read_claude_screen(&failed).state, ScreenState::Error);

    let footer = "y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\n\
                  Enter to confirm · Esc to cancel";
    assert!(is_trust_dialog(&format!(
        "Quick safety check: Is this a project you created or one you trust?\n{footer}\n\n\n"
    )));
    assert!(!is_trust_dialog(&format!(
        "tool: Bash (cat notes.txt)\n{footer}\nclaude: That is the dialog."
    )));
}

#[test]
fn claude_2_1_330_screen_contracts() {
    use spawn_core::driver::driver;
    use spawn_core::screen::{TRUST_KEYS, is_choice_footer};

    const TRUST: &str = "[Screen Reader Mode: on via flag]\n\
                         Permission Required: Accessing workspace:\n\
                         /tmp/ws/agent_rsi\n\
                         Quick safety check: Is this a project you created or one you trust?\n\
                         y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\n\
                         Enter to confirm · Esc to cancel\n";
    let claude = driver("claude").expect("claude driver");

    let echoed = format!("$ exec /bin/sh '/tmp/run/spawn-exec_1.launch.sh'\n{TRUST}");
    assert_eq!(read_claude_screen(&echoed).state, ScreenState::Drafted);
    let cleared = format!("{TRUST}\n\n\n");
    assert!(is_trust_dialog(&cleared));
    assert_eq!(read_claude_screen(&cleared).state, ScreenState::Unknown);
    assert_eq!(claude.startup_answer(&cleared), Some(&TRUST_KEYS[..]));

    let nbsp_draft = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                      bypass permissions on (shift+tab to cycle)\n$\u{a0} summarize the log";
    let reading = read_claude_screen(nbsp_draft);
    assert_eq!(reading.state, ScreenState::Drafted);
    assert!(!reading.state.accepts_input());

    let question = "Which branch should I merge into?\n1. main\n2. release\n\
                    3. Type something.\n\
                    Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n";
    let tool = "Edit file\nsrc/lib.rs\nDo you want to make this edit to lib.rs?\n1. Yes\n\
                2. Yes, allow all edits during this session\n3. No\n\
                Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\nEsc to cancel\n";
    for pane in [question, tool] {
        assert!(is_choice_footer(pane), "{pane}");
        assert_eq!(read_claude_screen(pane).state, ScreenState::Permission);
        assert_eq!(claude.startup_answer(pane), None);
    }
    let quoted = idle_after(
        "claude: The dialog said: Select with numbers [1-3]. Then Enter to submit or \
         Escape to cancel:\nCrunched for 2s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&quoted).state, ScreenState::Ready);

    let running = "you: run the suite\nBeboppin'… (41s)\n\
                   deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                   bypass permissions on · esc to interrupt\n$ ";
    let reading = read_claude_screen(running);
    assert_eq!(reading.state, ScreenState::Busy, "{reading:?}");
    assert!(!reading.state.accepts_input());
    let spinner_only = "you: run the suite\nBeboppin'…\n\
                        bypass permissions on (shift+tab to cycle)\n$ ";
    assert_eq!(read_claude_screen(spinner_only).state, ScreenState::Busy);
}

mod bridge {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::common::{drive_ticks, events, start_action, store_with_clock_at, submit_for, term};
    use spawn_core::bridge::{Bridge, BridgeConfig, transcript_path};
    use spawn_core::command::CommandAction;
    use spawn_core::event::EventKind;
    use spawn_core::id::{CommandId, TerminalName, WorkspaceId};
    use spawn_core::memory::MemoryStore;
    use spawn_core::port::{TerminalError, TerminalHost};
    use spawn_core::screen::TRUST_KEYS;

    const DIALOG: &str = "[Screen Reader Mode: on via flag]\n\
Quick safety check: Is this a project you created or one you trust?\n\
y. Yes, I trust this folder\n\
n. No, exit\n\
Enter y/n:\n\
Enter to confirm · Esc to cancel\n";
    const READY: &str = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\nbypass permissions on\n$ ";
    const NATIVE_NO_FIRST: &str = "\
Claude Code'll be able to read, edit, and execute files here.
Files here can run code and change settings without asking. Security guide
❯ No, exit
  Yes, I trust this folder
enter to confirm · esc to cancel
";
    const NATIVE_YES_FIRST: &str = "\
Claude Code'll be able to read, edit, and execute files here.
Files here can run code and change settings without asking. Security guide
❯ Yes, I trust this folder
  No, exit
enter to confirm · esc to cancel
";
    const AUTO_COMPACT_MODAL: &str = "\
Auto will now compact near 400k tokens instead of 1M. Quality should stay the same for most tasks at lower usage and cost, especially on long sessions. You can change your model's compaction threshold at any time with /autocompact.

❯ Apply (all models)
  Apply (Opus 5.5 only)
  Keep 500k

enter to confirm · esc to close
";

    struct Keys {
        inner: Arc<MemoryStore>,
        pressed: Mutex<Vec<String>>,
    }

    impl TerminalHost for Keys {
        spawn_core::delegate_terminal_host!(
            inner;
            start, stage_text, submit_staged, is_alive, capture_tail, read_from, write_new,
            terminate
        );
        fn send_keys(
            &self,
            t: &TerminalName,
            _w: &WorkspaceId,
            keys: &[&str],
        ) -> Result<(), TerminalError> {
            self.pressed
                .lock()
                .expect("lock")
                .extend(keys.iter().map(|k| (*k).to_string()));
            self.inner.set_pane(t, READY);
            Ok(())
        }
    }

    fn bridge_over(store: &Arc<MemoryStore>) -> (Bridge, Arc<Keys>) {
        let keys = Arc::new(Keys {
            inner: store.clone(),
            pressed: Mutex::new(Vec::new()),
        });
        let mut config = BridgeConfig::new("tester");
        config.ready_attempts = 4;
        config.ready_interval = Duration::ZERO;
        let bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            keys.clone(),
            config,
        );
        (bridge, keys)
    }

    fn submit(store: &MemoryStore, key: &str, action: CommandAction) {
        submit_for(store, "tester", "agent_one", "session_one", key, action);
    }

    fn succeeded(store: &MemoryStore, id: u64) -> bool {
        events(store).iter().any(|e| {
            matches!(e.kind, EventKind::CommandFinished { command_id, succeeded: true, .. } if command_id == CommandId(id))
        })
    }

    fn first_turn(store: &MemoryStore) {
        let native = events(store)
            .into_iter()
            .find_map(|e| match e.kind {
                EventKind::NativeSessionStarted {
                    native_session_id, ..
                } => Some(native_session_id),
                _ => None,
            })
            .expect("a native session");
        let resumed = WorkspaceId::new("2:/workspaces/2").expect("valid workspace");
        store.append_file(
            &transcript_path(&BridgeConfig::new("tester").claude_projects, &resumed, &native),
            "{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"2099-01-01T00:00:00.000Z\",\"message\":{\"content\":\"go\"}}\n",
        );
    }

    fn pressed(keys: &Keys) -> Vec<String> {
        keys.pressed.lock().expect("lock").clone()
    }

    fn settle(store: &Arc<MemoryStore>, bridge: &mut Bridge, id: u64) {
        drive_ticks(bridge, store, |_, s| {
            events(s).iter().any(|e| {
                matches!(e.kind, EventKind::CommandFinished { command_id, .. } if command_id == CommandId(id))
            })
        })
        .expect("tick");
    }

    fn start_on(pane: &str) -> (Vec<String>, bool) {
        let (store, _) = store_with_clock_at(1_000, 0);
        store.set_pane(&term(1), pane);
        let (mut bridge, keys) = bridge_over(&store);
        submit(&store, "key_start", start_action("work", None, None));
        settle(&store, &mut bridge, 1);
        (pressed(&keys), succeeded(&store, 1))
    }

    fn resume_on(pane: &str) -> (Vec<String>, bool, Vec<String>) {
        let (store, _) = store_with_clock_at(1_000, 0);
        store.set_pane(&term(1), READY);
        let (mut bridge, keys) = bridge_over(&store);
        submit(&store, "key_start", start_action("work", None, None));
        settle(&store, &mut bridge, 1);
        assert!(succeeded(&store, 1));
        first_turn(&store);
        submit(&store, "key_stop", CommandAction::Stop {});
        bridge.tick().expect("tick");
        assert!(succeeded(&store, 2));
        assert!(pressed(&keys).is_empty());
        store.set_pane(&term(3), pane);
        submit(
            &store,
            "key_resume",
            CommandAction::Resume {
                prompt: Some("go on".to_string()),
                model: None,
            },
        );
        settle(&store, &mut bridge, 3);
        let launches = store.launches();
        assert_eq!(launches.len(), 2);
        (
            pressed(&keys),
            succeeded(&store, 3),
            launches[1].arguments.clone(),
        )
    }

    #[test]
    fn bridge_trust_dialog_start_and_resume() {
        let (pressed, started) = start_on(DIALOG);
        assert_eq!(pressed, ["y", "Enter"]);
        assert!(started);

        let quoted = "tool: Bash (grep -n TRUST screen.rs)\n\
                      220:    \"y. Yes, I trust this folder\",\n\
                      claude: It answers with y and Enter.\n";
        assert!(start_on(quoted).0.is_empty());
        assert!(start_on(&format!("{READY}\n{DIALOG}")).0.is_empty());

        for (pane, expected) in [(DIALOG, &TRUST_KEYS[..]), (READY, &[][..])] {
            let (pressed, resumed, arguments) = resume_on(pane);
            assert!(arguments.iter().any(|a| a == "--resume"), "{arguments:?}");
            assert_eq!(pressed, expected);
            assert!(resumed);
        }

        let (pressed_no, started_no) = start_on(NATIVE_NO_FIRST);
        assert_eq!(pressed_no, ["Down", "Enter"]);
        assert!(started_no);

        let (pressed_yes, started_yes) = start_on(NATIVE_YES_FIRST);
        assert_eq!(pressed_yes, ["Enter"]);
        assert!(started_yes);

        assert!(
            start_on(&format!("{READY}\n{NATIVE_NO_FIRST}"))
                .0
                .is_empty()
        );

        let (pressed_compact, started_compact) = start_on(AUTO_COMPACT_MODAL);
        assert_eq!(pressed_compact, ["Enter"]);
        assert!(started_compact);
        assert!(
            start_on(&format!("{READY}\n{AUTO_COMPACT_MODAL}"))
                .0
                .is_empty()
        );

        let (pressed_resume, resumed_native, resume_args) = resume_on(NATIVE_NO_FIRST);
        assert!(
            resume_args.iter().any(|a| a == "--resume"),
            "{resume_args:?}"
        );
        assert_eq!(pressed_resume, ["Down", "Enter"]);
        assert!(resumed_native);
    }
}

#[test]
fn tui_titles_and_screen_previews_strip_controls_osc_and_credentials() {
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{
        RawPlainSnapshot, TerminalLiveState, TuiSnapshot, extract_screen_preview,
        sanitize_screen_preview,
    };
    let secret = "sk-ant-0123456789abcdef";
    let preview = extract_screen_preview(&format!(
        "line \x1b]52;c;Y2xpcGJvYXJk\x07 {secret}\nbad\u{009b}31mctl\u{009b}0m\n"
    ))
    .expect("preview");
    assert_eq!(preview.len(), 2);
    assert!(!preview[0].contains("52;c") && !preview[0].contains(secret));
    assert!(preview[0].contains("[redacted]"));
    assert!(!preview[1].contains('\u{009b}') && preview[1].contains("31mctl"));
    let sanitized = sanitize_screen_preview(&[
        format!("{}{}", "x".repeat(110), secret),
        "\x1b]52;c;AAAA\x07 ok".to_string(),
    ])
    .expect("sanitized");
    assert!(
        sanitized
            .iter()
            .all(|l| !l.contains(secret) && !l.contains('\u{009b}') && !l.contains("52;c"))
    );
    let raw_title = format!("\x1b]52;c;Y2xpcA==\x07 {secret}\u{009b}");
    let snap = TuiSnapshot::from_plain_text(RawPlainSnapshot {
        address: "t1",
        cols: 80,
        rows: 24,
        live_state: TerminalLiveState::Live { pid: Some(1) },
        how: "screen",
        complete: true,
        why: None,
        title: Some(&raw_title),
        raw_text: "hello\n",
        agent: Some("claude"),
        agent_status: AgentStatus::Working,
        rule: Some("r"),
        blocker_visible: false,
    });
    let title = snap.title().expect("title");
    assert!(title.contains("[redacted]"));
    assert!(!title.contains(secret) && !title.contains("52;c") && !title.contains('\u{009b}'));
}

#[test]
fn tui_snapshot_hash_covers_mutable_decision_fields() {
    use spawn_core::port::AgentStatus;
    use spawn_core::tui::{RawPlainSnapshot, TerminalLiveState, TuiSnapshot};
    let snap = TuiSnapshot::from_plain_text(RawPlainSnapshot {
        address: "t1",
        cols: 80,
        rows: 24,
        live_state: TerminalLiveState::Live { pid: Some(1) },
        how: "screen",
        complete: true,
        why: None,
        title: Some("Claude"),
        raw_text: "hello\n",
        agent: Some("claude"),
        agent_status: AgentStatus::Working,
        rule: Some("trust_prompt"),
        blocker_visible: true,
    })
    .with_t3_json(Some("{\"messages\":[]}".to_string()));
    let value = serde_json::to_value(&snap).unwrap();
    assert_eq!(
        serde_json::from_value::<TuiSnapshot>(value.clone()).unwrap(),
        snap
    );
    let mutations: [fn(&mut serde_json::Value); 5] = [
        |v| v["rule"] = serde_json::json!("other"),
        |v| v["blocker_visible"] = serde_json::json!(false),
        |v| v["title"] = serde_json::json!("tampered"),
        |v| v["agent_status"] = serde_json::json!("idle"),
        |v| v["t3_json"] = serde_json::json!("{}"),
    ];
    for mutate in mutations {
        let mut tampered = value.clone();
        mutate(&mut tampered);
        assert!(serde_json::from_value::<TuiSnapshot>(tampered).is_err());
    }
}
