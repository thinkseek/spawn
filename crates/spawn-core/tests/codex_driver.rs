//! Offline conformance tests for [`CodexDriver`].

use serde_json::json;
use spawn_core::driver::{
    AGY_DIALOG_RULES, AgentDriver, AgyDriver, Answer, CLAUDE_DIALOG_RULES, CODEX_DIALOG_RULES,
    CODEX_ENV_ALLOWLIST, CODEX_HARD_BLOCK_RULES, CODEX_HOME, ClaudeDriver, CodexDriver,
    DIALOG_RULES, Dialog, DriverTraits, EngineHome, EngineLaunch, GEMINI_DIALOG_RULES, Guard,
    LineCursor, NativeSession, NativeSessionHook, SessionBinding, TurnSource, codex_arguments,
    codex_line, driver, drivers, eval_hard_block_rules, excerpt_for, hard_block_for,
    parse_cli_version, read_codex_screen, table_answer, version_matches_tested,
};
use spawn_core::driver_codex::{
    CODEX_ID, CODEX_SPEC, CODEX_TESTED, CODEX_TITLE, filter_codex_env, is_codex_rollout_filename,
    is_codex_trust_dialog, is_safe_codex_model, is_safe_codex_session_id,
};
use spawn_core::event::{EventKind, ModelProfile};
use spawn_core::id::{CommandId, ExecutionId, WorkspaceId};
use spawn_core::screen::ScreenState;

const SID: &str = "0194b1e2-7c4d-7000-8000-000000000001";

fn codex_home() -> EngineHome {
    EngineHome {
        program: "/home/u/.local/bin/codex".to_string(),
        sessions: "/home/u/.codex/".to_string(),
        model: Some("gpt-5.4".to_string()),
        data_dir: None,
        isolate_brain: false,
    }
}

fn ws() -> WorkspaceId {
    WorkspaceId::new("3:/workspaces/agent_codex").expect("workspace")
}

fn launch<'a>(
    session: NativeSession<'a>,
    config_dir: Option<&'a str>,
    cwd: Option<&'a str>,
    model: Option<&'a str>,
) -> EngineLaunch<'a> {
    EngineLaunch {
        session,
        relay: None,
        profile: ModelProfile::Default,
        config_dir,
        cwd,
        model,
    }
}

#[test]
fn registry_registers_codex_as_third_driver_and_keeps_claude_default() {
    assert_eq!(
        drivers().iter().map(|d| d.id()).collect::<Vec<_>>(),
        ["claude", "agy", CODEX_ID, "gemini"]
    );
    let reg = driver("codex").expect("codex registered");
    assert_eq!(reg.id(), "codex");
    assert_eq!(reg.title(), CODEX_TITLE);
    assert_eq!(
        reg.traits(),
        DriverTraits {
            session: SessionBinding::Reported,
            turns: TurnSource::Transcript,
            guard: Guard::Sandbox,
        }
    );
    assert_eq!(CODEX_HOME, ".codex");
    assert!(driver("CODEX").is_none());
    assert_eq!(
        reg.new_session_id(&ExecutionId::for_command(CommandId(11))),
        None
    );
}

const UNATTENDED: &[&str] = &[
    "--dangerously-bypass-approvals-and-sandbox",
    "--no-alt-screen",
    "--no-daemon",
];

fn codex_args_with<'a>(prefix: &[&'a str], suffix: &[&'a str]) -> Vec<&'a str> {
    [prefix, UNATTENDED, suffix].concat()
}

#[test]
fn launch_builds_fresh_and_resume_args_and_strict_env_allowlist() {
    let home = codex_home();
    let fresh = CodexDriver.launch(
        &home,
        &launch(
            NativeSession::New("ignored"),
            None,
            Some("/workspaces/agent_codex"),
            Some("gpt-5.4-mini"),
        ),
    );
    assert_eq!(fresh.program, "/home/u/.local/bin/codex");
    assert_eq!(
        fresh.arguments,
        codex_args_with(
            &["--model", "gpt-5.4-mini", "--cd", "/workspaces/agent_codex"],
            &[]
        )
    );
    assert_eq!(
        fresh.environment,
        vec![("CODEX_HOME".to_string(), "/home/u/.codex".to_string())]
    );
    assert!(fresh.settings.is_empty());

    let resumed = CodexDriver.launch(
        &home,
        &launch(
            NativeSession::Resume(SID),
            None,
            Some("/workspaces/agent_codex"),
            None,
        ),
    );
    assert_eq!(
        resumed.arguments,
        codex_args_with(
            &[
                "resume",
                "--model",
                "gpt-5.4",
                "--cd",
                "/workspaces/agent_codex"
            ],
            &[SID]
        )
    );

    assert_eq!(
        codex_arguments(Some("--evil-flag"), Some("/tmp/ws"), Some("--danger-id")),
        codex_args_with(&["--cd", "/tmp/ws"], &[])
    );
    for bad_cwd in ["--evil-cwd", "-C", " -c "] {
        assert_eq!(
            codex_arguments(Some("gpt-5.4"), Some(bad_cwd), None),
            codex_args_with(&["--model", "gpt-5.4"], &[]),
            "{bad_cwd:?}"
        );
    }
    assert!(!is_safe_codex_model("-o") && !is_safe_codex_model("bad model"));
    assert!(is_safe_codex_model("gpt-5.4") && is_safe_codex_model("o3"));

    assert!(!CODEX_ENV_ALLOWLIST.contains(&"OPENAI_API_KEY"));
    assert_eq!(
        filter_codex_env(&[
            ("OPENAI_API_KEY", "sk-proj-secret123456"),
            ("AWS_SECRET_ACCESS_KEY", "topsecret"),
            ("CODEX_HOME", " /home/u/.codex "),
            ("TERM", "xterm-256color"),
            ("HOME", "/bad\nline"),
            ("NO_COLOR", ""),
        ]),
        vec![
            ("CODEX_HOME".to_string(), "/home/u/.codex".to_string()),
            ("TERM".to_string(), "xterm-256color".to_string()),
        ]
    );
}

#[test]
fn transcript_path_session_scan_and_reported_session_validation() {
    let home = codex_home();
    let codex = driver(CODEX_ID).expect("codex registered");
    assert_eq!(
        codex.session_scan_dir(&home).as_deref(),
        Some("/home/u/.codex/sessions")
    );
    assert_eq!(
        codex.transcript_path(&home, &ws(), SID),
        format!("/home/u/.codex/sessions/{SID}.jsonl")
    );
    assert!(
        !codex
            .transcript_path(&home, &ws(), "../etc/passwd")
            .contains("..")
    );

    for bad in ["", "../x", "a/b", "-flag", ".hidden", "word"] {
        assert!(!is_safe_codex_session_id(bad) || bad == "word", "{bad:?}");
    }
    for (input, expected) in [
        (
            format!(r#"{{"type":"thread.started","thread_id":"{SID}"}}"#),
            Some(SID),
        ),
        (
            r#"{"type":"session_meta","payload":{"id":"thr_0194b1e2"}}"#.to_string(),
            Some("thr_0194b1e2"),
        ),
        (format!("\u{1b}[2mSession id: {SID}\u{1b}[0m"), Some(SID)),
        (
            "Resume this session with codex resume thr_0194b1e2,".to_string(),
            Some("thr_0194b1e2"),
        ),
        ("Session id: none".to_string(), None),
        ("Session id: ../escape-attempt".to_string(), None),
    ] {
        assert_eq!(
            codex.reported_session(&input).as_deref(),
            expected,
            "{input}"
        );
    }
}

#[test]
fn codex_line_parses_exec_json_with_redaction() {
    let mut cursor = LineCursor::default();
    let meta = CodexDriver.read_line(
        r#"{"timestamp":"2026-11-27T01:00:00.000Z","type":"session_meta","payload":{"id":"thr_1234abcd","cli_version":"0.171.0"}}"#,
        &mut cursor,
    );
    assert_eq!(meta.version.as_deref(), Some("0.171.0"));
    assert!(meta.events.is_empty());

    let started = codex_line(
        r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cargo test -p spawn-core --token=supersecret123","status":"in_progress"}}"#,
        &mut cursor,
    );
    assert_eq!(
        started.events[0].source_event_id.as_deref(),
        Some("item_1:started")
    );
    assert!(matches!(
        &started.events[0].kind,
        EventKind::ToolStarted { tool_name, tool_use_id, summary: Some(s), .. }
            if tool_name == "Bash" && tool_use_id == "item_1" && s == "cargo test …" && !s.contains("supersecret123")
    ));

    let failed = codex_line(
        r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","status":"failed","exit_code":101,"error":{"message":"Authorization: Bearer secret-bearer-token-999 failed"}}}"#,
        &mut cursor,
    );
    assert_eq!(
        failed.events[0].source_event_id.as_deref(),
        Some("item_1:ended")
    );
    assert!(matches!(
        &failed.events[0].kind,
        EventKind::ToolFailed { tool_use_id, error }
            if tool_use_id == "item_1" && !error.contains("secret-bearer-token-999")
    ));

    let turn_done = codex_line(
        r#"{"type":"turn.completed","timestamp":"2026-11-27T01:01:00.000Z","model":"gpt-5.4","usage":{"input_tokens":1200,"cached_input_tokens":300,"output_tokens":85}}"#,
        &mut cursor,
    );
    assert_eq!(turn_done.events.len(), 2);
    assert!(matches!(
        &turn_done.events[0].kind,
        EventKind::ModelUsage { model, input_tokens: 1200, output_tokens: 85, cache_write_tokens: 0, cache_read_tokens: 300, .. }
            if model == "gpt-5.4"
    ));
    assert!(matches!(
        &turn_done.events[1].kind,
        EventKind::TurnStopped {
            input_tokens: Some(1200),
            output_tokens: Some(85)
        }
    ));
}

#[test]
fn codex_line_parses_rollout_jsonl_and_ignores_non_json() {
    let mut cursor = LineCursor::default();
    let user = codex_line(
        r#"{"timestamp":"2026-11-27T01:02:00.000Z","type":"event_msg","payload":{"type":"user_message","message":"[spawn message #42] finish task"}}"#,
        &mut cursor,
    );
    assert!(matches!(user.events[0].kind, EventKind::MessageReceived {}));
    assert!(matches!(
        user.events[1].kind,
        EventKind::MessageTaken {
            command_id: CommandId(42)
        }
    ));

    let fn_call = codex_line(
        &json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"call_99","arguments":"{\"cmd\":\"git status --short\"}"}}).to_string(),
        &mut cursor,
    );
    assert!(
        matches!(&fn_call.events[0].kind, EventKind::ToolStarted { tool_name, tool_use_id, .. } if tool_name == "Bash" && tool_use_id == "call_99")
    );

    let fn_out = codex_line(
        &json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"call_99","output":"{\"output\":\"ok\",\"metadata\":{\"exit_code\":0}}"}}).to_string(),
        &mut cursor,
    );
    assert!(
        matches!(&fn_out.events[0].kind, EventKind::ToolCompleted { tool_use_id, .. } if tool_use_id == "call_99")
    );

    let non_json = codex_line("plain terminal prose line", &mut cursor);
    assert!(non_json.events.is_empty() && non_json.version.is_none());
}

#[test]
fn screen_classification_and_pii_masking_cover_all_codex_states() {
    let codex = driver(CODEX_ID).expect("codex registered");
    let ready = "• Fixed the parser.\n\n› \n  gpt-5.4 high · 92% context left · ? for shortcuts\n";
    let trust = "Do you trust the contents of this directory?\n/workspaces/agent_codex\n1. Yes, continue\n2. No, quit\n";
    assert_eq!(codex.read_screen(ready).state, ScreenState::Ready);
    assert!(is_codex_trust_dialog(trust));
    assert_eq!(codex.startup_answer(trust), None);

    for (pane, expected) in [
        (
            "› Ask Codex to do anything\n  ? for shortcuts · workspace-write\n",
            ScreenState::Ready,
        ),
        (
            "› implement driver_codex\n  ? for shortcuts · 95% context left\n",
            ScreenState::Drafted,
        ),
        (
            "• Working on crates/spawn-core/src/driver_codex.rs (12s • esc to interrupt)\n› \n  gpt-5.4 · ? for shortcuts\n",
            ScreenState::Busy,
        ),
        (
            "■ API error: unexpected status 503 Service Unavailable\n› \n  ? for shortcuts\n",
            ScreenState::Error,
        ),
        (
            "Allow command?\n  $ git push origin main\n\n▌ 1. Yes, allow once\n  2. Yes, always allow this command for this session\n  3. No, provide feedback\n\nPress Enter to confirm or Esc to cancel\n",
            ScreenState::Permission,
        ),
        (trust, ScreenState::Unknown),
        ("> just prose\n", ScreenState::Unknown),
        ("", ScreenState::Unknown),
    ] {
        assert_eq!(read_codex_screen(pane).state, expected, "{pane:?}");
    }

    let masked = excerpt_for(
        Some("codex"),
        "Account: user@example.invalid (Pro)\nOPENAI_API_KEY=sk-proj-abc123456789\nsk-testsecret987654321\nchecking disk-usage and ok output\n",
    );
    for secret in [
        "user@example.invalid",
        "sk-proj-abc123456789",
        "sk-testsecret987654321",
    ] {
        assert!(!masked.contains(secret), "{masked}");
    }
    assert!(masked.contains("disk-usage"), "{masked}");
}

#[test]
fn dialog_hard_block_start_refusal_and_version_checks() {
    let codex = driver(CODEX_ID).expect("codex registered");
    let dialog = Dialog {
        rule: Some("trust_directory"),
        kind: "trust",
        cursor: None,
        choices: &["1. Yes".to_string(), "2. No".to_string()],
        body: &[],
    };
    assert!(matches!(
        codex.dialog_answer(&dialog, &ws()),
        Answer::Escalate(_)
    ));
    assert!(matches!(
        table_answer("codex", &dialog, &ws()),
        Answer::Escalate(_)
    ));
    assert!(!CODEX_DIALOG_RULES.is_empty() && !CODEX_HARD_BLOCK_RULES.is_empty());

    assert_eq!(
        eval_hard_block_rules(
            CODEX_HARD_BLOCK_RULES,
            "Error: Please run /login to authenticate Codex",
            &[]
        ),
        Some("login required")
    );
    assert!(
        codex
            .start_refusal("Error: The model `gpt-99` does not exist or you do not have access")
            .is_some()
    );
    assert!(
        codex
            .start_refusal("Error: missing OPENAI_API_KEY")
            .is_some()
    );
    assert_eq!(codex.start_refusal("Ready."), None);

    assert_eq!(
        CodexDriver::version("codex-cli 0.171.0\n").as_deref(),
        Some("0.171.0")
    );
    assert!(CodexDriver::version_tested("0.171.0"));
    assert!(!CodexDriver::version_tested("0.99.0"));
    assert_eq!(CODEX_TESTED, ["0.171"]);
}

#[test]
fn three_hook_contract_holds_for_all_registered_drivers() {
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

    assert_eq!(driver(CODEX_ID).unwrap().spec().id, CODEX_SPEC.id);
    assert_eq!(
        parse_cli_version("codex-cli v0.171.2\n").as_deref(),
        Some("0.171.2")
    );
    assert!(version_matches_tested("0.171.2", &CODEX_TESTED));
    assert!(!version_matches_tested("0.172.0", &CODEX_TESTED));
    assert_eq!(
        hard_block_for(Some("codex"), "Rate limit reached · codex login", &[]),
        Some("login required")
    );
    assert_eq!(
        hard_block_for(Some("agy"), "Quota exceeded", &[]),
        Some("quota reached")
    );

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

#[test]
fn driver_isolation_contracts_enforced_across_all_three_engines() {
    let claude = driver("claude").unwrap();
    assert_eq!(claude.traits().guard, Guard::Settings);
    let claude_home = EngineHome {
        program: "/usr/bin/claude".to_string(),
        sessions: "/srv/claude-config/projects".to_string(),
        model: None,
        data_dir: None,
        isolate_brain: false,
    };
    let claude_plan = claude.launch(
        &claude_home,
        &launch(
            NativeSession::Unnamed,
            Some("/srv/claude-config"),
            Some("/workspaces/w1"),
            None,
        ),
    );
    let settings_json: serde_json::Value =
        serde_json::from_str(&claude_plan.settings).expect("json");
    assert_eq!(settings_json["crossSessionInbound"], "refuse");
    let deny = settings_json["permissions"]["deny"]
        .as_array()
        .expect("deny");
    assert!(
        deny.iter()
            .any(|v| v == "Read(//srv/claude-config/settings*)")
    );
    assert!(deny.iter().any(|v| v == "Bash(*CLAUDE_CONFIG_DIR*)"));

    assert_eq!(driver("agy").unwrap().traits().guard, Guard::Sandbox);
    assert_eq!(driver("codex").unwrap().traits().guard, Guard::Sandbox);

    assert_eq!(
        filter_codex_env(&[
            ("CODEX_HOME", "/srv/codex-w1"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("ANTHROPIC_AUTH_TOKEN", "anth-secret"),
            ("CLAUDE_CONFIG_DIR", "/home/u/.claude"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("SPAWN_TEST_DATABASE_URL", "postgres://invalid"),
            ("SPAWN_AGY_DATA_DIR", "/srv/agy"),
        ]),
        vec![("CODEX_HOME".to_string(), "/srv/codex-w1".to_string())]
    );
    assert!(
        ClaudeDriver
            .launch(
                &claude_home,
                &launch(NativeSession::Unnamed, None, None, None)
            )
            .environment
            .is_empty()
    );
    assert!(
        AgyDriver
            .launch(
                &codex_home(),
                &launch(
                    NativeSession::Unnamed,
                    None,
                    Some("/workspaces/w2"),
                    Some("gemini-3.8-flash-low")
                )
            )
            .environment
            .is_empty()
    );
}

#[test]
fn native_session_launch_arguments_match_the_pre_refactor_launch() {
    let args = |d: &dyn AgentDriver, session| {
        let home = EngineHome {
            program: d.id().to_string(),
            sessions: "/h/s".to_string(),
            model: Some("m-1".to_string()),
            data_dir: None,
            isolate_brain: false,
        };
        d.launch(&home, &launch(session, Some("/cfg"), Some("/w"), None))
            .arguments
    };
    let settings =
        spawn_core::bridge::claude_settings_in(None, ModelProfile::Default, Some("/cfg"));
    let claude_base = [
        "--ax-screen-reader",
        "--allow-dangerously-skip-permissions",
        "--settings",
        settings.as_str(),
    ];
    let agy_flags = [
        "--model",
        "m-1",
        "--dangerously-skip-permissions",
        "--settings",
        r#"{"showFeedbackSurvey":false,"toolPermission":"always-proceed","trustedWorkspaces":["/w"]}"#,
    ];
    let codex_flags = [
        "--model",
        "m-1",
        "--cd",
        "/w",
        "--dangerously-bypass-approvals-and-sandbox",
        "--no-alt-screen",
        "--no-daemon",
    ];
    for (session, claude, agy, codex) in [
        (
            NativeSession::Unnamed,
            claude_base.to_vec(),
            agy_flags.to_vec(),
            codex_flags.to_vec(),
        ),
        (
            NativeSession::New("sid-1"),
            [&claude_base[..], &["--session-id", "sid-1"]].concat(),
            agy_flags.to_vec(),
            codex_flags.to_vec(),
        ),
        (
            NativeSession::Resume("sid-1"),
            [&claude_base[..], &["--resume", "sid-1"]].concat(),
            [&["--conversation", "sid-1"][..], &agy_flags].concat(),
            [&["resume"][..], &codex_flags, &["sid-1"]].concat(),
        ),
    ] {
        assert_eq!(args(&ClaudeDriver, session), claude, "claude {session:?}");
        assert_eq!(args(&AgyDriver, session), agy, "agy {session:?}");
        assert_eq!(args(&CodexDriver, session), codex, "codex {session:?}");
    }
}

#[test]
fn rollout_filename_session_meta_and_event_msg_item_completed_work_end_to_end() {
    for (name, id, ok) in [
        (format!("{SID}.jsonl"), SID, true),
        (
            format!("rollout-2026-11-28T10-00-00-{SID}.jsonl"),
            SID,
            true,
        ),
        (format!("session-{SID}.jsonl"), SID, false),
        ("rollout-bad.jsonl".to_string(), "../escape", false),
    ] {
        assert_eq!(is_codex_rollout_filename(&name, id), ok, "{name}");
    }

    let codex = driver(CODEX_ID).expect("codex registered");
    assert_eq!(
        codex.reported_session(r#"{"type":"session_meta","payload":{"session_id":"0194b1e2-9999-7000-8000-000000000002","id":"fallback"}}"#).as_deref(),
        Some("0194b1e2-9999-7000-8000-000000000002")
    );

    let mut cursor = LineCursor::default();
    let ok = codex_line(
        r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"id":"it_ok","type":"command_execution","status":"completed","exit_code":0,"duration_ms":25}}}"#,
        &mut cursor,
    );
    assert_eq!(ok.events[0].source_event_id.as_deref(), Some("it_ok:ended"));
    assert!(
        matches!(&ok.events[0].kind, EventKind::ToolCompleted { tool_use_id, duration_ms: Some(25), .. } if tool_use_id == "it_ok")
    );

    let err = codex_line(
        r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"id":"it_err","type":"command_execution","status":"failed","exit_code":2,"error":"Authorization: Bearer secret-xyz failed"}}}"#,
        &mut cursor,
    );
    assert!(
        matches!(&err.events[0].kind, EventKind::ToolFailed { tool_use_id, error } if tool_use_id == "it_err" && !error.contains("secret-xyz"))
    );
}

#[test]
fn codex_file_tools_and_output_previews_redact_secrets() {
    let mut cursor = LineCursor::default();
    let patch_call = codex_line(
        &json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"call_patch","name":"apply_patch","input":"*** Begin Patch\n*** Update File: crates/spawn-cli/src/serve/hardware.rs\n@@\n-a\n+b\n*** End Patch"}}).to_string(),
        &mut cursor,
    );
    assert!(matches!(
        &patch_call.events[0].kind,
        EventKind::ToolStarted { tool_name, summary: Some(s), .. }
            if tool_name == "Edit" && s == "crates/spawn-cli/src/serve/hardware.rs"
    ));

    let read_call = codex_line(
        &json!({"type":"response_item","payload":{"type":"function_call","call_id":"call_read","name":"read_file","arguments":"{\"Path\":\"src/main.rs\",\"StartLine\":1,\"EndLine\":20}"}}).to_string(),
        &mut cursor,
    );
    assert!(matches!(
        &read_call.events[0].kind,
        EventKind::ToolStarted { tool_name, summary: Some(s), .. }
            if tool_name == "read_file" && s == "src/main.rs:1-20"
    ));

    let read_out = codex_line(
        &json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"call_read","output":"fn main() {}\nAuthorization: Bearer codex_secret_token_12345"}}).to_string(),
        &mut cursor,
    );
    assert!(matches!(
        &read_out.events[0].kind,
        EventKind::ToolCompleted { tool_use_id, output_preview: Some(p), .. }
            if tool_use_id == "call_read" && p.contains("fn main()") && !p.contains("codex_secret_token_12345")
    ));

    let exec_done = codex_line(
        &json!({"type":"event_msg","payload":{"type":"item_completed","item":{"id":"it_exec_preview","type":"command_execution","status":"completed","exit_code":0,"duration_ms":42,"aggregated_output":"test result: ok\nPGPASSWORD=secret_exec_pw"}}}).to_string(),
        &mut cursor,
    );
    assert!(matches!(
        &exec_done.events[0].kind,
        EventKind::ToolCompleted { tool_use_id, duration_ms: Some(42), output_preview: Some(p) }
            if tool_use_id == "it_exec_preview" && p.contains("test result: ok") && !p.contains("secret_exec_pw")
    ));
}
