//! Offline conformance tests for [`GeminiDriver`] (issue #383, Wave 2B-2).
//!
//! Fixtures are grounded in the upstream Gemini CLI schemas: the
//! `--output-format stream-json` event vocabulary
//! (`init|message|tool_use|tool_result|error|result`) and the interactive
//! chat JSONL records (`sessionId` metadata, `MessageRecord` with
//! `type=user|gemini|error|...`, `toolCalls`, `tokens`, and `$patch`
//! updates), plus the real TUI strings from `FolderTrustDialog`,
//! `ToolConfirmationMessage`, `LoadingIndicator` and `InputPrompt`.

use serde_json::json;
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

#[test]
fn registry_registers_gemini_as_fourth_driver_with_sandbox_traits() {
    assert_eq!(drivers().len(), 4);
    assert_eq!(drivers()[3].id(), GEMINI_ID);

    let registered = driver(GEMINI_ID).expect("gemini registered");
    assert_eq!(registered.id(), "gemini");
    assert_eq!(registered.title(), GEMINI_TITLE);
    assert_eq!(GEMINI_TITLE, "Gemini CLI");
    assert_eq!(
        registered.traits(),
        DriverTraits {
            session: SessionBinding::Reported,
            turns: TurnSource::Transcript,
            guard: Guard::Sandbox,
        }
    );
    assert_eq!(GEMINI_HOME, ".gemini");
    assert_eq!(registered.spec().id, GEMINI_SPEC.id);
    assert!(driver("GEMINI").is_none());
    assert!(driver("Gemini").is_none());
    assert_eq!(driver("gemini").map(AgentDriver::id), Some("gemini"));

    // Reported binding: the engine names its own session; Spawn never assigns one.
    let execution = ExecutionId::for_command(CommandId(99));
    assert_eq!(registered.new_session_id(&execution), None);
    assert!(matches!(
        registered.session_binding(),
        NativeSessionHook::Reported { .. }
    ));
    assert_eq!(registered.reported_session("{}"), None);
}

#[test]
fn launch_builds_fresh_and_resume_args_with_unattended_flags() {
    let home = gemini_home();

    let fresh = GeminiDriver.launch(
        &home,
        &launch(
            NativeSession::New("should_not_appear_without_resume"),
            Some("gemini-2.5-flash"),
            Some("/workspaces/agent_gemini"),
        ),
    );
    assert_eq!(fresh.program, "/home/u/.local/bin/gemini");
    assert_eq!(
        fresh.arguments,
        vec![
            "--model",
            "gemini-2.5-flash",
            "--approval-mode",
            "yolo",
            "--skip-trust",
        ]
    );
    // Standard `~/.gemini` home: HOME is pinned to its parent through the
    // non-secret allowlist filter.
    assert_eq!(
        fresh.environment,
        vec![("HOME".to_string(), "/home/u".to_string())]
    );
    assert!(fresh.settings.is_empty());

    let uuid = "a1b2c3d4-e5f6-4789-abcd-ef1234567890";
    let resumed = GeminiDriver.launch(
        &home,
        &launch(
            NativeSession::Resume(uuid),
            None,
            Some("/workspaces/agent_gemini"),
        ),
    );
    assert_eq!(
        resumed.arguments,
        vec![
            "--resume",
            uuid,
            "--model",
            "gemini-2.5-pro",
            "--approval-mode",
            "yolo",
            "--skip-trust",
        ]
    );
    assert_eq!(
        resumed.environment,
        vec![("HOME".to_string(), "/home/u".to_string())]
    );

    // A custom home that does not end in `/.gemini` injects no HOME override;
    // the host view wiring owns that layout.
    let custom = EngineHome {
        program: "gemini".to_string(),
        sessions: "/srv/gemini".to_string(),
        model: None,
        data_dir: None,
        isolate_brain: false,
    };
    let plan = GeminiDriver.launch(&custom, &launch(NativeSession::Unnamed, None, None));
    assert!(plan.environment.is_empty());
    assert_eq!(
        plan.arguments,
        vec!["--approval-mode", "yolo", "--skip-trust"]
    );
}

#[test]
fn gemini_arguments_drop_unsafe_model_and_resume_tokens() {
    // Flag-injection / path-traversal tokens are dropped fail-closed.
    assert_eq!(
        gemini_arguments(Some("--evil-model"), Some("--danger-id")),
        vec!["--approval-mode", "yolo", "--skip-trust"]
    );
    assert_eq!(
        gemini_arguments(Some("gemini-2.5-pro"), Some("../bad")),
        vec![
            "--model",
            "gemini-2.5-pro",
            "--approval-mode",
            "yolo",
            "--skip-trust"
        ]
    );
    assert_eq!(
        gemini_arguments(
            Some("gemini-2.5-pro"),
            Some("a1b2c3d4-e5f6-4789-abcd-ef1234567890")
        ),
        vec![
            "--resume",
            "a1b2c3d4-e5f6-4789-abcd-ef1234567890",
            "--model",
            "gemini-2.5-pro",
            "--approval-mode",
            "yolo",
            "--skip-trust"
        ]
    );

    assert!(!is_safe_gemini_model("-o"));
    assert!(!is_safe_gemini_model("bad model"));
    assert!(!is_safe_gemini_model(""));
    assert!(is_safe_gemini_model("gemini-2.5-pro"));
    assert!(is_safe_gemini_model("gemini-3-flash-preview"));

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
    for good in [
        "a1b2c3d4-e5f6-4789-abcd-ef1234567890",
        "session_123",
        "ABC-DEF_012",
    ] {
        assert!(is_safe_gemini_session_id(good), "{good:?}");
    }
}

#[test]
fn env_allowlist_strips_secrets_control_chars_and_dedupes() {
    assert!(!GEMINI_ENV_ALLOWLIST.contains(&"GEMINI_API_KEY"));
    assert!(!GEMINI_ENV_ALLOWLIST.contains(&"GOOGLE_API_KEY"));
    assert!(!GEMINI_ENV_ALLOWLIST.contains(&"GEMINI_CLI_SYSTEM_SETTINGS_PATH"));
    assert!(GEMINI_ENV_ALLOWLIST.contains(&"HOME"));
    assert!(GEMINI_ENV_ALLOWLIST.contains(&"TERM"));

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
    let uuid = "a1b2c3d4-e5f6-4789-abcd-ef1234567890";

    assert_eq!(
        gemini.session_scan_dir(&home).as_deref(),
        Some("/home/u/.gemini/tmp")
    );
    assert_eq!(
        gemini.transcript_path(&home, &ws(), uuid),
        "/home/u/.gemini/tmp/chats/a1b2c3d4-e5f6-4789-abcd-ef1234567890.jsonl"
    );
    // Traversal cannot escape the chats root.
    let escaped = gemini.transcript_path(&home, &ws(), "../etc/passwd");
    assert!(!escaped.contains(".."), "{escaped}");
    assert!(escaped.starts_with("/home/u/.gemini/tmp/chats/"));

    // Flat subagent/legacy naming.
    assert!(is_gemini_chat_filename(&format!("{uuid}.jsonl"), uuid));
    // Main-session naming: session-<timestamp>-<first 8 of uuid>.
    assert!(is_gemini_chat_filename(
        "session-2026-12-06T10-00-a1b2c3d4.jsonl",
        uuid
    ));
    // Collision suffix keeps the short id at the end.
    assert!(is_gemini_chat_filename(
        "session-2026-12-06T10-00-1-a1b2c3d4.jsonl",
        uuid
    ));
    // A different short id is not this session's file.
    assert!(!is_gemini_chat_filename(
        "session-2026-12-06T10-00-b1b2c3d4.jsonl",
        uuid
    ));
    assert!(!is_gemini_chat_filename(
        "session-2026-12-06T10-00-a1b2c3d4.json",
        uuid
    ));
    assert!(!is_gemini_chat_filename("x.jsonl", "../escape"));
}

#[test]
fn reported_session_extracts_stream_init_chat_metadata_and_plain_text() {
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    let uuid = "a1b2c3d4-e5f6-4789-abcd-ef1234567890";

    assert_eq!(
        gemini.reported_session(
            &json!({"type":"init","timestamp":"2026-12-06T10:00:00.000Z","session_id":uuid,"model":"gemini-2.5-pro"})
                .to_string()
        ),
        Some(uuid.to_string())
    );
    assert_eq!(
        gemini.reported_session(
            r#"{"sessionId":"a1b2c3d4-e5f6-4789-abcd-ef1234567890","projectHash":"slug","startTime":"2026-12-06T10:00:00.000Z"}"#
        ),
        Some(uuid.to_string())
    );
    assert_eq!(
        gemini.reported_session(
            &json!({"session_id":uuid,"response":"hi","stats":{"input_tokens":1}}).to_string()
        ),
        Some(uuid.to_string())
    );
    assert_eq!(
        gemini.reported_session(&format!("\u{1b}[2mSession id: {uuid}\u{1b}[0m")),
        Some(uuid.to_string())
    );
    assert_eq!(
        gemini.reported_session(&format!("Resume with gemini --resume {uuid}, now")),
        Some(uuid.to_string())
    );

    assert_eq!(gemini.reported_session("Session id: none"), None);
    assert_eq!(
        gemini.reported_session("Session id: ../escape-attempt"),
        None
    );
    assert_eq!(gemini.reported_session("plain prose without an id"), None);
}

#[test]
#[allow(clippy::too_many_lines)] // one stream-json scenario, event by event in wire order
fn stream_jsonl_parses_messages_tools_errors_and_result_usage() {
    let mut cursor = LineCursor::default();

    // init carries no events (its session id is read by the binding hook).
    let init = gemini_line(
        &json!({"type":"init","timestamp":"2026-12-06T10:00:00.000Z","session_id":"a1b2c3d4-e5f6-4789-abcd-ef1234567890","model":"gemini-2.5-pro"}).to_string(),
        &mut cursor,
    );
    assert!(init.events.is_empty());
    assert_eq!(cursor.lines, 1);

    // User message with a Spawn marker -> received + taken.
    let user = gemini_line(
        &json!({"type":"message","timestamp":"2026-12-06T10:00:01.000Z","role":"user","content":"[spawn message #42] finish task"}).to_string(),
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

    // tool_use: upstream name run_shell_command canonicalizes to Bash and the
    // summary is redacted/bounded by the shared helper.
    let started = gemini_line(
        &json!({
            "type": "tool_use",
            "timestamp": "2026-12-06T10:00:02.000Z",
            "tool_name": "run_shell_command",
            "tool_id": "call_1",
            "parameters": {"command": "cargo test -p spawn-core --token=supersecret123", "description": "run tests"}
        })
        .to_string(),
        &mut cursor,
    );
    assert_eq!(started.events.len(), 1);
    assert_eq!(
        started.events[0].source_event_id.as_deref(),
        Some("call_1:started")
    );
    match &started.events[0].kind {
        EventKind::ToolStarted {
            tool_name,
            tool_use_id,
            summary,
            ..
        } => {
            assert_eq!(tool_name, "Bash");
            assert_eq!(tool_use_id, "call_1");
            let summary = summary.as_deref().unwrap_or_default();
            assert!(summary.contains("cargo test"), "{summary}");
            assert!(!summary.contains("supersecret123"), "{summary}");
        }
        other => panic!("expected ToolStarted, got {other:?}"),
    }

    // tool_result success with a string display output.
    let done = gemini_line(
        &json!({"type":"tool_result","timestamp":"2026-12-06T10:00:03.000Z","tool_id":"call_1","status":"success","output":"test result: ok. 12 passed; 0 failed"}).to_string(),
        &mut cursor,
    );
    assert_eq!(done.events.len(), 1);
    assert_eq!(
        done.events[0].source_event_id.as_deref(),
        Some("call_1:ended")
    );
    match &done.events[0].kind {
        EventKind::ToolCompleted {
            tool_use_id,
            output_preview,
            ..
        } => {
            assert_eq!(tool_use_id, "call_1");
            let preview = output_preview.as_deref().unwrap_or_default();
            assert!(preview.contains("test result: ok"), "{preview}");
        }
        other => panic!("expected ToolCompleted, got {other:?}"),
    }

    // tool_result error carries a redacted error.
    let failed = gemini_line(
        &json!({"type":"tool_result","timestamp":"2026-12-06T10:00:04.000Z","tool_id":"call_2","status":"error","error":{"type":"TOOL_EXECUTION_ERROR","message":"Authorization: Bearer secret-bearer-999 failed"}}).to_string(),
        &mut cursor,
    );
    match &failed.events[0].kind {
        EventKind::ToolFailed { tool_use_id, error } => {
            assert_eq!(tool_use_id, "call_2");
            assert!(!error.contains("secret-bearer-999"), "{error}");
        }
        other => panic!("expected ToolFailed, got {other:?}"),
    }

    // Warning-level error events are non-fatal and emit nothing.
    let warning = gemini_line(
        &json!({"type":"error","timestamp":"2026-12-06T10:00:05.000Z","severity":"warning","message":"Loop detected, stopping execution"}).to_string(),
        &mut cursor,
    );
    assert!(warning.events.is_empty());

    // Error-level event -> TurnFailed.
    let error_event = gemini_line(
        &json!({"type":"error","timestamp":"2026-12-06T10:00:06.000Z","severity":"error","message":"Maximum session turns exceeded"}).to_string(),
        &mut cursor,
    );
    assert_eq!(error_event.events.len(), 1);
    assert!(matches!(
        &error_event.events[0].kind,
        EventKind::TurnFailed { error, .. } if error.contains("Maximum session turns")
    ));

    // result with StreamStats -> one usage (single model key) then TurnStopped.
    let result = gemini_line(
        &json!({
            "type": "result",
            "timestamp": "2026-12-06T10:01:00.000Z",
            "status": "success",
            "stats": {
                "total_tokens": 1305, "input_tokens": 1200, "output_tokens": 85,
                "cached": 300, "input": 900, "duration_ms": 60000, "tool_calls": 2,
                "models": {"gemini-2.5-pro": {"total_tokens": 1305, "input_tokens": 1200, "output_tokens": 85, "cached": 300, "input": 900}}
            }
        })
        .to_string(),
        &mut cursor,
    );
    assert_eq!(result.events.len(), 2);
    match &result.events[0].kind {
        EventKind::ModelUsage {
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            at_ms,
            ..
        } => {
            assert_eq!(model, "gemini-2.5-pro");
            assert_eq!(*input_tokens, 1200);
            assert_eq!(*output_tokens, 85);
            assert_eq!(*cache_read_tokens, 300);
            assert!(*at_ms > 0);
        }
        other => panic!("expected ModelUsage, got {other:?}"),
    }
    assert!(matches!(
        &result.events[1].kind,
        EventKind::TurnStopped {
            input_tokens: Some(1200),
            output_tokens: Some(85)
        }
    ));

    // Non-JSON prose counts a line and yields nothing.
    let prose = gemini_line("plain terminal prose line", &mut cursor);
    assert!(prose.events.is_empty());
    assert!(prose.version.is_none());
    // Nine lines were fed through the cursor in this scenario.
    assert_eq!(cursor.lines, 9);
}

#[test]
#[allow(clippy::too_many_lines)] // one chat JSONL scenario: records, tool calls, patches, errors
fn chat_jsonl_records_parse_messages_tool_calls_usage_and_patches() {
    let mut cursor = LineCursor::default();

    // Metadata record: no domain events.
    let meta = gemini_line(
        r#"{"sessionId":"a1b2c3d4-e5f6-4789-abcd-ef1234567890","projectHash":"slug123","startTime":"2026-12-06T10:00:00.000Z","lastUpdated":"2026-12-06T10:00:00.000Z","kind":"main","directories":["/workspaces/agent_gemini"]}"#,
        &mut cursor,
    );
    assert!(meta.events.is_empty());

    // User MessageRecord with a PartListUnion content array and marker.
    let user = gemini_line(
        &json!({"id":"msg-1","timestamp":"2026-12-06T10:00:01.000Z","type":"user","content":[{"text":"[spawn message #7] fix it"}]})
            .to_string(),
        &mut cursor,
    );
    assert_eq!(user.events.len(), 2);
    assert!(matches!(user.events[0].kind, EventKind::MessageReceived {}));
    assert!(matches!(
        user.events[1].kind,
        EventKind::MessageTaken {
            command_id: CommandId(7)
        }
    ));

    // Final gemini text record with tokens: usage then TurnStopped (no tools).
    let final_answer = gemini_line(
        &json!({"id":"msg-2","timestamp":"2026-12-06T10:00:02.000Z","type":"gemini","model":"gemini-2.5-pro","content":[{"text":"done"}],"tokens":{"input":500,"output":40,"cached":10,"thoughts":0,"tool":0,"total":550}})
            .to_string(),
        &mut cursor,
    );
    assert_eq!(final_answer.events.len(), 2);
    match &final_answer.events[0].kind {
        EventKind::ModelUsage {
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            ..
        } => {
            assert_eq!(model, "gemini-2.5-pro");
            assert_eq!(*input_tokens, 500);
            assert_eq!(*output_tokens, 40);
            assert_eq!(*cache_read_tokens, 10);
        }
        other => panic!("expected ModelUsage, got {other:?}"),
    }
    assert!(matches!(
        &final_answer.events[1].kind,
        EventKind::TurnStopped {
            input_tokens: Some(500),
            output_tokens: Some(40)
        }
    ));

    // Tool-call step still executing: ToolStarted + usage, but no TurnStopped.
    let pending = gemini_line(
        &json!({"id":"msg-3","timestamp":"2026-12-06T10:00:03.000Z","type":"gemini","model":"gemini-2.5-pro","content":[],"toolCalls":[{"id":"tc-1","name":"run_shell_command","args":{"command":"git status --short"},"status":"executing","result":null,"timestamp":"2026-12-06T10:00:03.000Z"}],"tokens":{"input":100,"output":20,"cached":0,"total":120}})
            .to_string(),
        &mut cursor,
    );
    assert_eq!(pending.events.len(), 2);
    match &pending.events[0].kind {
        EventKind::ToolStarted {
            tool_name,
            tool_use_id,
            summary,
            ..
        } => {
            assert_eq!(tool_name, "Bash");
            assert_eq!(tool_use_id, "tc-1");
            assert!(summary.as_deref().unwrap_or("").contains("git status"));
        }
        other => panic!("expected ToolStarted, got {other:?}"),
    }
    assert!(matches!(
        pending.events[1].kind,
        EventKind::ModelUsage { .. }
    ));
    assert!(
        !pending
            .events
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnStopped { .. })),
        "tool-call step must not close the turn"
    );

    // Completed tool call embedded in the record: upstream `replace`
    // canonicalizes to Edit and its file_path summarizes.
    let completed = gemini_line(
        &json!({"id":"msg-4","timestamp":"2026-12-06T10:00:04.000Z","type":"gemini","model":"gemini-2.5-pro","content":[],"toolCalls":[{"id":"tc-2","name":"replace","args":{"file_path":"src/main.rs","old_string":"a","new_string":"b"},"status":"success","result":[{"text":"Updated src/main.rs"}],"timestamp":"2026-12-06T10:00:04.000Z"}]})
            .to_string(),
        &mut cursor,
    );
    assert_eq!(completed.events.len(), 2);
    match &completed.events[0].kind {
        EventKind::ToolStarted {
            tool_name, summary, ..
        } => {
            assert_eq!(tool_name, "Edit");
            assert_eq!(summary.as_deref(), Some("src/main.rs"));
        }
        other => panic!("expected ToolStarted, got {other:?}"),
    }
    match &completed.events[1].kind {
        EventKind::ToolCompleted {
            tool_use_id,
            output_preview,
            ..
        } => {
            assert_eq!(tool_use_id, "tc-2");
            assert!(output_preview.as_deref().unwrap_or("").contains("Updated"));
        }
        other => panic!("expected ToolCompleted, got {other:?}"),
    }

    // Append-only $patch with nested updates carrying the tool result.
    let patch = gemini_line(
        &json!({"$patch":{"updates":[{"id":"msg-3","toolCalls":[{"id":"tc-1","result":[{"text":"M src/main.rs\nok"}]}]}]}})
            .to_string(),
        &mut cursor,
    );
    assert_eq!(patch.events.len(), 1);
    assert_eq!(
        patch.events[0].source_event_id.as_deref(),
        Some("tc-1:ended")
    );
    match &patch.events[0].kind {
        EventKind::ToolCompleted {
            tool_use_id,
            output_preview,
            ..
        } => {
            assert_eq!(tool_use_id, "tc-1");
            assert!(
                output_preview
                    .as_deref()
                    .unwrap_or("")
                    .contains("M src/main.rs")
            );
        }
        other => panic!("expected ToolCompleted from patch, got {other:?}"),
    }

    // A patch result carrying an explicit error is a ToolFailed.
    let error_patch = gemini_line(
        r#"{"$patch":{"toolCalls":[{"id":"tc-9","result":"Error: command failed with exit code 101"}]}}"#,
        &mut cursor,
    );
    assert_eq!(error_patch.events.len(), 1);
    match &error_patch.events[0].kind {
        EventKind::ToolFailed { tool_use_id, error } => {
            assert_eq!(tool_use_id, "tc-9");
            assert!(error.contains("command failed"), "{error}");
        }
        other => panic!("expected ToolFailed from error patch, got {other:?}"),
    }

    // Chat error record -> TurnFailed.
    let chat_error = gemini_line(
        &json!({"id":"msg-5","timestamp":"2026-12-06T10:00:05.000Z","type":"error","content":[{"text":"Error: model unavailable"}]})
            .to_string(),
        &mut cursor,
    );
    assert_eq!(chat_error.events.len(), 1);
    assert!(matches!(
        &chat_error.events[0].kind,
        EventKind::TurnFailed { error, .. } if error.contains("model unavailable")
    ));
}

#[test]
fn screen_classification_covers_ready_drafted_busy_permission_trust_error() {
    let gemini = driver(GEMINI_ID).expect("gemini registered");

    let ready = "\
Fixed the parser.\n\
\n\
> Type your message or @path/to/file\n\
~/workspaces/agent_gemini  main  gemini-2.5-pro  context 12% used\n";
    assert_eq!(read_gemini_screen(ready).state, ScreenState::Ready);
    assert_eq!(gemini.read_screen(ready).state, ScreenState::Ready);

    let drafted = "\
> run cargo test -p spawn-core\n\
~/workspaces/agent_gemini  main  gemini-2.5-pro  context 41% used\n";
    assert_eq!(read_gemini_screen(drafted).state, ScreenState::Drafted);

    let busy = "\
⠋ Thinking... (esc to cancel, 3s)\n\
> \n\
~/workspaces/agent_gemini  main  gemini-2.5-pro  context 12% used\n";
    assert_eq!(read_gemini_screen(busy).state, ScreenState::Busy);

    let permission = "\
Action Required\n\
Shell\n\
Allow Gemini to run the following command:\n\
$ cargo test\n\
\n\
○ Allow once\n\
● Allow for this session\n\
  Allow this command for all future sessions\n\
  No, suggest changes (esc)\n";
    let reading = read_gemini_screen(permission);
    assert_eq!(reading.state, ScreenState::Permission);
    assert!(
        reading.evidence.contains("Allow once") || reading.evidence.contains("Action Required")
    );

    let trust = "\
Do you trust the files in this folder?\n\
Trusting a folder allows Gemini CLI to load its local configurations.\n\
\n\
○ Trust folder (agent_gemini)\n\
○ Trust parent folder (/workspaces)\n\
○ Don't trust\n";
    assert!(is_gemini_trust_dialog(trust));
    // The trust dialog is recognized but stays Unknown (no auto key answer
    // until a live pane is verified); the driver defines no startup dialog.
    assert_eq!(read_gemini_screen(trust).state, ScreenState::Unknown);
    assert_eq!(gemini.startup_answer(trust), None);

    let error_at_prompt = "\
✖ API error: 503 Service Unavailable\n\
> \n\
~/workspaces/agent_gemini  gemini-2.5-pro  context 12% used\n";
    assert_eq!(
        read_gemini_screen(error_at_prompt).state,
        ScreenState::Error
    );

    // Unrecognized plain output and an empty pane stay fail-closed Unknown.
    assert_eq!(
        read_gemini_screen("> just prose\n").state,
        ScreenState::Unknown
    );
    assert_eq!(read_gemini_screen("").state, ScreenState::Unknown);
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
    assert!(!masked.contains("user@example.invalid"), "{masked}");
    assert!(!masked.contains("AIzaSyA1234567890"), "{masked}");
    assert!(!masked.contains("AIzaSyB1234567890"), "{masked}");
    assert!(!masked.contains("ya29."), "{masked}");
    assert!(!masked.contains("sk-testsecret987654321"), "{masked}");
    // Legitimate hyphenated words whose `sk-` substring is mid-word survive.
    assert!(masked.contains("disk-usage"), "{masked}");
    assert!(masked.contains("checking"), "{masked}");

    // The registered driver's own excerpt source matches the mask.
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    assert_eq!(gemini.excerpt_source(raw), masked);
}

#[test]
fn dialog_hard_block_and_start_refusal_tables_are_fail_closed() {
    let gemini = driver(GEMINI_ID).expect("gemini registered");
    assert!(!GEMINI_DIALOG_RULES.is_empty());
    assert!(!GEMINI_HARD_BLOCK_RULES.is_empty());
    assert_eq!(gemini.dialog_rules(), GEMINI_DIALOG_RULES);
    assert_eq!(gemini.hard_block_rules(), GEMINI_HARD_BLOCK_RULES);

    let choices = strings(&[
        "Allow once",
        "Allow for this session",
        "No, suggest changes (esc)",
    ]);
    let permission_dialog = Dialog {
        rule: Some("tool_confirmation"),
        kind: "permission",
        cursor: Some("Allow once"),
        choices: &choices,
        body: &strings(&["Action Required", "cargo test"]),
    };
    assert!(matches!(
        gemini.dialog_answer(&permission_dialog, &ws()),
        Answer::Escalate(_)
    ));
    assert!(matches!(
        table_answer("gemini", &permission_dialog, &ws()),
        Answer::Escalate(_)
    ));

    let trust_dialog = Dialog {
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
        gemini.dialog_answer(&trust_dialog, &ws()),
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

    // Gemini-specific hard blocks resolve through the driver's table.
    assert_eq!(
        gemini.hard_block(
            "Error: Please set the GEMINI_API_KEY environment variable",
            &[]
        ),
        Some("login required")
    );
    assert_eq!(
        hard_block_for(Some("gemini"), "429 RESOURCE_EXHAUSTED for model", &[]),
        Some("quota reached")
    );
    assert_eq!(
        gemini.hard_block("Rate limit exceeded, retry later", &[]),
        Some("rate limit")
    );
    assert_eq!(
        gemini.hard_block("everything fine at the prompt", &[]),
        None
    );

    // Startup refusal needles.
    let why = gemini
        .start_refusal("Error: When using Gemini API, you must specify the GEMINI_API_KEY environment variable.")
        .expect("refused");
    assert!(why.contains("gemini refused to start"), "{why}");
    assert!(why.contains("GEMINI_API_KEY"), "{why}");
    assert!(gemini.start_refusal("Ready.\n> ").is_none());
}

#[test]
fn start_command_accepts_gemini_through_the_registry_allowlist() {
    let json =
        r#"{"type":"start","engine":"gemini","prompt":"do the work","parent_session_id":null}"#;
    let action: CommandAction = serde_json::from_str(json).expect("gemini start parses");
    match &action {
        CommandAction::Start { engine, prompt, .. } => {
            assert_eq!(engine, "gemini");
            assert_eq!(prompt, "do the work");
        }
        other => panic!("expected Start, got {other:?}"),
    }
    // The action round-trips byte-for-byte (parent_session_id serializes null).
    assert_eq!(serde_json::to_string(&action).expect("serialize"), json);

    // A start naming no engine still defaults to Claude Code.
    let defaulted: CommandAction =
        serde_json::from_str(r#"{"type":"start","prompt":"x"}"#).expect("default start parses");
    assert!(matches!(
        defaulted,
        CommandAction::Start { ref engine, .. } if engine == "claude"
    ));

    // An unknown engine still does not parse, and the error names the registry.
    let error = serde_json::from_str::<CommandAction>(
        r#"{"type":"start","engine":"geminix","prompt":"x"}"#,
    )
    .expect_err("unknown engine rejected");
    let text = error.to_string();
    assert!(text.contains("unknown engine geminix"), "{text}");
    assert!(text.contains("gemini"), "{text}");
}

#[test]
fn version_helper_parses_cli_output_and_claims_no_live_tested_minor_yet() {
    assert_eq!(
        GeminiDriver::version("gemini-cli 0.32.0\n").as_deref(),
        Some("0.32.0")
    );
    assert_eq!(GeminiDriver::version("0.32.0").as_deref(), Some("0.32.0"));
    assert_eq!(
        GeminiDriver::version("gemini version v1.2.3 (abc)").as_deref(),
        Some("1.2.3")
    );
    assert_eq!(GeminiDriver::version("no version here"), None);
    // Registration slice: no live-verified major.minor is claimed.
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

    let gemini = driver(GEMINI_ID).unwrap();
    assert_eq!(gemini.spec().id, GEMINI_SPEC.id);
    assert_eq!(
        hard_block_for(Some("gemini"), "quota exceeded", &[]),
        Some("quota reached")
    );
    assert_eq!(
        hard_block_for(None, "Please run /login", &[]),
        Some("login required")
    );
}
