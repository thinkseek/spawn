//! Offline conformance tests for [`GeminiDriver`].

use serde_json::{Value, json};
use spawn_core::command::CommandAction;
use spawn_core::driver::{
    AgentDriver, Answer, Dialog, DriverTraits, EngineHome, EngineLaunch, Guard, LineCursor,
    NativeSession, NativeSessionHook, SessionBinding, TurnSource, driver, drivers, excerpt_for,
    hard_block_for, table_answer,
};
use spawn_core::driver_gemini::{
    GEMINI_DIALOG_RULES, GEMINI_ENV_ALLOWLIST, GEMINI_HARD_BLOCK_RULES, GEMINI_HOME, GEMINI_ID,
    GEMINI_SPEC, GEMINI_TESTED, GEMINI_TITLE, GeminiDriver, filter_gemini_env, gemini_arguments,
    gemini_line, is_gemini_chat_filename, is_gemini_trust_dialog, is_safe_gemini_model,
    is_safe_gemini_session_id, read_gemini_screen,
};
use spawn_core::event::{EventKind, ModelProfile};
use spawn_core::id::{CommandId, ExecutionId, WorkspaceId};
use spawn_core::screen::ScreenState;

const UUID: &str = "a1b2c3d4-e5f6-4789-abcd-ef1234567890";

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
    WorkspaceId::new("3:/workspaces/agent_gemini").expect("workspace")
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

fn launch<'a>(
    session: NativeSession<'a>,
    model: Option<&'a str>,
    cwd: Option<&'a str>,
) -> EngineLaunch<'a> {
    EngineLaunch {
        session,
        relay: None,
        profile: ModelProfile::Default,
        config_dir: None,
        cwd,
        model,
    }
}

fn feed(v: &Value, cursor: &mut LineCursor) -> spawn_core::driver::LineFacts {
    gemini_line(&v.to_string(), cursor)
}

#[test]
fn registry_registers_gemini_as_fourth_driver_with_sandbox_traits() {
    assert_eq!(drivers().len(), 4);
    assert_eq!(drivers()[3].id(), GEMINI_ID);
    let reg = driver(GEMINI_ID).expect("gemini registered");
    assert_eq!(reg.id(), "gemini");
    assert_eq!(reg.title(), GEMINI_TITLE);
    assert_eq!(GEMINI_TITLE, "Gemini CLI");
    assert_eq!(
        reg.traits(),
        DriverTraits {
            session: SessionBinding::Reported,
            turns: TurnSource::Transcript,
            guard: Guard::Sandbox,
        }
    );
    assert_eq!(GEMINI_HOME, ".gemini");
    assert_eq!(reg.spec().id, GEMINI_SPEC.id);
    assert!(driver("GEMINI").is_none() && driver("Gemini").is_none());
    assert_eq!(driver("gemini").map(AgentDriver::id), Some("gemini"));
    assert_eq!(
        reg.new_session_id(&ExecutionId::for_command(CommandId(99))),
        None
    );
    assert!(matches!(
        reg.session_binding(),
        NativeSessionHook::Reported { .. }
    ));
    assert_eq!(reg.reported_session("{}"), None);
}

const YOLO: &[&str] = &["--approval-mode", "yolo", "--skip-trust"];

fn with_yolo<'a>(prefix: &[&'a str]) -> Vec<&'a str> {
    [prefix, YOLO].concat()
}

#[test]
fn launch_builds_fresh_and_resume_args_with_unattended_flags() {
    let home = gemini_home();
    let fresh = GeminiDriver.launch(
        &home,
        &launch(
            NativeSession::New("ignored"),
            Some("gemini-2.5-flash"),
            Some("/workspaces/agent_gemini"),
        ),
    );
    assert_eq!(fresh.program, "/home/u/.local/bin/gemini");
    assert_eq!(fresh.arguments, with_yolo(&["--model", "gemini-2.5-flash"]));
    assert_eq!(
        fresh.environment,
        vec![("HOME".to_string(), "/home/u".to_string())]
    );
    assert!(fresh.settings.is_empty());

    let resumed = GeminiDriver.launch(
        &home,
        &launch(
            NativeSession::Resume(UUID),
            None,
            Some("/workspaces/agent_gemini"),
        ),
    );
    assert_eq!(
        resumed.arguments,
        with_yolo(&["--resume", UUID, "--model", "gemini-2.5-pro"])
    );
    assert_eq!(
        resumed.environment,
        vec![("HOME".to_string(), "/home/u".to_string())]
    );

    let custom = EngineHome {
        program: "gemini".to_string(),
        sessions: "/srv/gemini".to_string(),
        model: None,
        data_dir: None,
        isolate_brain: false,
    };
    let plan = GeminiDriver.launch(&custom, &launch(NativeSession::Unnamed, None, None));
    assert!(plan.environment.is_empty());
    assert_eq!(plan.arguments, YOLO);
}

#[test]
fn gemini_arguments_drop_unsafe_model_and_resume_tokens() {
    assert_eq!(
        gemini_arguments(Some("--evil-model"), Some("--danger-id")),
        YOLO
    );
    assert_eq!(
        gemini_arguments(Some("gemini-2.5-pro"), Some("../bad")),
        with_yolo(&["--model", "gemini-2.5-pro"])
    );
    assert_eq!(
        gemini_arguments(Some("gemini-2.5-pro"), Some(UUID)),
        with_yolo(&["--resume", UUID, "--model", "gemini-2.5-pro"])
    );

    for bad in ["-o", "bad model", ""] {
        assert!(!is_safe_gemini_model(bad), "{bad:?}");
    }
    for good in ["gemini-2.5-pro", "gemini-3-flash-preview"] {
        assert!(is_safe_gemini_model(good), "{good:?}");
    }
    for bad in [
        "",
        "../x",
        "a/b",
        "-flag",
        ".hidden",
        "a b",
        &"x".repeat(129),
    ] {
        assert!(!is_safe_gemini_session_id(bad), "{bad:?}");
    }
    for good in [UUID, "session_123", "ABC-DEF_012"] {
        assert!(is_safe_gemini_session_id(good), "{good:?}");
    }
}

#[test]
fn env_allowlist_strips_secrets_control_chars_and_dedupes() {
    for blocked in [
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
    ] {
        assert!(!GEMINI_ENV_ALLOWLIST.contains(&blocked));
    }
    for allowed in ["HOME", "TERM"] {
        assert!(GEMINI_ENV_ALLOWLIST.contains(&allowed));
    }
    let filtered = filter_gemini_env(&[
        ("GEMINI_API_KEY", "AIzaSy-secret-key-value"),
        ("GOOGLE_API_KEY", "AIzaSy-another-secret"),
        ("AWS_SECRET_ACCESS_KEY", "topsecret"),
        ("HOME", " /home/u "),
        ("TERM", "xterm-256color"),
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/home/other"),
        ("NO_COLOR", ""),
        ("LANG", "bad\nlang"),
        ("TMPDIR", "/tmp\revil"),
    ]);
    assert_eq!(
        filtered,
        vec![
            ("HOME".to_string(), "/home/other".to_string()),
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ]
    );
}

#[test]
fn transcript_paths_scan_dir_and_chat_filename_recognition() {
    let home = gemini_home();
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    assert_eq!(
        gemini.session_scan_dir(&home).as_deref(),
        Some("/home/u/.gemini/tmp")
    );
    assert_eq!(
        gemini.transcript_path(&home, &ws(), UUID),
        format!("/home/u/.gemini/tmp/chats/{UUID}.jsonl")
    );
    let escaped = gemini.transcript_path(&home, &ws(), "../etc/passwd");
    assert!(
        !escaped.contains("..") && escaped.starts_with("/home/u/.gemini/tmp/chats/"),
        "{escaped}"
    );

    for (name, id, ok) in [
        (format!("{UUID}.jsonl"), UUID, true),
        (
            "session-2026-12-06T10-00-a1b2c3d4.jsonl".to_string(),
            UUID,
            true,
        ),
        (
            "session-2026-12-06T10-00-1-a1b2c3d4.jsonl".to_string(),
            UUID,
            true,
        ),
        (
            "session-2026-12-06T10-00-b1b2c3d4.jsonl".to_string(),
            UUID,
            false,
        ),
        (
            "session-2026-12-06T10-00-a1b2c3d4.json".to_string(),
            UUID,
            false,
        ),
        ("x.jsonl".to_string(), "../escape", false),
    ] {
        assert_eq!(is_gemini_chat_filename(&name, id), ok, "{name}");
    }
}

#[test]
fn reported_session_extracts_stream_init_chat_metadata_and_plain_text() {
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    for line in [
        json!({"type":"init","timestamp":"2026-12-06T10:00:00.000Z","session_id":UUID,"model":"gemini-2.5-pro"}).to_string(),
        format!(r#"{{"sessionId":"{UUID}","projectHash":"slug","startTime":"2026-12-06T10:00:00.000Z"}}"#),
        json!({"session_id":UUID,"response":"hi","stats":{"input_tokens":1}}).to_string(),
        format!("\u{1b}[2mSession id: {UUID}\u{1b}[0m"),
        format!("Resume with gemini --resume {UUID}, now"),
    ] {
        assert_eq!(gemini.reported_session(&line).as_deref(), Some(UUID), "{line}");
    }
    for bad in [
        "Session id: none",
        "Session id: ../escape-attempt",
        "plain prose without an id",
    ] {
        assert_eq!(gemini.reported_session(bad), None, "{bad}");
    }
}

#[test]
fn stream_jsonl_parses_messages_tools_errors_and_result_usage() {
    let mut cursor = LineCursor::default();
    assert!(feed(&json!({"type":"init","timestamp":"2026-12-06T10:00:00.000Z","session_id":UUID,"model":"gemini-2.5-pro"}), &mut cursor).events.is_empty());
    assert_eq!(cursor.lines, 1);

    let user = feed(
        &json!({"type":"message","timestamp":"2026-12-06T10:00:01.000Z","role":"user","content":"[spawn message #42] finish task"}),
        &mut cursor,
    );
    assert_eq!(user.events.len(), 2);
    assert!(matches!(user.events[0].kind, EventKind::MessageReceived {}));
    assert!(matches!(
        user.events[1].kind,
        EventKind::MessageTaken {
            command_id: CommandId(42)
        }
    ));

    let started = feed(
        &json!({"type":"tool_use","timestamp":"2026-12-06T10:00:02.000Z","tool_name":"run_shell_command","tool_id":"call_1","parameters":{"command":"cargo test -p spawn-core --token=supersecret123","description":"run tests"}}),
        &mut cursor,
    );
    assert_eq!(
        started.events[0].source_event_id.as_deref(),
        Some("call_1:started")
    );
    assert!(matches!(
        &started.events[0].kind,
        EventKind::ToolStarted { tool_name, tool_use_id, summary: Some(s), .. }
            if tool_name == "Bash" && tool_use_id == "call_1" && s.contains("cargo test") && !s.contains("supersecret123")
    ));

    let done = feed(
        &json!({"type":"tool_result","timestamp":"2026-12-06T10:00:03.000Z","tool_id":"call_1","status":"success","output":"test result: ok. 12 passed; 0 failed"}),
        &mut cursor,
    );
    assert_eq!(
        done.events[0].source_event_id.as_deref(),
        Some("call_1:ended")
    );
    assert!(matches!(
        &done.events[0].kind,
        EventKind::ToolCompleted { tool_use_id, output_preview: Some(p), .. }
            if tool_use_id == "call_1" && p.contains("test result: ok")
    ));

    let failed = feed(
        &json!({"type":"tool_result","timestamp":"2026-12-06T10:00:04.000Z","tool_id":"call_2","status":"error","error":{"type":"TOOL_EXECUTION_ERROR","message":"Authorization: Bearer secret-bearer-999 failed"}}),
        &mut cursor,
    );
    assert!(matches!(
        &failed.events[0].kind,
        EventKind::ToolFailed { tool_use_id, error }
            if tool_use_id == "call_2" && !error.contains("secret-bearer-999")
    ));

    assert!(feed(&json!({"type":"error","timestamp":"2026-12-06T10:00:05.000Z","severity":"warning","message":"Loop detected, stopping execution"}), &mut cursor).events.is_empty());
    let err = feed(
        &json!({"type":"error","timestamp":"2026-12-06T10:00:06.000Z","severity":"error","message":"Maximum session turns exceeded"}),
        &mut cursor,
    );
    assert!(
        matches!(&err.events[0].kind, EventKind::TurnFailed { error, .. } if error.contains("Maximum session turns"))
    );

    let result = feed(
        &json!({"type":"result","timestamp":"2026-12-06T10:01:00.000Z","status":"success","stats":{"total_tokens":1305,"input_tokens":1200,"output_tokens":85,"cached":300,"input":900,"duration_ms":60000,"tool_calls":2,"models":{"gemini-2.5-pro":{"total_tokens":1305,"input_tokens":1200,"output_tokens":85,"cached":300,"input":900}}}}),
        &mut cursor,
    );
    assert_eq!(result.events.len(), 2);
    assert!(matches!(
        &result.events[0].kind,
        EventKind::ModelUsage { model, input_tokens: 1200, output_tokens: 85, cache_read_tokens: 300, at_ms, .. }
            if model == "gemini-2.5-pro" && *at_ms > 0
    ));
    assert!(matches!(
        &result.events[1].kind,
        EventKind::TurnStopped {
            input_tokens: Some(1200),
            output_tokens: Some(85)
        }
    ));

    let prose = gemini_line("plain terminal prose line", &mut cursor);
    assert!(prose.events.is_empty() && prose.version.is_none());
    assert_eq!(cursor.lines, 9);
}

#[test]
fn chat_jsonl_records_parse_messages_tool_calls_usage_and_patches() {
    let mut cursor = LineCursor::default();
    let meta = gemini_line(
        &format!(
            r#"{{"sessionId":"{UUID}","projectHash":"slug123","startTime":"2026-12-06T10:00:00.000Z","lastUpdated":"2026-12-06T10:00:00.000Z","kind":"main","directories":["/workspaces/agent_gemini"]}}"#
        ),
        &mut cursor,
    );
    assert!(meta.events.is_empty());

    let user = feed(
        &json!({"id":"msg-1","timestamp":"2026-12-06T10:00:01.000Z","type":"user","content":[{"text":"[spawn message #7] fix it"}]}),
        &mut cursor,
    );
    assert!(matches!(user.events[0].kind, EventKind::MessageReceived {}));
    assert!(matches!(
        user.events[1].kind,
        EventKind::MessageTaken {
            command_id: CommandId(7)
        }
    ));

    let fin = feed(
        &json!({"id":"msg-2","timestamp":"2026-12-06T10:00:02.000Z","type":"gemini","model":"gemini-2.5-pro","content":[{"text":"done"}],"tokens":{"input":500,"output":40,"cached":10,"thoughts":0,"tool":0,"total":550}}),
        &mut cursor,
    );
    assert_eq!(fin.events.len(), 2);
    assert!(
        matches!(&fin.events[0].kind, EventKind::ModelUsage { model, input_tokens: 500, output_tokens: 40, cache_read_tokens: 10, .. } if model == "gemini-2.5-pro")
    );
    assert!(matches!(
        &fin.events[1].kind,
        EventKind::TurnStopped {
            input_tokens: Some(500),
            output_tokens: Some(40)
        }
    ));

    let pending = feed(
        &json!({"id":"msg-3","timestamp":"2026-12-06T10:00:03.000Z","type":"gemini","model":"gemini-2.5-pro","content":[],"toolCalls":[{"id":"tc-1","name":"run_shell_command","args":{"command":"git status --short"},"status":"executing","result":null,"timestamp":"2026-12-06T10:00:03.000Z"}],"tokens":{"input":100,"output":20,"cached":0,"total":120}}),
        &mut cursor,
    );
    assert_eq!(pending.events.len(), 2);
    assert!(
        matches!(&pending.events[0].kind, EventKind::ToolStarted { tool_name, tool_use_id, summary: Some(s), .. } if tool_name == "Bash" && tool_use_id == "tc-1" && s.contains("git status"))
    );
    assert!(matches!(
        pending.events[1].kind,
        EventKind::ModelUsage { .. }
    ));
    assert!(
        !pending
            .events
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnStopped { .. }))
    );

    let completed = feed(
        &json!({"id":"msg-4","timestamp":"2026-12-06T10:00:04.000Z","type":"gemini","model":"gemini-2.5-pro","content":[],"toolCalls":[{"id":"tc-2","name":"replace","args":{"file_path":"src/main.rs","old_string":"a","new_string":"b"},"status":"success","result":[{"text":"Updated src/main.rs"}],"timestamp":"2026-12-06T10:00:04.000Z"}]}),
        &mut cursor,
    );
    assert!(
        matches!(&completed.events[0].kind, EventKind::ToolStarted { tool_name, summary: Some(s), .. } if tool_name == "Edit" && s == "src/main.rs")
    );
    assert!(
        matches!(&completed.events[1].kind, EventKind::ToolCompleted { tool_use_id, output_preview: Some(p), .. } if tool_use_id == "tc-2" && p.contains("Updated"))
    );

    let patch = feed(
        &json!({"$patch":{"updates":[{"id":"msg-3","toolCalls":[{"id":"tc-1","result":[{"text":"M src/main.rs\nok"}]}]}]}}),
        &mut cursor,
    );
    assert_eq!(
        patch.events[0].source_event_id.as_deref(),
        Some("tc-1:ended")
    );
    assert!(
        matches!(&patch.events[0].kind, EventKind::ToolCompleted { tool_use_id, output_preview: Some(p), .. } if tool_use_id == "tc-1" && p.contains("M src/main.rs"))
    );

    let err_patch = gemini_line(
        r#"{"$patch":{"toolCalls":[{"id":"tc-9","result":"Error: command failed with exit code 101"}]}}"#,
        &mut cursor,
    );
    assert!(
        matches!(&err_patch.events[0].kind, EventKind::ToolFailed { tool_use_id, error } if tool_use_id == "tc-9" && error.contains("command failed"))
    );

    let chat_err = feed(
        &json!({"id":"msg-5","timestamp":"2026-12-06T10:00:05.000Z","type":"error","content":[{"text":"Error: model unavailable"}]}),
        &mut cursor,
    );
    assert!(
        matches!(&chat_err.events[0].kind, EventKind::TurnFailed { error, .. } if error.contains("model unavailable"))
    );
}

#[test]
fn screen_classification_covers_ready_drafted_busy_permission_trust_error() {
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    let ready = "Fixed the parser.\n\n> Type your message or @path/to/file\n~/workspaces/agent_gemini  main  gemini-2.5-pro  context 12% used\n";
    assert_eq!(gemini.read_screen(ready).state, ScreenState::Ready);

    let permission = "Action Required\nShell\nAllow Gemini to run the following command:\n$ cargo test\n\n○ Allow once\n● Allow for this session\n  Allow this command for all future sessions\n  No, suggest changes (esc)\n";
    let reading = read_gemini_screen(permission);
    assert_eq!(reading.state, ScreenState::Permission);
    assert!(
        reading.evidence.contains("Allow once") || reading.evidence.contains("Action Required")
    );

    let trust = "Do you trust the files in this folder?\nTrusting a folder allows Gemini CLI to load its local configurations.\n\n○ Trust folder (agent_gemini)\n○ Trust parent folder (/workspaces)\n○ Don't trust\n";
    assert!(is_gemini_trust_dialog(trust));
    assert_eq!(gemini.startup_answer(trust), None);

    for (pane, state) in [
        (ready, ScreenState::Ready),
        (
            "> run cargo test -p spawn-core\n~/workspaces/agent_gemini  main  gemini-2.5-pro  context 41% used\n",
            ScreenState::Drafted,
        ),
        (
            "⠋ Thinking... (esc to cancel, 3s)\n> \n~/workspaces/agent_gemini  main  gemini-2.5-pro  context 12% used\n",
            ScreenState::Busy,
        ),
        (trust, ScreenState::Unknown),
        (
            "✖ API error: 503 Service Unavailable\n> \n~/workspaces/agent_gemini  gemini-2.5-pro  context 12% used\n",
            ScreenState::Error,
        ),
        ("> just prose\n", ScreenState::Unknown),
        ("", ScreenState::Unknown),
    ] {
        assert_eq!(read_gemini_screen(pane).state, state, "{pane:?}");
    }
}

#[test]
fn excerpt_masking_removes_account_and_gemini_secrets_but_keeps_paths() {
    let raw = "\
Account: user@example.invalid (Pro)\n\
GEMINI_API_KEY=AIzaSyA1234567890abcdefghijklmnopqrstuvw\n\
GOOGLE_API_KEY: AIzaSyB1234567890abcdefghijklmnopqrstuvw\n\
oauth token ya29.abcdefghijklmnopqrstuvwxyz123456\n\
sk-testsecret987654321\n\
checking disk-usage and ok output\n";
    let masked = excerpt_for(Some("gemini"), raw);
    for secret in [
        "user@example.invalid",
        "AIzaSyA1234567890",
        "AIzaSyB1234567890",
        "ya29.",
        "sk-testsecret987654321",
    ] {
        assert!(!masked.contains(secret), "{masked}");
    }
    assert!(
        masked.contains("disk-usage") && masked.contains("checking"),
        "{masked}"
    );
    assert_eq!(
        driver(GEMINI_ID).expect("gemini").excerpt_source(raw),
        masked
    );
}

#[test]
fn dialog_hard_block_and_start_refusal_tables_are_fail_closed() {
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    assert!(!GEMINI_DIALOG_RULES.is_empty() && !GEMINI_HARD_BLOCK_RULES.is_empty());
    assert_eq!(gemini.dialog_rules(), GEMINI_DIALOG_RULES);
    assert_eq!(gemini.hard_block_rules(), GEMINI_HARD_BLOCK_RULES);

    let choices = strings(&[
        "Allow once",
        "Allow for this session",
        "No, suggest changes (esc)",
    ]);
    let perm = Dialog {
        rule: Some("tool_confirmation"),
        kind: "permission",
        cursor: Some("Allow once"),
        choices: &choices,
        body: &strings(&["Action Required", "cargo test"]),
    };
    assert!(matches!(
        gemini.dialog_answer(&perm, &ws()),
        Answer::Escalate(_)
    ));
    assert!(matches!(
        table_answer("gemini", &perm, &ws()),
        Answer::Escalate(_)
    ));

    let trust = Dialog {
        rule: Some("folder_trust"),
        kind: "trust",
        cursor: Some("Trust folder (agent_gemini)"),
        choices: &strings(&["Trust folder (agent_gemini)", "Don't trust"]),
        body: &strings(&[
            "Do you trust the files in this folder?",
            "/workspaces/agent_gemini",
        ]),
    };
    assert!(matches!(
        gemini.dialog_answer(&trust, &ws()),
        Answer::Escalate(_)
    ));

    for rule in ["permission_prompt", "loop_detection", "unknown_gemini_rule"] {
        let dialog = Dialog {
            rule: Some(rule),
            kind: "confirm",
            cursor: None,
            choices: &choices,
            body: &[],
        };
        assert!(
            matches!(gemini.dialog_answer(&dialog, &ws()), Answer::Escalate(_)),
            "{rule}"
        );
    }

    for (line, expected) in [
        (
            "Error: Please set the GEMINI_API_KEY environment variable",
            Some("login required"),
        ),
        ("429 RESOURCE_EXHAUSTED for model", Some("quota reached")),
        ("Rate limit exceeded, retry later", Some("rate limit")),
        ("everything fine at the prompt", None),
    ] {
        assert_eq!(
            hard_block_for(Some("gemini"), line, &[]),
            expected,
            "{line}"
        );
    }
    let why = gemini
        .start_refusal("Error: When using Gemini API, you must specify the GEMINI_API_KEY environment variable.")
        .expect("refused");
    assert!(
        why.contains("gemini refused to start") && why.contains("GEMINI_API_KEY"),
        "{why}"
    );
    assert!(gemini.start_refusal("Ready.\n> ").is_none());
}

#[test]
fn start_command_accepts_gemini_through_the_registry_allowlist() {
    let raw =
        r#"{"type":"start","engine":"gemini","prompt":"do the work","parent_session_id":null}"#;
    let action: CommandAction = serde_json::from_str(raw).expect("gemini start parses");
    assert!(
        matches!(&action, CommandAction::Start { engine, prompt, .. } if engine == "gemini" && prompt == "do the work")
    );
    assert_eq!(serde_json::to_string(&action).expect("serialize"), raw);

    let defaulted: CommandAction =
        serde_json::from_str(r#"{"type":"start","prompt":"x"}"#).expect("default");
    assert!(matches!(defaulted, CommandAction::Start { ref engine, .. } if engine == "claude"));

    let text = serde_json::from_str::<CommandAction>(
        r#"{"type":"start","engine":"geminix","prompt":"x"}"#,
    )
    .expect_err("unknown engine")
    .to_string();
    assert!(
        text.contains("unknown engine geminix") && text.contains("gemini"),
        "{text}"
    );
}

#[test]
fn version_helper_parses_cli_output_and_claims_no_live_tested_minor_yet() {
    for (input, expected) in [
        ("gemini-cli 0.32.0\n", Some("0.32.0")),
        ("0.32.0", Some("0.32.0")),
        ("gemini version v1.2.3 (abc)", Some("1.2.3")),
        ("no version here", None),
    ] {
        assert_eq!(GeminiDriver::version(input).as_deref(), expected, "{input}");
    }
    assert!(GEMINI_TESTED.is_empty());
    assert!(!GeminiDriver::version_tested("0.32.0"));
}

#[test]
fn three_hook_contract_holds_for_every_registered_driver_including_gemini() {
    let exec = ExecutionId::for_command(CommandId(77));
    for d in drivers() {
        let spec = d.spec();
        assert_eq!(d.id(), spec.id);
        assert_eq!(d.title(), spec.title);
        assert_eq!(d.traits(), spec.traits);
        assert_eq!(d.tested_versions(), spec.tested_versions);
        let hook = d.session_binding();
        assert_eq!(hook.binding(), spec.traits.session, "{}", d.id());
        match spec.traits.session {
            SessionBinding::Assigned => {
                assert!(matches!(hook, NativeSessionHook::Assigned { .. }));
                assert!(d.new_session_id(&exec).is_some());
                assert_eq!(d.reported_session("{}"), None);
            }
            SessionBinding::Reported => {
                assert!(matches!(hook, NativeSessionHook::Reported { .. }));
                assert_eq!(d.new_session_id(&exec), None);
            }
        }
    }
    assert_eq!(driver(GEMINI_ID).unwrap().spec().id, GEMINI_SPEC.id);
    assert_eq!(
        hard_block_for(Some("gemini"), "quota exceeded", &[]),
        Some("quota reached")
    );
    assert_eq!(
        hard_block_for(None, "Please run /login", &[]),
        Some("login required")
    );
}
