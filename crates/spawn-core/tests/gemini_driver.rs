//! Offline conformance tests for [`GeminiDriver`] (#383).

use serde_json::json;
use spawn_core::driver::{
    AGY_DIALOG_RULES, AgentDriver, CLAUDE_DIALOG_RULES, CODEX_DIALOG_RULES, DIALOG_RULES, Dialog,
    DriverTraits, EngineHome, EngineLaunch, GEMINI_DIALOG_RULES, GEMINI_ENV_ALLOWLIST,
    GEMINI_HARD_BLOCK_RULES, GEMINI_HOME, GEMINI_ID, GEMINI_SPEC, GEMINI_TESTED, GEMINI_TITLE,
    GeminiDriver, Guard, LineCursor, NativeSession, NativeSessionHook, SessionBinding, TurnSource,
    driver, drivers, excerpt_for, gemini_arguments, gemini_line, hard_block_for, mask_gemini_pane,
    parse_cli_version, read_gemini_screen, table_answer, version_matches_tested,
};
use spawn_core::driver_gemini::{
    filter_gemini_env, is_gemini_trust_dialog, is_safe_gemini_model, is_safe_gemini_session_id,
};
use spawn_core::event::{EventKind, ModelProfile};
use spawn_core::id::{CommandId, ExecutionId, WorkspaceId};
use spawn_core::message::marked;
use spawn_core::screen::ScreenState;

fn gemini_home() -> EngineHome {
    EngineHome {
        program: "/home/u/.local/bin/gemini".to_string(),
        sessions: "/home/u/.gemini/".to_string(),
        model: Some("gemini-2.5-pro".to_string()),
        data_dir: None,
        isolate_brain: false,
    }
}

fn ws() -> WorkspaceId {
    WorkspaceId::new("4:/workspaces/agent_gemini").expect("workspace")
}

#[test]
fn registry_registers_gemini_as_fourth_driver_with_reported_sandbox_traits() {
    assert_eq!(drivers().len(), 4);
    assert_eq!(drivers()[0].id(), "claude");
    assert_eq!(drivers()[1].id(), "agy");
    assert_eq!(drivers()[2].id(), "codex");
    assert_eq!(drivers()[3].id(), GEMINI_ID);

    let registered = driver("gemini").expect("gemini registered");
    assert_eq!(registered.id(), "gemini");
    assert_eq!(registered.title(), GEMINI_TITLE);
    assert_eq!(registered.spec().id, GEMINI_SPEC.id);
    assert_eq!(
        registered.traits(),
        DriverTraits {
            session: SessionBinding::Reported,
            turns: TurnSource::Transcript,
            guard: Guard::Sandbox,
        }
    );
    assert_eq!(GEMINI_HOME, ".gemini");
    assert!(driver("GEMINI").is_none());
    let execution = ExecutionId::for_command(CommandId(19));
    assert_eq!(registered.new_session_id(&execution), None);
    assert!(matches!(
        registered.session_binding(),
        NativeSessionHook::Reported { .. }
    ));
}

#[test]
fn launch_builds_safe_arguments_and_filters_secrets_fail_closed() {
    let home = gemini_home();
    let fresh = GeminiDriver.launch(
        &home,
        &EngineLaunch {
            session: NativeSession::New("ignored_for_reported"),
            relay: None,
            profile: ModelProfile::Default,
            config_dir: None,
            cwd: Some("/workspaces/agent_gemini"),
            model: Some("gemini-2.5-flash"),
        },
    );
    assert_eq!(fresh.program, "/home/u/.local/bin/gemini");
    assert_eq!(
        fresh.arguments,
        vec![
            "--model",
            "gemini-2.5-flash",
            "--include-directories",
            "/workspaces/agent_gemini",
            "--approval-mode",
            "yolo",
        ]
    );
    assert_eq!(
        fresh.environment,
        vec![("GEMINI_CLI_HOME".to_string(), "/home/u/.gemini".to_string())]
    );
    assert!(fresh.settings.is_empty());

    let resumed = GeminiDriver.launch(
        &home,
        &EngineLaunch {
            session: NativeSession::Resume("gem-sess-9988aabb"),
            relay: None,
            profile: ModelProfile::Default,
            config_dir: None,
            cwd: Some("/workspaces/agent_gemini"),
            model: None,
        },
    );
    assert_eq!(
        resumed.arguments,
        vec![
            "--model",
            "gemini-2.5-pro",
            "--include-directories",
            "/workspaces/agent_gemini",
            "--approval-mode",
            "yolo",
            "--resume",
            "gem-sess-9988aabb",
        ]
    );

    // Unsafe flag injections are stripped fail-closed.
    assert_eq!(
        gemini_arguments(Some("--evil"), Some("/tmp/ws"), Some("--danger-id")),
        vec![
            "--include-directories",
            "/tmp/ws",
            "--approval-mode",
            "yolo",
        ]
    );
    for bad_cwd in ["--evil", "-C", " -c ", "/bad\ncwd"] {
        assert_eq!(
            gemini_arguments(Some("gemini-2.5-pro"), Some(bad_cwd), None),
            vec!["--model", "gemini-2.5-pro", "--approval-mode", "yolo"],
            "{bad_cwd:?}"
        );
    }
    assert!(!is_safe_gemini_model("-bad"));
    assert!(!is_safe_gemini_model("bad model"));
    assert!(is_safe_gemini_model("gemini-2.5-pro"));
    assert!(!is_safe_gemini_session_id("../escape"));
    assert!(!is_safe_gemini_session_id("-flag"));
    assert!(is_safe_gemini_session_id("gem-sess-9988"));
}

#[test]
fn env_allowlist_strips_secrets_and_control_chars() {
    for banned in [
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
    ] {
        assert!(!GEMINI_ENV_ALLOWLIST.contains(&banned), "{banned}");
    }
    let filtered = filter_gemini_env(&[
        ("GEMINI_API_KEY", "AIzaSySecretKey123456789012"),
        ("GOOGLE_API_KEY", "AIzaSyAnotherSecret12345678"),
        ("AWS_SECRET_ACCESS_KEY", "topsecret"),
        ("CLAUDE_CONFIG_DIR", "/home/u/.claude"),
        ("GEMINI_CLI_HOME", " /home/u/.gemini "),
        ("TERM", "xterm-256color"),
        ("HOME", "/bad\nline"),
        ("NO_COLOR", ""),
    ]);
    assert_eq!(
        filtered,
        vec![
            ("GEMINI_CLI_HOME".to_string(), "/home/u/.gemini".to_string()),
            ("TERM".to_string(), "xterm-256color".to_string()),
        ]
    );
}

#[test]
fn transcript_path_scan_dir_and_reported_session_validation() {
    let home = gemini_home();
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    assert_eq!(
        gemini.session_scan_dir(&home).as_deref(),
        Some("/home/u/.gemini/sessions")
    );
    assert_eq!(
        gemini.transcript_path(&home, &ws(), "gem-session-01"),
        "/home/u/.gemini/sessions/gem-session-01.jsonl"
    );

    let escaped = gemini.transcript_path(&home, &ws(), "../etc/passwd");
    assert!(!escaped.contains(".."), "{escaped}");

    assert_eq!(
        gemini.reported_session(
            r#"{"type":"init","session_id":"gem-session-01","model":"gemini-2.5-pro"}"#
        ),
        Some("gem-session-01".to_string())
    );
    assert_eq!(
        gemini.reported_session("Session ID: gem-session-42\n"),
        Some("gem-session-42".to_string())
    );
    assert_eq!(
        gemini.reported_session(r#"{"type":"init","session_id":"--inject"}"#),
        None
    );
}

#[test]
fn gemini_line_parses_init_messages_tools_usage_and_errors() {
    let mut cursor = LineCursor::default();

    let init = gemini_line(
        r#"{"type":"init","timestamp":"2026-12-01T10:00:00Z","session_id":"s1","cli_version":"0.29.3"}"#,
        &mut cursor,
    );
    assert_eq!(init.version.as_deref(), Some("0.29.3"));
    assert!(init.events.is_empty());

    let msg_text = marked("Audit Cargo.toml", CommandId(42), true);
    let user = gemini_line(
        &json!({
            "type": "message",
            "role": "user",
            "content": msg_text,
        })
        .to_string(),
        &mut cursor,
    );
    assert_eq!(user.events.len(), 2);
    assert_eq!(user.events[0].kind, EventKind::MessageReceived);
    assert_eq!(
        user.events[1].kind,
        EventKind::MessageTaken {
            command_id: CommandId(42),
        }
    );

    let tool_start = gemini_line(
        r#"{"type":"tool_use","tool_name":"run_shell_command","tool_id":"call_1","parameters":{"command":"cargo test"}}"#,
        &mut cursor,
    );
    assert_eq!(tool_start.events.len(), 1);
    assert_eq!(
        tool_start.events[0].source_event_id.as_deref(),
        Some("call_1:started")
    );
    assert!(matches!(
        &tool_start.events[0].kind,
        EventKind::ToolStarted {
            tool_name,
            tool_use_id,
            ..
        } if tool_name == "Bash" && tool_use_id == "call_1"
    ));

    let tool_done = gemini_line(
        r#"{"type":"tool_result","tool_id":"call_1","status":"success","duration_ms":84}"#,
        &mut cursor,
    );
    assert_eq!(tool_done.events.len(), 1);
    assert_eq!(
        tool_done.events[0].source_event_id.as_deref(),
        Some("call_1:ended")
    );
    assert!(matches!(
        &tool_done.events[0].kind,
        EventKind::ToolCompleted {
            tool_use_id,
            duration_ms: Some(84),
        } if tool_use_id == "call_1"
    ));

    let tool_err = gemini_line(
        r#"{"type":"tool_result","tool_id":"call_2","status":"error","error":{"message":"Authorization: Bearer secret-xyz failed"}}"#,
        &mut cursor,
    );
    match &tool_err.events[0].kind {
        EventKind::ToolFailed { tool_use_id, error } => {
            assert_eq!(tool_use_id, "call_2");
            assert!(!error.contains("secret-xyz"), "{error}");
        }
        other => panic!("expected ToolFailed, got {other:?}"),
    }

    let result = gemini_line(
        r#"{"type":"result","timestamp":"2026-12-01T10:00:05Z","model":"gemini-2.5-pro","status":"success","stats":{"input_tokens":1200,"output_tokens":340,"cached":600}}"#,
        &mut cursor,
    );
    assert_eq!(result.events.len(), 2);
    assert!(matches!(
        &result.events[0].kind,
        EventKind::ModelUsage {
            model,
            input_tokens: 1200,
            output_tokens: 340,
            cache_read_tokens: 600,
            ..
        } if model == "gemini-2.5-pro"
    ));
    assert_eq!(
        result.events[1].kind,
        EventKind::TurnStopped {
            input_tokens: Some(1200),
            output_tokens: Some(340),
        }
    );

    let turn_err = gemini_line(
        r#"{"type":"error","severity":"error","message":"RESOURCE_EXHAUSTED quota exceeded"}"#,
        &mut cursor,
    );
    assert!(matches!(
        &turn_err.events[0].kind,
        EventKind::TurnFailed { error, .. } if error.contains("RESOURCE_EXHAUSTED")
    ));
}

#[test]
fn screen_reading_pane_masking_hard_blocks_and_rules_contract() {
    let ready_empty = "\
Finished checking workspace.
> 
gemini-2.5-pro | yolo mode | ? for shortcuts
";
    assert_eq!(read_gemini_screen(ready_empty).state, ScreenState::Ready);

    let ready_placeholder = "\
> Type your message or @path/to/file
gemini-2.5-pro | ? for shortcuts
";
    assert_eq!(
        read_gemini_screen(ready_placeholder).state,
        ScreenState::Ready
    );

    let drafted = "\
> refactor parser next
gemini-2.5-pro | ? for shortcuts
";
    assert_eq!(read_gemini_screen(drafted).state, ScreenState::Drafted);

    let busy = "\
⠋ Thinking... (esc to cancel)
> 
";
    assert_eq!(read_gemini_screen(busy).state, ScreenState::Busy);

    let err = "\
Error: 429 Too Many Requests
> 
gemini-2.5-pro | ? for shortcuts
";
    assert_eq!(read_gemini_screen(err).state, ScreenState::Error);

    let permission = "\
Allow execution of: cargo test
  1. Allow once
  2. Allow always
  3. No
";
    assert_eq!(
        read_gemini_screen(permission).state,
        ScreenState::Permission
    );

    let trust = "\
Do you trust this folder?
/workspaces/agent_gemini
  1. Trust folder
  2. Skip
";
    assert!(is_gemini_trust_dialog(trust));
    assert_eq!(read_gemini_screen(trust).state, ScreenState::Unknown);
    assert_eq!(driver(GEMINI_ID).unwrap().startup_answer(trust), None);
    assert_eq!(read_gemini_screen("").state, ScreenState::Unknown);
}

#[test]
fn mask_hard_blocks_refusals_and_version_contract() {
    let sensitive = "\
Signed in as developer@gmail.com
GEMINI_API_KEY=should-be-masked
key=AIzaSyDummyKeyValue1234567890abcdef
safe output line
";
    let masked = mask_gemini_pane(sensitive);
    assert!(!masked.contains("developer@gmail.com"), "{masked}");
    assert!(!masked.contains("should-be-masked"), "{masked}");
    assert!(!masked.contains("AIzaSyDummyKeyValue"), "{masked}");
    assert!(masked.contains("safe output line"), "{masked}");
    assert_eq!(excerpt_for(Some("gemini"), sensitive), masked);

    let gemini = driver(GEMINI_ID).expect("gemini registered");
    assert!(!GEMINI_DIALOG_RULES.is_empty());
    assert!(!GEMINI_HARD_BLOCK_RULES.is_empty());
    let dialog = Dialog {
        rule: Some("trust_folder"),
        kind: "trust",
        cursor: None,
        choices: &["Trust folder".to_string()],
        body: &["/workspaces/agent_gemini".to_string()],
    };
    assert_eq!(
        gemini.dialog_answer(&dialog, &ws()),
        table_answer("gemini", &dialog, &ws())
    );
    assert_eq!(
        hard_block_for(Some("gemini"), "Error: Please sign in to continue", &[]),
        Some("login required")
    );
    assert_eq!(
        hard_block_for(Some("gemini"), "RESOURCE_EXHAUSTED quota exceeded", &[]),
        Some("quota reached")
    );
    assert!(
        gemini
            .start_refusal("Error: Missing GEMINI_API_KEY in env\n")
            .expect("refusal")
            .contains("gemini refused to start")
    );
    assert_eq!(gemini.start_refusal("Ready."), None);

    assert_eq!(
        GeminiDriver::version("gemini-cli v0.29.1\n").as_deref(),
        Some("0.29.1")
    );
    assert_eq!(parse_cli_version("0.29.4\n").as_deref(), Some("0.29.4"));
    assert!(GeminiDriver::version_tested("0.29.1"));
    assert!(version_matches_tested("0.29.4", &GEMINI_TESTED));
    assert!(!GeminiDriver::version_tested("0.28.0"));

    // Master DIALOG_RULES stays a strict superset across all 4 engines.
    for row in CLAUDE_DIALOG_RULES
        .iter()
        .chain(AGY_DIALOG_RULES)
        .chain(CODEX_DIALOG_RULES)
        .chain(GEMINI_DIALOG_RULES)
    {
        assert!(
            DIALOG_RULES.contains(row),
            "missing row in DIALOG_RULES: {row:?}"
        );
    }
}
