//! Pane text that is not engine UI never decides the screen state (audit,
//! GitHub PR #2: H2, H3, M10, M11). Each pane is idle; its transcript holds
//! text that a phrase match anywhere above the prompt took for engine UI.
//!
//! The panes are the screen-reader layout Spawn runs (`--ax-screen-reader`):
//! the transcript (`you:`, `claude:`, `tool:` lines and the tool's output,
//! unprefixed), then the status lines, then the `$` prompt. Every engine
//! runs with `bypassPermissions`, so no real permission dialog is drawn.

use spawn_core::screen::{ScreenState, is_trust_dialog, read_claude_screen};

/// The status lines and prompt of an idle engine (tests/api.rs,
/// SCREEN_READER_DONE, captured from v2.1.316).
const IDLE_FOOTER: &str = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 318 tok/s\nbypass permissions on (shift+tab to cycle)\nultracode\n$";

fn idle_after(transcript: &str) -> String {
    format!("{transcript}\n{IDLE_FOOTER}")
}

/// H2: an installer's question in a tool's output is read as a permission
/// dialog; the Observer then writes a rules-tier BLOCKED and input is refused.
#[test]
fn installer_output_is_not_a_permission_dialog() {
    let pane = idle_after(
        "you: install the tools\n\
         tool: Bash (apt-get install jq)\n\
         Do you want to continue? [Y/n] Abort.\n\
         claude: apt wants a confirmation; I stopped there.\n\
         Crunched for 4s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

/// H2: a numbered list in a tool's output (a catted file) reads as a dialog.
#[test]
fn a_numbered_yes_in_output_is_not_a_permission_dialog() {
    let pane = idle_after(
        "tool: Read (docs/cleanup.md)\n\
         1. Yes, delete it and continue\n\
         2. No, keep the branch\n\
         claude: Done.\n\
         Crunched for 2s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

/// H3: a capitalized `Error:` line in a tool's output reads as an engine
/// error; `type_prompt` then waits for Ready and fails a start or resume.
#[test]
fn an_error_line_in_output_is_not_an_engine_error() {
    let pane = idle_after(
        "tool: Bash (./client --once)\n\
         Error: connection refused, retrying in 5s\n\
         claude: The server is not up yet.\n\
         Crunched for 7s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

/// M10: this repository's own screen.rs, catted by an agent, holds the busy
/// markers; an idle pane then reads Busy and refuses input.
#[test]
fn busy_markers_in_a_catted_file_are_not_a_running_turn() {
    let pane = idle_after(
        "tool: Bash (sed -n 35,45p crates/spawn-core/src/screen.rs)\n\
         const SCREEN_READER_BUSY: [&str; 4] = [\n    \"Running…\",\n    \"Nucleating…\",\n\
         claude: Those are the busy markers.\n\
         Crunched for 3s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&pane).state, ScreenState::Ready);
}

/// M11: a resumed engine redraws its history before it draws the input box.
/// A line of that history holding the trust dialog's answer (this
/// repository's screen.rs holds it) reads as the dialog, and the Bridge
/// sends `y`, `Enter`, which become a prompt once the input box exists.
#[test]
fn the_trust_answer_in_redrawn_history_is_not_the_dialog() {
    let redraw = "you: what does the Bridge answer at start?\n\
                  tool: Bash (grep -n TRUST_ANSWER crates/spawn-core/src/screen.rs)\n\
                  220:const TRUST_ANSWER: &str = \"Yes, I trust this folder\";\n\
                  claude: It answers the trust dialog with y and Enter.\n\
                  Crunched for 2s · done 9:20 PM\n";
    assert!(!is_trust_dialog(redraw));
}

/// The activity region does decide: a spinner word the screen-reader layout
/// draws (not only the captured `Nucleating…`) is a running turn, and an API
/// error right above the status lines is the engine's.
#[test]
fn the_activity_region_decides() {
    let busy = "you: build it\ntool: Bash (cargo build)\nPondering…\n\
                deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                bypass permissions on (shift+tab to cycle)\nultracode\n$";
    assert_eq!(read_claude_screen(busy).state, ScreenState::Busy);
    let failed = idle_after("you: build it\nAPI Error: 529 overloaded_error");
    assert_eq!(read_claude_screen(&failed).state, ScreenState::Error);
    // The same words in the transcript are history.
    let quoted = idle_after(
        "claude: I saw API Error: 529 earlier, and Pondering… in the docs.\n\
         Crunched for 2s · done 9:20 PM",
    );
    assert_eq!(read_claude_screen(&quoted).state, ScreenState::Ready);
}

/// The trust dialog is the pane's last lines, nothing else: a frame that
/// quotes the dialog and goes on is not it.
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

/// Claude Code 2.1.330 (PR H3-screen-fix, R1–R4 of the C2 capture gate),
/// sanitized: paths, models and texts made up, the layout as captured.
mod claude_2_1_330 {
    use spawn_core::driver::driver;
    use spawn_core::screen::{
        ScreenState, TRUST_KEYS, is_choice_footer, is_trust_dialog, read_claude_screen,
    };

    const TRUST: &str = "[Screen Reader Mode: on via flag]\n\
                         Permission Required: Accessing workspace:\n\
                         /tmp/ws/agent_rsi\n\
                         Quick safety check: Is this a project you created or one you trust?\n\
                         y. Yes, I trust this folder\n\
                         n. No, exit\n\
                         Enter y/n:\n\
                         Enter to confirm · Esc to cancel\n";

    /// R1: Herdr's pane shell echoed the line that ran the launch script
    /// above the dialog; read as a drafted prompt, the Bridge took it for
    /// the input box and never answered the dialog. The launch script now
    /// clears it: the pane holds the dialog alone, which reads as nothing
    /// yet and gets the trust keys.
    #[test]
    fn herdrs_launch_echo_cleared_leaves_the_trust_dialog_answered() {
        let echoed = format!("$ exec /bin/sh '/tmp/run/spawn-exec_1.launch.sh'\n{TRUST}");
        assert_eq!(read_claude_screen(&echoed).state, ScreenState::Drafted);
        let cleared = format!("{TRUST}\n\n\n");
        assert!(is_trust_dialog(&cleared));
        assert_eq!(read_claude_screen(&cleared).state, ScreenState::Unknown);
        let claude = driver("claude").expect("claude driver");
        assert_eq!(claude.startup_answer(&cleared), Some(&TRUST_KEYS[..]));
    }

    /// R2: a draft drawn with a no-break space after `$`.
    #[test]
    fn a_draft_with_a_no_break_space_reads_drafted() {
        let pane = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                    bypass permissions on (shift+tab to cycle)\n$\u{a0} summarize the log";
        let reading = read_claude_screen(pane);
        assert_eq!(reading.state, ScreenState::Drafted);
        assert!(!reading.state.accepts_input());
    }

    /// R3: `AskUserQuestion` and a tool-permission dialog draw no `$ 1.`
    /// line; their footer, at the bottom of the pane, is a permission.
    #[test]
    fn question_and_tool_footers_are_permissions() {
        let question = "Which branch should I merge into?\n1. main\n2. release\n\
                        3. Type something.\n\
                        Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n";
        let tool = "Edit file\nsrc/lib.rs\nDo you want to make this edit to lib.rs?\n1. Yes\n\
                    2. Yes, allow all edits during this session\n3. No\n\
                    Select with numbers [1-3]. Then Enter to submit or Escape to cancel:\n\
                    Esc to cancel\n";
        let claude = driver("claude").expect("claude driver");
        for pane in [question, tool] {
            assert!(is_choice_footer(pane), "{pane}");
            assert_eq!(read_claude_screen(pane).state, ScreenState::Permission);
            assert_eq!(claude.startup_answer(pane), None);
        }
        // Quoted by the model, the input box below it: history.
        let quoted = super::idle_after(
            "claude: The dialog said: Select with numbers [1-3]. Then Enter to submit or \
             Escape to cancel:\nCrunched for 2s · done 9:20 PM",
        );
        assert_eq!(read_claude_screen(&quoted).state, ScreenState::Ready);
    }

    /// R4: `Beboppin'…` and the `esc to interrupt` status line right above
    /// the prompt, without tmux's `tmux focus-events off` line: running.
    #[test]
    fn a_running_turn_under_herdr_is_busy() {
        let pane = "you: run the suite\n\
                    Beboppin'… (41s)\n\
                    deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\n\
                    bypass permissions on · esc to interrupt\n\
                    $ ";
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

    use spawn_core::bridge::{Bridge, BridgeConfig};
    use spawn_core::command::{CommandAction, Submission};
    use spawn_core::event::GlobalPosition;
    use spawn_core::event::{ENGINE, EventKind};
    use spawn_core::id::{
        AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
        WorkspaceId,
    };
    use spawn_core::memory::MemoryStore;
    use spawn_core::port::{CommandQueue, EventLog, Launch, TerminalError, TerminalHost};
    use spawn_core::screen::TRUST_KEYS;
    use spawn_core::time::{ManualClock, Timestamp};

    const DIALOG: &str = "[Screen Reader Mode: on via flag]
Quick safety check: Is this a project you created or one you trust?
y. Yes, I trust this folder
n. No, exit
Enter y/n:
Enter to confirm · Esc to cancel
";

    /// The idle input box the engine draws once it runs.
    const READY: &str = "deepseek-ai/DeepSeek-V4.1-Flash · 余量未知\nbypass permissions on\n$ ";

    /// The memory terminal, keeping the keys pressed; once a key is pressed
    /// the engine draws its input box, as Claude Code does after the dialog.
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
            _workspace: &WorkspaceId,
            keys: &[&str],
        ) -> Result<(), TerminalError> {
            let mut pressed = self.pressed.lock().expect("lock");
            pressed.extend(keys.iter().map(|key| (*key).to_string()));
            self.inner.set_pane(terminal, READY);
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

    fn terminal_of(command: u64) -> TerminalName {
        TerminalName::for_execution(&ExecutionId::for_command(CommandId(command)))
    }

    fn store() -> Arc<MemoryStore> {
        let clock: Arc<ManualClock> = Arc::new(ManualClock::new(Timestamp(1_000)));
        Arc::new(MemoryStore::new("shop", clock))
    }

    /// A Bridge over `store` whose terminal keeps the keys pressed, with a
    /// short wait for a ready prompt.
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
        store
            .submit(
                &Principal::new("tester").expect("valid principal"),
                &Submission {
                    agent_id: AgentId::new("agent_one").expect("valid agent"),
                    session_id: SessionId::new("session_one").expect("valid session"),
                    idempotency_key: IdempotencyKey::new(key).expect("valid key"),
                    action,
                },
            )
            .expect("submit succeeds");
    }

    fn start() -> CommandAction {
        CommandAction::Start {
            engine: ENGINE.to_string(),
            prompt: "work".to_string(),
            parent_session_id: None,
            from: None,
            model: None,
            charter: None,
            model_label: None,
        }
    }

    /// Whether the command `id` finished and succeeded.
    fn succeeded(store: &MemoryStore, id: u64) -> bool {
        store
            .read_global(GlobalPosition(0), 100)
            .expect("read")
            .iter()
            .any(|record| {
                matches!(
                    record.event.kind,
                    EventKind::CommandFinished {
                        command_id,
                        succeeded: true,
                        ..
                    } if command_id == CommandId(id)
                )
            })
    }

    /// The engine's first turn, in the transcript the resume reads: the
    /// memory host mounts every workspace under a path of its own (a real
    /// host keeps the agent's), and the resume's is its second.
    fn first_turn(store: &MemoryStore) {
        let native = store
            .read_global(GlobalPosition(0), 500)
            .expect("read")
            .into_iter()
            .find_map(|record| match record.event.kind {
                EventKind::NativeSessionStarted {
                    native_session_id, ..
                } => Some(native_session_id),
                _ => None,
            })
            .expect("a native session");
        let resumed = WorkspaceId::new("2:/workspaces/2").expect("valid workspace");
        store.append_file(
            &spawn_core::bridge::transcript_path(
                &BridgeConfig::new("tester").claude_projects,
                &resumed,
                &native,
            ),
            "{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"2099-01-01T00:00:00.000Z\",\"message\":{\"content\":\"go\"}}\n",
        );
    }

    fn pressed(keys: &Keys) -> Vec<String> {
        keys.pressed.lock().expect("lock").clone()
    }

    fn settle(store: &Arc<MemoryStore>, bridge: &mut Bridge, id: u64) {
        for attempt in 0..1_024 {
            bridge.tick().expect("tick");
            if store
                .read_global(GlobalPosition(0), 500)
                .expect("read")
                .iter()
                .any(|record| {
                    matches!(
                        record.event.kind,
                        EventKind::CommandFinished { command_id, .. }
                            if command_id == CommandId(id)
                    )
                })
            {
                return;
            }
            store.expire_leases();
            if attempt < 4 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        panic!("command {id} did not finish");
    }

    /// Start a session whose first pane is `pane`, with a short wait for a
    /// ready prompt: the keys pressed, and whether the start succeeded.
    fn start_on(pane: &str) -> (Vec<String>, bool) {
        let store = store();
        store.set_pane(&terminal_of(1), pane);
        let (mut bridge, keys) = bridge_over(&store);
        submit(&store, "key_start", start());
        settle(&store, &mut bridge, 1);
        (pressed(&keys), succeeded(&store, 1))
    }

    /// Start a session on a ready pane, write its first turn, and stop it,
    /// then resume it in a
    /// terminal whose first pane is `pane`: the keys pressed by the resume,
    /// whether it succeeded, and the arguments the engine was resumed with.
    /// The engine's own config can lose a workspace's trust while the
    /// session's transcript survives (a host move, a rewritten
    /// `~/.claude.json`), so a resume can meet the dialog too.
    fn resume_on(pane: &str) -> (Vec<String>, bool, Vec<String>) {
        let store = store();
        store.set_pane(&terminal_of(1), READY);
        let (mut bridge, keys) = bridge_over(&store);
        submit(&store, "key_start", start());
        settle(&store, &mut bridge, 1);
        assert!(succeeded(&store, 1), "the start succeeded");
        first_turn(&store);
        submit(&store, "key_stop", CommandAction::Stop {});
        bridge.tick().expect("tick");
        assert!(succeeded(&store, 2), "the stop succeeded");
        assert!(pressed(&keys).is_empty(), "{:?}", pressed(&keys));
        store.set_pane(&terminal_of(3), pane);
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
        assert_eq!(launches.len(), 2, "one start, one resume");
        let arguments = launches[1].arguments.clone();
        (pressed(&keys), succeeded(&store, 3), arguments)
    }

    #[test]
    fn the_dialog_is_answered_once_after_two_equal_reads() {
        let (pressed, started) = start_on(DIALOG);
        assert_eq!(pressed, ["y", "Enter"]);
        assert!(started, "the prompt was typed once the input box came");
    }

    /// M11: history that quotes the dialog, redrawn before the input box,
    /// gets no keys.
    #[test]
    fn history_quoting_the_dialog_gets_no_keys() {
        let quoted = "tool: Bash (grep -n TRUST screen.rs)\n\
                      220:    \"y. Yes, I trust this folder\",\n\
                      claude: It answers with y and Enter.\n";
        let (pressed, _) = start_on(quoted);
        assert!(pressed.is_empty(), "{pressed:?}");
        let (pressed, _) = start_on(&format!("{READY}\n{DIALOG}"));
        assert!(
            pressed.is_empty(),
            "a prompt above is not the dialog: {pressed:?}"
        );
    }

    /// The engine forgot the workspace (task 129 after the host move):
    /// the resume answers the dialog once, and its prompt is typed.
    #[test]
    fn a_resume_answers_the_trust_dialog_once_and_becomes_ready() {
        let (pressed, resumed, arguments) = resume_on(DIALOG);
        assert!(
            arguments.iter().any(|argument| argument == "--resume"),
            "{arguments:?}"
        );
        assert_eq!(pressed, TRUST_KEYS);
        assert!(resumed, "the prompt was typed once the input box came");
    }

    /// A resume whose engine still trusts the workspace gets no keys.
    #[test]
    fn a_resume_without_the_trust_dialog_gets_no_keys() {
        let (pressed, resumed, arguments) = resume_on(READY);
        assert!(
            arguments.iter().any(|argument| argument == "--resume"),
            "{arguments:?}"
        );
        assert!(pressed.is_empty(), "{pressed:?}");
        assert!(resumed);
    }
}
