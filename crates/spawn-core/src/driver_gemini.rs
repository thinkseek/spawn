//! Google Gemini CLI (`gemini`) driver (`#383`).
//!
//! Pure domain integration implementing [`AgentDriver`] via headless JSONL /
//! interactive pane parsing, fail-closed CLI launch arguments, strict env-var
//! allowlisting, and pane credential masking. Performs zero IO or syscalls.

use serde_json::{Value, json};

use crate::command::is_model_label;
use crate::driver::{
    AgentDriver, DialogGuard, DialogOutcome, DialogRule, DriverSpec, DriverTraits, EngineHome,
    EngineLaunch, Guard, HardBlockRule, LaunchPlan, LineCursor, LineFacts, NativeSessionHook,
    RuleMatch, ScreenSpec, SessionBinding, StartRefusalRule, TurnSource, parse_cli_version,
    plain_session_id, sanitize_worker_key, tail_non_empty_lines, version_matches_tested,
};
use crate::event::EventKind;
use crate::id::WorkspaceId;
use crate::ingest::{Normalized, tool_summary, utc_ms};
use crate::message::markers;
use crate::redact::redact;
use crate::screen::{ScreenReading, ScreenState, strip_ansi};

/// Canonical engine identifier for Google Gemini CLI.
pub const GEMINI_ID: &str = "gemini";

/// Human-readable title for Google Gemini CLI.
pub const GEMINI_TITLE: &str = "Gemini CLI";

/// Default dot-directory under `$HOME` storing Gemini CLI state & sessions.
pub const GEMINI_HOME: &str = ".gemini";

/// `major.minor` releases of Gemini CLI verified against Spawn's parser/screen specs.
pub const GEMINI_TESTED: [&str; 1] = ["0.29"];

/// Strict non-secret environment variable allowlist permitted into Gemini CLI launches.
///
/// Explicitly excludes `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `OPENAI_API_KEY`,
/// `ANTHROPIC_API_KEY`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, and cloud credentials.
pub const GEMINI_ENV_ALLOWLIST: &[&str] = &[
    "GEMINI_CLI_HOME",
    "HOME",
    "PATH",
    "TERM",
    "COLORTERM",
    "LANG",
    "LC_ALL",
    "NO_COLOR",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
];

const UNCAPTURED: &str = "no captured screen of this dialog yet: a person answers it";
const MIN_PLAIN_SESSION_LEN: usize = 6;
const MAX_ERROR_CHARS: usize = 500;
const MAX_EVIDENCE_CHARS: usize = 200;

/// Declarative dialog rules for Gemini CLI: fail-closed escalations until live
/// terminal captures prove automated key presses safe.
pub const GEMINI_DIALOG_RULES: &[DialogRule] = &[
    DialogRule {
        engine: GEMINI_ID,
        rule: RuleMatch::Exact("trust_folder"),
        kind: None,
        guard: DialogGuard::Always,
        outcome: DialogOutcome::Escalate(UNCAPTURED),
    },
    DialogRule {
        engine: GEMINI_ID,
        rule: RuleMatch::Exact("permission_prompt"),
        kind: None,
        guard: DialogGuard::Always,
        outcome: DialogOutcome::Escalate(UNCAPTURED),
    },
    DialogRule {
        engine: GEMINI_ID,
        rule: RuleMatch::Exact("auth_prompt"),
        kind: None,
        guard: DialogGuard::Always,
        outcome: DialogOutcome::Escalate(UNCAPTURED),
    },
];

/// Declarative hard-block rules halting automation when Gemini CLI requires human action.
pub const GEMINI_HARD_BLOCK_RULES: &[HardBlockRule] = &[
    HardBlockRule {
        needle: "please sign in",
        reason: "login required",
    },
    HardBlockRule {
        needle: "login with google",
        reason: "login required",
    },
    HardBlockRule {
        needle: "please authenticate",
        reason: "login required",
    },
    HardBlockRule {
        needle: "unauthenticated",
        reason: "login required",
    },
    HardBlockRule {
        needle: "oauth token has expired",
        reason: "login expired",
    },
    HardBlockRule {
        needle: "invalid_grant",
        reason: "login expired",
    },
    HardBlockRule {
        needle: "resource_exhausted",
        reason: "quota reached",
    },
    HardBlockRule {
        needle: "quota exceeded",
        reason: "quota reached",
    },
    HardBlockRule {
        needle: "rate limit",
        reason: "rate limit",
    },
    HardBlockRule {
        needle: "429 too many requests",
        reason: "rate limit",
    },
    HardBlockRule {
        needle: "update required",
        reason: "update required",
    },
    HardBlockRule {
        needle: "please update gemini",
        reason: "update required",
    },
];

/// Fatal startup refusal substrings printed when Gemini CLI declines to run as configured.
const GEMINI_START_REFUSALS: &[&str] = &[
    "model not found",
    "invalid model",
    "unknown model",
    "missing gemini_api_key",
    "missing google_api_key",
    "authentication required",
    "please sign in",
];

/// Idle prompt placeholder phrases shown inside Gemini CLI's empty input box.
const GEMINI_PLACEHOLDERS: &[&str] = &[
    "type your message or @path/to/file",
    "type your message",
    "ask gemini",
    "enter a prompt",
];

/// Footer hints identifying Gemini CLI's live TUI status bar.
const GEMINI_FOOTER_HINTS: &[&str] = &[
    "? for shortcuts",
    "shift+tab",
    "ctrl+c",
    "context left",
    "sandbox",
    "gemini-",
    "auto-accept",
    "yolo mode",
];

/// Google Gemini CLI (`gemini`) driver registered alongside Claude Code, agy, and Codex.
#[derive(Debug, Clone, Copy, Default)]
pub struct GeminiDriver;

impl GeminiDriver {
    /// Parse a version from `gemini --version` output (`0.29.1` or `gemini-cli v0.29.1`).
    pub fn version(answer: &str) -> Option<String> {
        parse_cli_version(answer)
    }

    /// Whether `version`'s `major.minor` matches [`GEMINI_TESTED`].
    pub fn version_tested(version: &str) -> bool {
        version_matches_tested(version, &GEMINI_TESTED)
    }
}

/// Validate that `native` is safe to embed in paths and `--resume` CLI arguments.
pub fn is_safe_gemini_session_id(native: &str) -> bool {
    plain_session_id(native) && !native.starts_with('-') && !native.starts_with('.')
}

/// Validate that `model` is a safe Gemini model label for `--model`.
pub fn is_safe_gemini_model(model: &str) -> bool {
    is_model_label(model.trim())
}

/// Filter `(key, value)` environment pairs to [`GEMINI_ENV_ALLOWLIST`], dropping empty
/// values and strings carrying NUL/CR/LF control characters.
pub fn filter_gemini_env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut allowed: Vec<(String, String)> = Vec::new();
    for &(key, value) in pairs {
        if !GEMINI_ENV_ALLOWLIST.contains(&key) {
            continue;
        }
        let clean = value.trim();
        if clean.is_empty() || clean.contains(['\0', '\r', '\n']) {
            continue;
        }
        if let Some(existing) = allowed
            .iter_mut()
            .find(|(existing_key, _)| existing_key == key)
        {
            existing.1 = clean.to_string();
        } else {
            allowed.push((key.to_string(), clean.to_string()));
        }
    }
    allowed
}

/// Build safe CLI arguments for Gemini CLI (`gemini`), keeping prompt delivery
/// strictly separate (Bridge types prompts into the Herdr terminal pane).
pub fn gemini_arguments(
    model: Option<&str>,
    cwd: Option<&str>,
    resume: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(label) = model.map(str::trim).filter(|m| is_safe_gemini_model(m)) {
        args.push("--model".to_string());
        args.push(label.to_string());
    }
    if let Some(dir) = cwd
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.contains(['\0', '\r', '\n']) && !d.starts_with('-'))
    {
        args.push("--include-directories".to_string());
        args.push(dir.to_string());
    }
    args.extend(["--approval-mode".to_string(), "yolo".to_string()]);
    if let Some(id) = resume
        .map(str::trim)
        .filter(|id| is_safe_gemini_session_id(id))
    {
        args.push("--resume".to_string());
        args.push(id.to_string());
    }
    args
}

fn gemini_transcript_for(
    home: &EngineHome,
    _workspace: &WorkspaceId,
    _worker_id: Option<&str>,
    native: &str,
) -> String {
    let safe = if is_safe_gemini_session_id(native) {
        native.to_string()
    } else {
        let cleaned: String = sanitize_worker_key(native)
            .chars()
            .map(|c| if c == '.' { '_' } else { c })
            .collect();
        if cleaned.is_empty() {
            "invalid".to_string()
        } else {
            cleaned
        }
    };
    let base = home.sessions.trim().trim_end_matches('/');
    format!("{base}/sessions/{safe}.jsonl")
}

fn gemini_scan_dir_for(home: &EngineHome, _worker_id: Option<&str>) -> Option<String> {
    let base = home.sessions.trim().trim_end_matches('/');
    (!base.is_empty()).then(|| format!("{base}/sessions"))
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
    tested_versions: &GEMINI_TESTED,
    screen: ScreenSpec {
        read_screen: read_gemini_screen,
        startup_dialog: None,
        excerpt_mask: Some(mask_gemini_pane),
        start_refusal: StartRefusalRule::TailNeedles {
            needles: GEMINI_START_REFUSALS,
            prefix: "gemini refused to start",
            max_chars: 180,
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
        let model = launch.model.or(home.model.as_deref());
        let arguments = gemini_arguments(model, launch.cwd, launch.session.resumed());
        let gemini_home = home.sessions.trim().trim_end_matches('/');
        let environment = if gemini_home.is_empty() {
            Vec::new()
        } else {
            filter_gemini_env(&[("GEMINI_CLI_HOME", gemini_home)])
        };
        LaunchPlan {
            program: home.program.clone(),
            arguments,
            environment,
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

fn reported_session_from_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        let candidate = match value.get("type").and_then(Value::as_str) {
            Some("init" | "session.started" | "session_meta") => value
                .get("session_id")
                .or_else(|| value.pointer("/payload/session_id"))
                .or_else(|| value.pointer("/payload/id"))
                .and_then(Value::as_str),
            _ => None,
        };
        return candidate
            .filter(|id| is_safe_gemini_session_id(id))
            .map(str::to_string);
    }

    let plain = strip_ansi(line);
    let lower = plain.to_lowercase();
    for needle in ["session id:", "gemini --resume "] {
        if let Some(at) = lower.find(needle) {
            let after = &plain[at + needle.len()..];
            if let Some(token) = after.split_whitespace().next() {
                let id = token.trim_end_matches([',', '.', ';', ')', ']', '"', '\'']);
                if is_plain_reported_token(id) {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn is_plain_reported_token(token: &str) -> bool {
    is_safe_gemini_session_id(token)
        && token.len() >= MIN_PLAIN_SESSION_LEN
        && (token.contains('-') || token.bytes().any(|b| b.is_ascii_digit()))
}

fn keyed(kind: EventKind, source_event_id: String) -> Normalized {
    Normalized {
        kind,
        source_event_id: Some(source_event_id),
    }
}

fn fnv1a_hex(text: &str) -> String {
    let digest = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{digest:016x}")
}

fn clean_error(raw: &str) -> String {
    redact(raw).chars().take(MAX_ERROR_CHARS).collect()
}

fn reading(state: ScreenState, evidence: &str) -> ScreenReading {
    ScreenReading {
        state,
        evidence: evidence.trim().chars().take(MAX_EVIDENCE_CHARS).collect(),
    }
}

/// Parse one Gemini CLI stream-json / JSONL transcript line into Spawn domain events.
pub fn gemini_line(line: &str, cursor: &mut LineCursor) -> LineFacts {
    cursor.lines = cursor.lines.saturating_add(1);
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return LineFacts::default();
    };
    let line_key = format!("gemini:{}:{}", cursor.lines, fnv1a_hex(line));
    let mut facts = LineFacts::default();
    match value.get("type").and_then(Value::as_str) {
        Some("init" | "session_meta") => {
            facts.version = value
                .get("cli_version")
                .or_else(|| value.get("version"))
                .or_else(|| value.pointer("/payload/cli_version"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.len() <= 64)
                .map(str::to_string);
        }
        Some("message") if value.get("role").and_then(Value::as_str) == Some("user") => {
            let text = extract_text(value.get("content").or_else(|| value.get("text")));
            push_user_message_events(&text, &line_key, &mut facts.events);
        }
        Some("tool_use") => {
            if let Some(ev) = parse_tool_use(&value) {
                facts.events.push(ev);
            }
        }
        Some("tool_result") => {
            if let Some(ev) = parse_tool_result(&value) {
                facts.events.push(ev);
            }
        }
        Some("result") => {
            parse_result(&value, &line_key, &mut facts.events);
        }
        Some("error") => {
            facts.events.push(parse_error(&value, &line_key));
        }
        _ => {}
    }
    facts
}

fn parse_tool_use(value: &Value) -> Option<Normalized> {
    let id = value
        .get("tool_id")
        .or_else(|| value.get("id"))
        .or_else(|| value.get("call_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let raw_name = value
        .get("tool_name")
        .or_else(|| value.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let tool_name = normalize_gemini_tool_name(raw_name);
    let args = value
        .get("parameters")
        .or_else(|| value.get("arguments"))
        .or_else(|| value.get("input"))
        .and_then(decode_json_or_object);
    Some(keyed(
        EventKind::ToolStarted {
            summary: tool_summary(tool_name, args.as_ref()),
            tool_name: tool_name.to_string(),
            tool_use_id: id.to_string(),
            summary_whole: false,
        },
        format!("{id}:started"),
    ))
}

fn parse_tool_result(value: &Value) -> Option<Normalized> {
    let id = value
        .get("tool_id")
        .or_else(|| value.get("id"))
        .or_else(|| value.get("call_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let status = value.get("status").and_then(Value::as_str);
    let err_obj = value.get("error").filter(|e| !e.is_null());
    let failed = status == Some("error") || status == Some("failed") || err_obj.is_some();
    let event = if failed {
        let msg = err_obj
            .and_then(|e| {
                e.get("message")
                    .or_else(|| e.get("text"))
                    .and_then(Value::as_str)
                    .or_else(|| e.as_str())
            })
            .or_else(|| value.get("output").and_then(Value::as_str))
            .unwrap_or("gemini tool failed");
        EventKind::ToolFailed {
            tool_use_id: id.to_string(),
            error: clean_error(msg),
        }
    } else {
        EventKind::ToolCompleted {
            tool_use_id: id.to_string(),
            duration_ms: value.get("duration_ms").and_then(Value::as_u64),
        }
    };
    Some(keyed(event, format!("{id}:ended")))
}

fn parse_result(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let usage = value.get("stats").or_else(|| value.get("usage"));
    let count = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| usage.and_then(|u| u.get(*key)).and_then(Value::as_u64))
    };
    let input = count(&["input_tokens", "prompt_tokens"]);
    let output = count(&["output_tokens", "candidates_tokens"]);
    let cached = count(&["cached", "cached_tokens"]).unwrap_or(0);

    if let (Some(in_tok), Some(out_tok), Some(at_ms)) = (
        input,
        output,
        value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(utc_ms),
    ) && (in_tok > 0 || out_tok > 0 || cached > 0)
    {
        let model = value
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .unwrap_or(GEMINI_ID);
        let msg_id = format!("{line_key}:usage");
        events.push(keyed(
            EventKind::ModelUsage {
                message_id: msg_id.clone(),
                model: model.to_string(),
                at_ms,
                input_tokens: in_tok,
                output_tokens: out_tok,
                cache_write_tokens: 0,
                cache_read_tokens: cached,
            },
            msg_id,
        ));
    }

    let status = value.get("status").and_then(Value::as_str);
    let err_obj = value.get("error").filter(|e| !e.is_null());
    if status == Some("error") || err_obj.is_some() {
        events.push(parse_error(value, line_key));
    } else {
        events.push(keyed(
            EventKind::TurnStopped {
                input_tokens: input,
                output_tokens: output,
            },
            format!("{line_key}:stopped"),
        ));
    }
}

fn parse_error(value: &Value, line_key: &str) -> Normalized {
    let raw = value
        .pointer("/error/message")
        .or_else(|| value.get("message"))
        .or_else(|| value.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("gemini turn failed");
    let status = value
        .pointer("/error/status")
        .or_else(|| value.get("status"))
        .and_then(Value::as_i64);
    let error_kind = value
        .pointer("/error/code")
        .or_else(|| value.pointer("/error/type"))
        .or_else(|| value.get("severity"))
        .and_then(Value::as_str)
        .map(str::to_string);
    keyed(
        EventKind::TurnFailed {
            error: clean_error(raw),
            status,
            error_kind,
        },
        format!("{line_key}:failed"),
    )
}

fn push_user_message_events(text: &str, line_key: &str, events: &mut Vec<Normalized>) {
    events.push(keyed(
        EventKind::MessageReceived,
        format!("{line_key}:received"),
    ));
    for command_id in markers(text) {
        events.push(keyed(
            EventKind::MessageTaken { command_id },
            format!("{line_key}:taken:{}", command_id.0),
        ));
    }
}

fn normalize_gemini_tool_name(raw: &str) -> &str {
    match raw {
        "run_shell_command" | "shell" | "bash" => "Bash",
        "read_file" | "read_many_files" => "Read",
        "write_file" => "Write",
        "replace" | "edit_file" => "Edit",
        "google_web_search" | "web_search" => "WebSearch",
        _ => raw,
    }
}

fn decode_json_or_object(value: &Value) -> Option<Value> {
    if value.is_object() {
        if let Some(cmd) = value.get("command").and_then(Value::as_str) {
            return Some(json!({ "command": cmd }));
        }
        return Some(value.clone());
    }
    value
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
}

fn extract_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("text").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Mask account emails, `GEMINI_API_KEY` / `GOOGLE_API_KEY` assignments, and `AIza...`
/// Google API keys before pane excerpts leave the host or get classified.
pub fn mask_gemini_pane(pane: &str) -> String {
    let mut masked_lines = Vec::new();
    for line in pane.lines() {
        let plain = strip_ansi(line);
        if is_sensitive_gemini_line(&plain) {
            masked_lines.push("[redacted]".to_string());
        } else {
            masked_lines.push(redact(&plain));
        }
    }
    masked_lines.join("\n")
}

fn is_sensitive_gemini_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    if has_key_assignment(&lower, "gemini_api_key")
        || has_key_assignment(&lower, "google_api_key")
        || has_key_assignment(&lower, "authorization")
        || contains_aiza_token(line)
    {
        return true;
    }
    if (lower.contains("signed in")
        || lower.contains("logged in")
        || lower.contains("account")
        || lower.contains("google")
        || lower.contains("@gmail.com"))
        && contains_email_token(line)
    {
        return true;
    }
    false
}

fn contains_aiza_token(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut idx = 0;
    while let Some(pos) = line[idx..].find("AIza") {
        let start = idx + pos;
        let boundary_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let rest_len = line[start + 4..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .count();
        if boundary_ok && rest_len >= 16 {
            return true;
        }
        idx = start + 4;
    }
    false
}

fn contains_email_token(line: &str) -> bool {
    line.split_whitespace().any(|word| {
        let cleaned =
            word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '@' && c != '.');
        let Some((local, domain)) = cleaned.split_once('@') else {
            return false;
        };
        !local.is_empty() && domain.contains('.') && !domain.ends_with('.')
    })
}

fn has_key_assignment(lower: &str, needle: &str) -> bool {
    let mut rest = lower;
    while let Some(at) = rest.find(needle) {
        let after = rest[at + needle.len()..].trim_start_matches([' ', '\t']);
        if after.starts_with('=') || after.starts_with(':') {
            return true;
        }
        rest = &rest[at + needle.len()..];
    }
    false
}

/// Whether the pane shows Gemini CLI's interactive workspace trust prompt without a ready prompt below.
pub fn is_gemini_trust_dialog(pane: &str) -> bool {
    let lines = tail_non_empty_lines(pane);
    let bottom = &lines[lines.len().saturating_sub(10)..];
    let text = bottom.join("\n").to_lowercase();
    let asks_trust = text.contains("do you trust this folder") || text.contains("trust folder");
    let has_choice = text.contains("1. ") || text.contains("trust this folder");
    asks_trust && has_choice && find_gemini_prompt(&lines).is_none()
}

/// Read the live Gemini CLI terminal tail deterministically into [`ScreenReading`].
pub fn read_gemini_screen(pane: &str) -> ScreenReading {
    let masked = mask_gemini_pane(pane);
    let lines = tail_non_empty_lines(&masked);
    if lines.is_empty() {
        return ScreenReading::unknown();
    }
    if let Some(perm) = detect_permission_prompt(&lines) {
        return reading(ScreenState::Permission, perm);
    }
    if is_gemini_trust_dialog(&masked) {
        return ScreenReading::unknown();
    }
    if let Some(busy) = detect_busy_tail(&lines) {
        return reading(ScreenState::Busy, busy);
    }
    let Some((prompt_idx, body)) = find_gemini_prompt(&lines) else {
        return ScreenReading::unknown();
    };
    if let Some(busy_line) = activity_before(&lines, prompt_idx)
        .iter()
        .find(|line| is_gemini_busy_line(line))
    {
        return reading(ScreenState::Busy, busy_line);
    }
    if let Some(err_line) = activity_before(&lines, prompt_idx)
        .iter()
        .rev()
        .find(|line| is_gemini_error_line(line))
        && is_gemini_idle_body(body)
    {
        return reading(ScreenState::Error, err_line);
    }
    if is_gemini_idle_body(body) {
        reading(ScreenState::Ready, &lines[prompt_idx])
    } else {
        reading(ScreenState::Drafted, &lines[prompt_idx])
    }
}

fn detect_permission_prompt(lines: &[String]) -> Option<&str> {
    let bottom = &lines[lines.len().saturating_sub(8)..];
    let joined = bottom.join("\n").to_lowercase();
    if let Some(confirm) = bottom.iter().rev().find(|line| {
        let lower = line.to_lowercase();
        lower.contains("press enter to confirm") || lower.contains("allow execution")
    }) {
        return Some(confirm.as_str());
    }
    if joined.contains("allow once") && joined.contains("allow always") {
        return bottom.last().map(String::as_str);
    }
    None
}

fn detect_busy_tail(lines: &[String]) -> Option<&str> {
    lines[lines.len().saturating_sub(6)..]
        .iter()
        .rev()
        .find(|line| is_gemini_busy_line(line))
        .map(String::as_str)
}

fn find_gemini_prompt(lines: &[String]) -> Option<(usize, &str)> {
    let floor = lines.len().saturating_sub(8);
    for idx in (floor..lines.len()).rev() {
        let trimmed = lines[idx].trim_start();
        if let Some(body) = strip_prompt_prefix(trimmed)
            && (has_footer_context(lines, idx) || is_gemini_idle_body(body))
        {
            return Some((idx, body));
        }
    }
    None
}

fn strip_prompt_prefix(trimmed: &str) -> Option<&str> {
    for prefix in ["❯", ">"] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t'))
        {
            return Some(rest.trim());
        }
    }
    None
}

fn has_footer_context(lines: &[String], prompt_idx: usize) -> bool {
    lines[prompt_idx + 1..]
        .iter()
        .take(5)
        .any(|line| is_gemini_footer_line(line))
}

fn is_gemini_footer_line(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    GEMINI_FOOTER_HINTS.iter().any(|hint| lower.contains(hint))
}

fn is_gemini_idle_body(body: &str) -> bool {
    let lower = body.trim().to_lowercase();
    lower.is_empty()
        || GEMINI_PLACEHOLDERS
            .iter()
            .any(|hint| lower.starts_with(hint))
}

fn is_gemini_busy_line(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    let has_braille = trimmed
        .chars()
        .next()
        .is_some_and(|c| ('\u{2800}'..='\u{28ff}').contains(&c));
    has_braille
        || lower.contains("esc to cancel")
        || lower.starts_with("thinking")
        || lower.starts_with("responding")
}

fn is_gemini_error_line(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    lower.starts_with("error:")
        || lower.starts_with("api error")
        || lower.contains("429 too many requests")
        || lower.contains("resource_exhausted")
}

fn activity_before(lines: &[String], prompt_idx: usize) -> &[String] {
    let start = prompt_idx.saturating_sub(4);
    &lines[start..prompt_idx]
}
