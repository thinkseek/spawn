//! Pane text that is not engine UI never decides the screen state.

mod common;

use spawn_core::screen::{ScreenState, is_trust_dialog, read_claude_screen};

const IDLE_FOOTER: &str = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 318 tok/s\nbypass permissions on (shift+tab to cycle)\nultracode\n$";

fn idle_after(transcript: &str) -> String {
    format!("{transcript}\n{IDLE_FOOTER}")
}

#[test]
fn installer_output_is_not_a_permission_dialog() {
    let pane = idle_after(
        "you: install the tools\ntool: Bash (apt-get install jq)\n\
         Do you want to continue? [Y/n] Abort.\n\
         claude: apt wants a confirmation; I stopped there.\nCrunched for 4s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

#[test]
fn a_numbered_yes_in_output_is_not_a_permission_dialog() {
    let pane = idle_after(
        "tool: Read (docs/cleanup.md)\n1. Yes, delete it and continue\n\
         2. No, keep the branch\nclaude: Done.\nCrunched for 2s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

#[test]
fn an_error_line_in_output_is_not_an_engine_error() {
    let pane = idle_after(
        "tool: Bash (./client --once)\nError: connection refused, retrying in 5s\n\
         claude: The server is not up yet.\nCrunched for 7s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

#[test]
fn busy_markers_in_a_catted_file_are_not_a_running_turn() {
    let pane = idle_after(
        "tool: Bash (sed -n 35,45p crates/spawn-core/src/screen.rs)\n\
         const SCREEN_READER_BUSY: [&str; 4] = [\n    \"Running…\",\n    \"Nucleating…\",\n\
         claude: Those are the busy markers.\nCrunched for 3s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

#[test]
fn the_trust_answer_in_redrawn_history_is_not_the_dialog() {
    let redraw = "you: what does the Bridge answer at start?\n\
                  tool: Bash (grep -n TRUST_ANSWER crates/spawn-core/src/screen.rs)\n\
                  220:const TRUST_ANSWER: &str = \"Yes, I trust this folder\";\n\
                  claude: It answers the trust dialog with y and Enter.\n\
                  Crunched for 2s · done 9:20 PM\n";
    assert!(!is_trust_dialog(redraw));
}

#[test]
fn the_activity_region_decides() {
    let busy = "you: build it\ntool: Bash (cargo build)\nPondering…\n\
                deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                bypass permissions on (shift+tab to cycle)\nultracode\n$";
    assert_eq!(read_claude_screen(busy).state, ScreenState::Busy);
    let failed = idle_after("you: build it\nAPI Error: 529 overloaded_error");
    assert_eq!(read_claude_screen(&failed).state, ScreenState::Error);
    let quoted = idle_after(
        "claude: I saw API Error: 529 earlier, and Pondering… in the docs.\n\
         Crunched for 2s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&quoted).state, ScreenState::Ready);
}

#[test]
fn only_the_dialogs_own_footer_is_the_dialog() {
    let footer = "y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\n\
                  Enter to confirm · Esc to cancel";
    assert!(is_trust_dialog(&format!(
        "Quick safety check: Is this a project you created or one you trust?\n{footer}\n\n\n"
    )));
    assert!(!is_trust_dialog(&format!(
        "tool: Bash (cat notes.txt)\n{footer}\nclaude: That is the dialog."
    )));
}

mod claude_2_1_330 {
    use spawn_core::driver::driver;
    use spawn_core::screen::{
        ScreenState, TRUST_KEYS, is_choice_footer, is_trust_dialog, read_claude_screen,
    };

    const TRUST: &str = "[Screen Reader Mode: on via flag]\n\
                         Permission Required: Accessing workspace:\n\
                         /tmp/ws/agent_rsi\n\
                         Quick safety check: Is this a project you created or one you trust?\n\
                         y. Yes, I trust this folder\nn. No, exit\nEnter y/n:\n\
                         Enter to confirm · Esc to cancel\n";

    #[test]
    fn herdrs_launch_echo_cleared_leaves_the_trust_dialog_answered() {
        let echoed = format!("$ exec /bin/sh '/tmp/run/spawn-exec_1.launch.sh'\n{TRUST}");
        assert_eq!(read_claude_screen(&echoed).state, ScreenState::Drafted);
        let cleared = format!("{TRUST}\n\n\n");
        assert!(is_trust_dialog(&cleared));
        assert_eq!(read_claude_screen(&cleared).state, ScreenState::Unknown);
        assert_eq!(
            driver("claude").expect("claude").startup_answer(&cleared),
            Some(&TRUST_KEYS[..])
        );
    }

    #[test]
    fn a_draft_with_a_no_break_space_reads_drafted() {
        let pane = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                    bypass permissions on (shift+tab to cycle)\n$\u{a0} summarize the log";
        let reading = read_claude_screen(pane);
        assert_eq!(reading.state, ScreenState::Drafted);
        assert!(!reading.state.accepts_input());
    }

    #[test]
    fn question_and_tool_footers_are_permissions() {
        let question = "Which branch should I merge into?\n1. main\n2. release\n\
                        3. Type something.\n\
                        Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n";
        let tool = "Edit file\nsrc/lib.rs\nDo you want to make this edit to lib.rs?\n1. Yes\n\
                    2. Yes, allow all edits during this session\n3. No\n\
                    Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\nEsc to cancel\n";
        let claude = driver("claude").expect("claude driver");
        for pane in [question, tool] {
            assert!(is_choice_footer(pane), "{pane}");
            assert_eq!(read_claude_screen(pane).state, ScreenState::Permission);
            assert_eq!(claude.startup_answer(pane), None);
        }
        let quoted = super::idle_after(
            "claude: The dialog said: Select with numbers [1-3]. Then Enter to submit or \
             Escape to cancel:\nCrunched for 2s · done 9:20 PM",
        );
        assert_eq!(read_claude_screen(&quoted).state, ScreenState::Ready);
    }

    #[test]
    fn a_running_turn_under_herdr_is_busy() {
        let pane = "you: run the suite\nBeboppin'… (41s)\n\
                    deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                    bypass permissions on · esc to interrupt\n$ ";
        let reading = read_claude_screen(pane);
        assert_eq!(reading.state, ScreenState::Busy, "{reading:?}");
        assert!(!reading.state.accepts_input());
        let spinner_only = "you: run the suite\nBeboppin'…\n\
                            bypass permissions on (shift+tab to cycle)\n$ ";
        assert_eq!(read_claude_screen(spinner_only).state, ScreenState::Busy);
    }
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
    use spawn_core::port::{Launch, TerminalError, TerminalHost};
    use spawn_core::screen::TRUST_KEYS;

    const DIALOG: &str = "[Screen Reader Mode: on via flag]\n\
Quick safety check: Is this a project you created or one you trust?\n\
y. Yes, I trust this folder\n\
n. No, exit\n\
Enter y/n:\n\
Enter to confirm · Esc to cancel\n";
    const READY: &str = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\nbypass permissions on\n$ ";

    struct Keys {
        inner: Arc<MemoryStore>,
        pressed: Mutex<Vec<String>>,
    }

    impl TerminalHost for Keys {
        fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
            self.inner.start(launch)
        }
        fn stage_text(
            &self,
            t: &TerminalName,
            w: &WorkspaceId,
            text: &str,
        ) -> Result<(), TerminalError> {
            self.inner.stage_text(t, w, text)
        }
        fn submit_staged(&self, t: &TerminalName, w: &WorkspaceId) -> Result<(), TerminalError> {
            self.inner.submit_staged(t, w)
        }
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
        fn is_alive(&self, t: &TerminalName, w: &WorkspaceId) -> Result<bool, TerminalError> {
            self.inner.is_alive(t, w)
        }
        fn capture_tail(
            &self,
            t: &TerminalName,
            w: &WorkspaceId,
            lines: usize,
        ) -> Result<String, TerminalError> {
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
        fn write_new(
            &self,
            w: &WorkspaceId,
            path: &str,
            bytes: &[u8],
        ) -> Result<bool, TerminalError> {
            self.inner.write_new(w, path, bytes)
        }
        fn terminate(&self, t: &TerminalName, w: &WorkspaceId) -> Result<(), TerminalError> {
            self.inner.terminate(t, w)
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
    fn the_dialog_is_answered_once_after_two_equal_reads() {
        let (pressed, started) = start_on(DIALOG);
        assert_eq!(pressed, ["y", "Enter"]);
        assert!(started);
    }

    #[test]
    fn history_quoting_the_dialog_gets_no_keys() {
        let quoted = "tool: Bash (grep -n TRUST screen.rs)\n\
                      220:    \"y. Yes, I trust this folder\",\n\
                      claude: It answers with y and Enter.\n";
        assert!(start_on(quoted).0.is_empty());
        assert!(start_on(&format!("{READY}\n{DIALOG}")).0.is_empty());
    }

    #[test]
    fn a_resume_answers_the_trust_dialog_once_and_becomes_ready() {
        let (pressed, resumed, arguments) = resume_on(DIALOG);
        assert!(arguments.iter().any(|a| a == "--resume"), "{arguments:?}");
        assert_eq!(pressed, TRUST_KEYS);
        assert!(resumed);
    }

    #[test]
    fn a_resume_without_the_trust_dialog_gets_no_keys() {
        let (pressed, resumed, arguments) = resume_on(READY);
        assert!(arguments.iter().any(|a| a == "--resume"), "{arguments:?}");
        assert!(pressed.is_empty(), "{pressed:?}");
        assert!(resumed);
    }
}
