//! Google Gemini CLI driver (`gemini`), interactive in a terminal under Herdr

use serde_json::Value;

use crate::command::is_model_label;
use crate::driver::{
    AgentDriver, DialogRule, DriverSpec, DriverTraits, EngineHome, EngineLaunch, Guard,
    HardBlockRule, LaunchPlan, LineCursor, LineFacts, MAX_EVIDENCE_CHARS, NativeSessionHook,
    RuleMatch, ScreenSpec, SessionBinding, StartRefusalRule, TailScreenDetector, TurnSource,
    clean_error, driver_scan_dir, driver_transcript_path, filter_env_allowlist, find_footer_prompt,
    has_braille_spinner, has_key_assignment, has_prefixed_token, is_safe_driver_session_id, keyed,
    mask_pane_lines, parse_cli_version, push_model_usage, push_tool_started,
    push_user_message_events, reported_plain_session, tail_non_empty_lines, tool_end_event,
    version_matches_tested,
};
use crate::event::EventKind;
use crate::id::WorkspaceId;
use crate::ingest::{Normalized, output_preview_of, utc_ms};
use crate::screen::ScreenReading;
use crate::server_error::fnv1a64;

/// Wire identifier for the Gemini CLI driver.
pub const GEMINI_ID: &str = "gemini";

/// Human-readable title for the Gemini CLI driver.
pub const GEMINI_TITLE: &str = "Gemini CLI";

/// Default Gemini home directory relative to `$HOME` (`SPAWN_GEMINI_HOME`
pub const GEMINI_HOME: &str = ".gemini";

/// Gemini CLI `major.minor` releases Spawn's parser and screen rules were
pub const GEMINI_TESTED: &[&str] = &[];

/// Explicit non-secret environment variable allowlist forwarded to Gemini
pub const GEMINI_ENV_ALLOWLIST: &[&str] = &[
    "HOME", "PATH", "TERM", "LANG", "LC_ALL", "NO_COLOR", "TMPDIR",
];

/// Declarative dialog rules for Gemini (`#383`). All rows currently
pub const GEMINI_DIALOG_RULES: &[DialogRule] = &[
    DialogRule::uncaptured(GEMINI_ID, RuleMatch::Exact("folder_trust"), Some("trust")),
    DialogRule::uncaptured(
        GEMINI_ID,
        RuleMatch::Exact("tool_confirmation"),
        Some("permission"),
    ),
    DialogRule::uncaptured(GEMINI_ID, RuleMatch::Exact("permission_prompt"), None),
    DialogRule::uncaptured(
        GEMINI_ID,
        RuleMatch::Exact("loop_detection"),
        Some("confirm"),
    ),
];

/// Declarative hard-block tail rules evaluated on Gemini panes (`#383`).
pub const GEMINI_HARD_BLOCK_RULES: &[HardBlockRule] = &[
    HardBlockRule::new("please run /login", "login required"),
    HardBlockRule::new("login required", "login required"),
    HardBlockRule::new("not logged in", "login required"),
    HardBlockRule::new("gemini_api_key", "login required"),
    HardBlockRule::new("api_key_invalid", "login required"),
    HardBlockRule::new("api key not valid", "login required"),
    HardBlockRule::new("invalid api key", "login required"),
    HardBlockRule::new("oauth token has expired", "login expired"),
    HardBlockRule::new("authentication_error", "login expired"),
    HardBlockRule::new("invalid_grant", "login expired"),
    HardBlockRule::new("rate limit reached", "rate limit"),
    HardBlockRule::new("rate limit exceeded", "rate limit"),
    HardBlockRule::new("rate_limit_error", "rate limit"),
    HardBlockRule::new("rate_limit_exceeded", "rate limit"),
    HardBlockRule::new("too many requests", "rate limit"),
    HardBlockRule::new("usage limit reached", "quota reached"),
    HardBlockRule::new("quota exceeded", "quota reached"),
    HardBlockRule::new("exceeded your quota", "quota reached"),
    HardBlockRule::new("resource_exhausted", "quota reached"),
    HardBlockRule::new("resource has been exhausted", "quota reached"),
    HardBlockRule::new("update required", "update required"),
    HardBlockRule::new("please update to continue", "update required"),
];

const GEMINI_START_REFUSALS: [&str; 6] = [
    "must specify the gemini_api_key",
    "api key not valid",
    "model_not_found",
    "model is not supported",
    "unknown model",
    "invalid model",
];

const GEMINI_PLACEHOLDERS: [&str; 3] = [
    "type your message or @path/to/file",
    "type your message",
    "ask gemini",
];

const GEMINI_FOOTER_HINTS: [&str; 6] = [
    "% used",
    "context",
    "gemini-",
    "no sandbox",
    "all tools",
    "current process",
];

/// Gemini CLI driver registered alongside Claude Code, agy and Codex.
#[derive(Debug, Clone, Copy, Default)]
pub struct GeminiDriver;

/// Validate that `native` is safe to embed in paths and CLI resume arguments.
#[must_use]
pub fn is_safe_gemini_session_id(native: &str) -> bool {
    is_safe_driver_session_id(native)
}

/// Validate that `model` is a safe Gemini model identifier for `--model`.
#[must_use]
pub fn is_safe_gemini_model(model: &str) -> bool {
    is_model_label(model.trim())
}

/// Filter `(key, value)` environment pairs to [`GEMINI_ENV_ALLOWLIST`],
pub fn filter_gemini_env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    filter_env_allowlist(pairs, GEMINI_ENV_ALLOWLIST)
}

/// Build safe CLI arguments for the interactive Gemini CLI.
pub fn gemini_arguments(model: Option<&str>, resume: Option<&str>) -> Vec<String> {
    let mut arguments = Vec::new();
    if let Some(id) = resume
        .map(str::trim)
        .filter(|id| is_safe_gemini_session_id(id))
    {
        arguments.extend(["--resume".to_string(), id.to_string()]);
    }
    if let Some(label) = model.map(str::trim).filter(|m| is_safe_gemini_model(m)) {
        arguments.extend(["--model".to_string(), label.to_string()]);
    }
    arguments.extend([
        "--approval-mode".to_string(),
        "yolo".to_string(),
        "--skip-trust".to_string(),
    ]);
    arguments
}

fn gemini_launch_environment(home: &EngineHome) -> Vec<(String, String)> {
    let Some(parent) = home
        .sessions
        .trim()
        .trim_end_matches('/')
        .strip_suffix("/.gemini")
        .map(|p| p.trim_end_matches('/'))
        .filter(|p| !p.is_empty() && p.starts_with('/'))
    else {
        return Vec::new();
    };
    filter_gemini_env(&[("HOME", parent)])
}

fn gemini_transcript_for(
    home: &EngineHome,
    _workspace: &WorkspaceId,
    _worker_id: Option<&str>,
    native: &str,
) -> String {
    driver_transcript_path(home, "tmp/chats", native)
}

fn gemini_scan_dir_for(home: &EngineHome, _worker_id: Option<&str>) -> Option<String> {
    driver_scan_dir(home, "tmp")
}

/// Whether `name` is a Gemini chat session file belonging to session `native`.
#[must_use]
pub fn is_gemini_chat_filename(name: &str, native: &str) -> bool {
    if !is_safe_gemini_session_id(native) {
        return false;
    }
    let short: String = native.chars().take(8).collect();
    name == format!("{native}.jsonl")
        || (name.starts_with("session-") && name.ends_with(&format!("-{short}.jsonl")))
}

/// Declarative specification for [`GeminiDriver`].
pub const GEMINI_SPEC: DriverSpec = DriverSpec {
    id: GEMINI_ID,
    title: GEMINI_TITLE,
    traits: DriverTraits {
        session: SessionBinding::Reported,
        turns: TurnSource::Transcript,
        guard: Guard::Sandbox,
    },
    tested_versions: GEMINI_TESTED,
    screen: ScreenSpec {
        read_screen: read_gemini_screen,
        startup_dialog: None,
        excerpt_mask: Some(mask_gemini_pane),
        start_refusal: StartRefusalRule::TailNeedles {
            needles: &GEMINI_START_REFUSALS,
            prefix: "gemini refused to start",
            max_chars: MAX_EVIDENCE_CHARS,
        },
        dialog_rules: GEMINI_DIALOG_RULES,
        hard_block_rules: GEMINI_HARD_BLOCK_RULES,
    },
};

impl AgentDriver for GeminiDriver {
    fn spec(&self) -> &'static DriverSpec {
        &GEMINI_SPEC
    }

    fn launch(&self, home: &EngineHome, launch: &EngineLaunch<'_>) -> LaunchPlan {
        LaunchPlan {
            program: home.program.clone(),
            arguments: gemini_arguments(
                launch.model.or(home.model.as_deref()),
                launch.session.resumed(),
            ),
            environment: gemini_launch_environment(home),
            settings: String::new(),
        }
    }

    fn read_line(&self, line: &str, cursor: &mut LineCursor) -> LineFacts {
        gemini_line(line, cursor)
    }

    fn session_binding(&self) -> NativeSessionHook {
        NativeSessionHook::Reported {
            transcript_path: gemini_transcript_for,
            reported_session: reported_session_from_line,
            scan_dir: gemini_scan_dir_for,
        }
    }
}

impl GeminiDriver {
    /// Parse a version from `gemini --version` output (a bare `0.32.0`, or a
    #[must_use]
    pub fn version(answer: &str) -> Option<String> {
        parse_cli_version(answer)
    }

    /// Whether `version`'s `major.minor` is one Spawn was checked against
    #[must_use]
    pub fn version_tested(version: &str) -> bool {
        version_matches_tested(version, GEMINI_TESTED)
    }
}

fn reported_session_from_line(line: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
        let json_id = if value.get("type").and_then(Value::as_str) == Some("init") {
            value.get("session_id").and_then(Value::as_str)
        } else {
            None
        }
        .or_else(|| value.get("sessionId").and_then(Value::as_str))
        .or_else(|| {
            (value.get("response").is_some()
                || value.get("stats").is_some()
                || value.get("error").is_some())
            .then(|| value.get("session_id").and_then(Value::as_str))
            .flatten()
        });
        if let Some(id) = json_id {
            return is_safe_gemini_session_id(id).then(|| id.to_string());
        }
    }
    reported_plain_session(line, &["session id:", "session-id:", "gemini --resume "])
}

/// Parse one Gemini transcript/stream line into normalized Spawn domain
pub fn gemini_line(line: &str, cursor: &mut LineCursor) -> LineFacts {
    cursor.lines = cursor.lines.saturating_add(1);
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return LineFacts::default();
    };
    let line_key = format!("gemini:{}:{:016x}", cursor.lines, fnv1a64(line));
    let mut facts = LineFacts::default();

    if value.get("content").is_some()
        && matches!(
            value.get("type").and_then(Value::as_str),
            Some("user" | "gemini" | "info" | "error" | "warning")
        )
    {
        parse_chat_message(&value, &line_key, &mut facts.events);
    } else if let Some(kind) = value.get("type").and_then(Value::as_str) {
        match kind {
            "message" if value.get("role").and_then(Value::as_str) == Some("user") => {
                push_user_message_events(
                    value.get("content").and_then(Value::as_str).unwrap_or(""),
                    &line_key,
                    &mut facts.events,
                );
            }
            "tool_use" => parse_stream_tool_use(&value, &mut facts.events),
            "tool_result" => parse_stream_tool_result(&value, &mut facts.events),
            "error" if value.get("severity").and_then(Value::as_str) == Some("error") => {
                let raw = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("gemini stream error");
                facts.events.push(keyed(
                    EventKind::TurnFailed {
                        error: clean_error(raw),
                        status: None,
                        error_kind: Some("gemini_error".to_string()),
                    },
                    format!("{line_key}:error"),
                ));
            }
            "result" => {
                if value.get("status").and_then(Value::as_str) == Some("error")
                    && let Some(raw) = value.pointer("/error/message").and_then(Value::as_str)
                {
                    facts.events.push(keyed(
                        EventKind::TurnFailed {
                            error: clean_error(raw),
                            status: None,
                            error_kind: value
                                .pointer("/error/type")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        },
                        format!("{line_key}:failed"),
                    ));
                }
                push_stats_and_stop(&value, &line_key, &mut facts.events);
            }
            _ => {}
        }
    } else if value.get("stats").is_some()
        || value.get("response").is_some()
        || value.get("error").is_some()
    {
        if let Some(error) = value.get("error") {
            let raw = error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .unwrap_or("gemini run failed");
            facts.events.push(keyed(
                EventKind::TurnFailed {
                    error: clean_error(raw),
                    status: error.get("code").and_then(Value::as_i64),
                    error_kind: error
                        .get("type")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                },
                format!("{line_key}:failed"),
            ));
        }
        push_stats_and_stop(&value, &line_key, &mut facts.events);
    }

    if value.get("$patch").is_some() {
        parse_patch_record(&value, &mut facts.events);
    }
    facts
}

fn non_empty_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn parse_stream_tool_use(value: &Value, events: &mut Vec<Normalized>) {
    let Some(id) = non_empty_field(value, "tool_id") else {
        return;
    };
    let tool_name =
        normalize_gemini_tool_name(non_empty_field(value, "tool_name").unwrap_or("unknown"));
    push_tool_started(events, tool_name, id, value.get("parameters"));
}

fn parse_stream_tool_result(value: &Value, events: &mut Vec<Normalized>) {
    let Some(id) = non_empty_field(value, "tool_id") else {
        return;
    };
    let failed = value.get("status").and_then(Value::as_str) == Some("error")
        || value.get("error").is_some_and(|e| !e.is_null());
    if failed {
        let raw = value
            .pointer("/error/message")
            .or_else(|| value.get("output"))
            .and_then(Value::as_str)
            .unwrap_or("gemini tool failed");
        events.push(tool_end_event(id, Some(clean_error(raw)), None, None));
    } else {
        events.push(tool_end_event(
            id,
            None,
            None,
            value.get("output").and_then(output_preview_of),
        ));
    }
}

fn push_stats_and_stop(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let stats = value.get("stats");
    if let Some(stats) = stats
        && let Some(at_ms) = value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(utc_ms)
    {
        let u = |k: &str| stats.get(k).and_then(Value::as_u64).unwrap_or(0);
        let model = stats
            .get("models")
            .and_then(Value::as_object)
            .and_then(|models| models.keys().next())
            .map(String::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or(GEMINI_ID);
        push_model_usage(
            events,
            format!("{line_key}:usage"),
            model,
            at_ms,
            u("input_tokens"),
            u("output_tokens"),
            u("cached"),
        );
    }
    let (input, output) = match (
        stats
            .and_then(|s| s.get("input_tokens"))
            .and_then(Value::as_u64),
        stats
            .and_then(|s| s.get("output_tokens"))
            .and_then(Value::as_u64),
    ) {
        (Some(0), Some(0)) => (None, None),
        pair => pair,
    };
    events.push(keyed(
        EventKind::TurnStopped {
            input_tokens: input,
            output_tokens: output,
        },
        format!("{line_key}:stopped"),
    ));
}

fn parse_chat_message(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    match value.get("type").and_then(Value::as_str).unwrap_or("") {
        "user" => {
            push_user_message_events(&extract_part_text(value.get("content")), line_key, events);
        }
        msg_type @ ("error" | "warning") => {
            let text = extract_part_text(value.get("content"));
            if !text.trim().is_empty() {
                events.push(keyed(
                    EventKind::TurnFailed {
                        error: clean_error(&text),
                        status: None,
                        error_kind: Some(format!("gemini_{msg_type}")),
                    },
                    format!("{line_key}:{msg_type}"),
                ));
            }
        }
        "gemini" => {
            let calls = value.get("toolCalls").and_then(Value::as_array);
            if let Some(calls) = calls {
                for call in calls {
                    push_tool_call_record(call, events);
                }
            }
            if let Some(tokens) = value.get("tokens")
                && let Some(at_ms) = value
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(utc_ms)
            {
                let u = |k: &str| tokens.get(k).and_then(Value::as_u64).unwrap_or(0);
                let model = non_empty_field(value, "model").unwrap_or(GEMINI_ID);
                push_model_usage(
                    events,
                    format!("{line_key}:usage"),
                    model,
                    at_ms,
                    u("input"),
                    u("output"),
                    u("cached"),
                );
            }
            if calls.is_none_or(Vec::is_empty) {
                let tokens = value.get("tokens");
                events.push(keyed(
                    EventKind::TurnStopped {
                        input_tokens: tokens.and_then(|t| t.get("input")).and_then(Value::as_u64),
                        output_tokens: tokens.and_then(|t| t.get("output")).and_then(Value::as_u64),
                    },
                    format!("{line_key}:stopped"),
                ));
            }
        }
        _ => {}
    }
}

fn push_tool_call_record(call: &Value, events: &mut Vec<Normalized>) {
    let Some(id) = non_empty_field(call, "id") else {
        return;
    };
    let tool_name = normalize_gemini_tool_name(non_empty_field(call, "name").unwrap_or("unknown"));
    push_tool_started(events, tool_name, id, call.get("args"));
    let status = call.get("status").and_then(Value::as_str);
    let result = call.get("result");
    if !matches!(status, Some("success" | "error" | "cancelled"))
        && result.is_none_or(Value::is_null)
    {
        return;
    }
    let event = match status {
        Some("error") => {
            let raw =
                tool_result_text(result).unwrap_or_else(|| "gemini tool call failed".to_string());
            tool_end_event(id, Some(clean_error(&raw)), None, None)
        }
        Some("cancelled") => tool_end_event(
            id,
            Some("gemini tool call cancelled".to_string()),
            None,
            None,
        ),
        _ => tool_end_event(id, None, None, result.and_then(output_preview_of)),
    };
    events.push(event);
}

fn parse_patch_record(value: &Value, events: &mut Vec<Normalized>) {
    let patch = value.get("$patch").unwrap_or(value);
    let mut patches: Vec<&Value> = patch
        .get("toolCalls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    if let Some(updates) = patch.get("updates").and_then(Value::as_array) {
        patches.extend(
            updates
                .iter()
                .filter_map(|u| u.get("toolCalls").and_then(Value::as_array))
                .flatten(),
        );
    }
    for patch_call in patches {
        let Some(id) = non_empty_field(patch_call, "id") else {
            continue;
        };
        let Some(result) = patch_call.get("result").filter(|r| !r.is_null()) else {
            continue;
        };
        let preview_text = tool_result_text(Some(result));
        let failed = preview_text.as_deref().is_some_and(|text| {
            let lower = text.to_lowercase();
            lower.starts_with("error:")
                || [
                    "\nerror:",
                    "tool execution error",
                    "command failed with exit code",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
        });
        events.push(if failed {
            tool_end_event(
                id,
                Some(clean_error(
                    preview_text.as_deref().unwrap_or("gemini tool failed"),
                )),
                None,
                None,
            )
        } else {
            tool_end_event(id, None, None, output_preview_of(result))
        });
    }
}

fn extract_part_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tool_result_text(result: Option<&Value>) -> Option<String> {
    result
        .map(|value| extract_part_text(Some(value)))
        .filter(|text| !text.trim().is_empty())
}

fn normalize_gemini_tool_name(raw: &str) -> &str {
    match raw {
        "run_shell_command" | "shell" | "bash" | "execute_command" => "Bash",
        "replace" | "edit" => "Edit",
        "glob" => "Glob",
        "google_web_search" | "web_search" | "search_web" => "WebSearch",
        other => other,
    }
}

fn mask_gemini_pane(pane: &str) -> String {
    mask_pane_lines(pane, |line| {
        let lower = line.to_lowercase();
        let bytes = line.as_bytes();
        has_key_assignment(&lower, "gemini_api_key")
            || has_key_assignment(&lower, "google_api_key")
            || has_prefixed_token(bytes, b"AIza", 30)
            || lower.contains("ya29.")
            || has_prefixed_token(bytes, b"sk-", 8)
    })
}

/// Whether the pane tail shows Gemini's folder trust dialog with no input
#[must_use]
pub fn is_gemini_trust_dialog(pane: &str) -> bool {
    let lines = tail_non_empty_lines(pane);
    let text = lines[lines.len().saturating_sub(12)..]
        .join("\n")
        .to_lowercase();
    text.contains("do you trust the files in this folder")
        && ["trust folder", "trust parent folder", "don't trust"]
            .iter()
            .any(|needle| text.contains(needle))
        && find_gemini_prompt(&lines).is_none()
}

/// Read the live Gemini terminal tail deterministically into a
#[must_use]
pub fn read_gemini_screen(pane: &str) -> ScreenReading {
    const DETECTOR: TailScreenDetector = TailScreenDetector {
        mask: mask_gemini_pane,
        permission: detect_permission_prompt,
        trust: is_gemini_trust_dialog,
        busy: is_gemini_busy_line,
        error: is_gemini_error_line,
        prompt: find_gemini_prompt,
        idle_body: is_gemini_idle_body,
    };
    DETECTOR.read(pane)
}

fn detect_permission_prompt(lines: &[String]) -> Option<&str> {
    let bottom = &lines[lines.len().saturating_sub(10)..];
    let joined = bottom.join("\n").to_lowercase();
    let asks = [
        "no, suggest changes",
        "allow for this session",
        "action required",
        "allow gemini",
        "do you want to allow",
    ]
    .iter()
    .any(|needle| joined.contains(needle));
    if joined.contains("allow once") && asks {
        return bottom
            .iter()
            .rev()
            .find(|line| {
                let lower = line.to_lowercase();
                lower.contains("allow once") || lower.contains("action required")
            })
            .map(String::as_str);
    }
    None
}

fn is_gemini_busy_line(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    ["esc to cancel", "thinking...", "responding"]
        .iter()
        .any(|needle| lower.contains(needle))
        || has_braille_spinner(trimmed)
}

fn is_gemini_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    trimmed.starts_with(['✖', '■', '×'])
        || lower.starts_with("error:")
        || [
            "api error",
            "stream error",
            "rate limit",
            "resource exhausted",
            "authentication",
            "invalid api key",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn find_gemini_prompt(lines: &[String]) -> Option<(usize, &str)> {
    find_footer_prompt(lines, &['>'], &GEMINI_FOOTER_HINTS, is_gemini_placeholder)
}

fn is_gemini_placeholder(body: &str) -> bool {
    let lower = body.trim().to_lowercase();
    GEMINI_PLACEHOLDERS
        .iter()
        .any(|hint| lower.starts_with(hint))
}

fn is_gemini_idle_body(body: &str) -> bool {
    let trimmed = body.trim();
    trimmed.is_empty() || is_gemini_placeholder(trimmed)
}
