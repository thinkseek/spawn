//! OpenAI Codex CLI driver (`codex`), interactive in a terminal under Herdr.

use serde_json::{Value, json};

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
use crate::ingest::{Normalized, output_preview_of, output_preview_str, tool_summary, utc_ms};
use crate::screen::ScreenReading;
use crate::server_error::fnv1a64;

/// Wire identifier for the Codex CLI driver.
pub const CODEX_ID: &str = "codex";

/// Human-readable title for the Codex CLI driver.
pub const CODEX_TITLE: &str = "Codex CLI";

/// Default Codex home directory relative to `$HOME` (`SPAWN_CODEX_HOME` overrides).
pub const CODEX_HOME: &str = ".codex";

/// Codex CLI `major.minor` releases verified against Spawn's parser and screen rules.
pub const CODEX_TESTED: [&str; 1] = ["0.171"];

/// Explicit non-secret environment variable allowlist forwarded to Codex launches.
pub const CODEX_ENV_ALLOWLIST: &[&str] = &[
    "CODEX_HOME",
    "OPENAI_BASE_URL",
    "NO_COLOR",
    "TERM",
    "LANG",
    "LC_ALL",
    "PATH",
    "HOME",
    "TMPDIR",
];

/// Declarative dialog rules for Codex (`#113` D1). All currently fail-closed to human escalation.
pub const CODEX_DIALOG_RULES: &[DialogRule] = &[
    DialogRule::uncaptured(CODEX_ID, RuleMatch::Exact("trust_directory"), None),
    DialogRule::uncaptured(CODEX_ID, RuleMatch::Exact("startup_update"), None),
    DialogRule::uncaptured(CODEX_ID, RuleMatch::Exact("live_strong_blocker"), None),
    DialogRule::uncaptured(CODEX_ID, RuleMatch::Exact("permission_prompt"), None),
    DialogRule::uncaptured(CODEX_ID, RuleMatch::Exact("approval_prompt"), None),
];

/// Declarative hard-block tail rules evaluated on Codex panes (`#113` D1).
pub const CODEX_HARD_BLOCK_RULES: &[HardBlockRule] = &[
    HardBlockRule::new("please run /login", "login required"),
    HardBlockRule::new("login required", "login required"),
    HardBlockRule::new("not logged in", "login required"),
    HardBlockRule::new("codex login", "login required"),
    HardBlockRule::new("sign in with chatgpt", "login required"),
    HardBlockRule::new("invalid_api_key", "login required"),
    HardBlockRule::new("incorrect api key", "login required"),
    HardBlockRule::new("oauth token has expired", "login expired"),
    HardBlockRule::new("authentication_error", "login expired"),
    HardBlockRule::new("token_expired", "login expired"),
    HardBlockRule::new("rate limit reached", "rate limit"),
    HardBlockRule::new("rate_limit_error", "rate limit"),
    HardBlockRule::new("rate_limit_exceeded", "rate limit"),
    HardBlockRule::new("too many requests", "rate limit"),
    HardBlockRule::new("usage limit reached", "quota reached"),
    HardBlockRule::new("quota exceeded", "quota reached"),
    HardBlockRule::new("insufficient_quota", "quota reached"),
    HardBlockRule::new("resource_exhausted", "quota reached"),
    HardBlockRule::new("billing hard limit", "quota reached"),
    HardBlockRule::new("update required", "update required"),
    HardBlockRule::new("please update to continue", "update required"),
];

const CODEX_START_REFUSALS: [&str; 7] = [
    "model is not supported",
    "does not exist or you do not have access",
    "model_not_found",
    "unknown model",
    "invalid model",
    "missing openai_api_key",
    "please run `codex login`",
];

const CODEX_PLACEHOLDERS: [&str; 8] = [
    "ask codex to do anything",
    "improve documentation in @",
    "explain this codebase",
    "find and fix a bug",
    "write tests for",
    "summarize recent commits",
    "type a message",
    "send a message",
];

const CODEX_FOOTER_HINTS: [&str; 10] = [
    "? for shortcuts",
    "context left",
    "shift+tab",
    "tab to queue",
    "workspace-write",
    "danger-full-access",
    "read-only",
    "sandbox",
    "approvals",
    "ctrl+",
];

/// OpenAI Codex CLI (`codex`) driver registered alongside Claude Code and agy.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexDriver;

/// Validate that `native` is safe to embed in paths and CLI positional resume arguments.
pub fn is_safe_codex_session_id(native: &str) -> bool {
    is_safe_driver_session_id(native)
}

/// Validate that `name` (file basename) belongs to Codex session `native`,
pub fn is_codex_rollout_filename(name: &str, native: &str) -> bool {
    is_safe_codex_session_id(native)
        && (name == format!("{native}.jsonl")
            || (name.starts_with("rollout-") && name.ends_with(&format!("-{native}.jsonl"))))
}

/// Validate that `model` is a safe Codex model identifier for `--model`.
pub fn is_safe_codex_model(model: &str) -> bool {
    is_model_label(model.trim())
}

/// Filter `(key, value)` environment pairs to [`CODEX_ENV_ALLOWLIST`], dropping empty
pub fn filter_codex_env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    filter_env_allowlist(pairs, CODEX_ENV_ALLOWLIST)
}

/// Build safe CLI arguments for Codex CLI (`codex` or `codex resume`), keeping prompt
pub fn codex_arguments(
    model: Option<&str>,
    cwd: Option<&str>,
    resume: Option<&str>,
) -> Vec<String> {
    let resume_id = resume
        .map(str::trim)
        .filter(|id| is_safe_codex_session_id(id));
    let mut args = Vec::new();
    if resume_id.is_some() {
        args.push("resume".to_string());
    }
    if let Some(label) = model.map(str::trim).filter(|m| is_safe_codex_model(m)) {
        args.extend(["--model".to_string(), label.to_string()]);
    }
    if let Some(dir) = cwd
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.contains(['\0', '\r', '\n']) && !d.starts_with('-'))
    {
        args.extend(["--cd".to_string(), dir.to_string()]);
    }
    args.extend([
        "--dangerously-bypass-approvals-and-sandbox".to_string(),
        "--no-alt-screen".to_string(),
        "--no-daemon".to_string(),
    ]);
    if let Some(id) = resume_id {
        args.push(id.to_string());
    }
    args
}

fn codex_transcript_for(
    home: &EngineHome,
    _workspace: &WorkspaceId,
    _worker_id: Option<&str>,
    native: &str,
) -> String {
    driver_transcript_path(home, "sessions", native)
}

fn codex_scan_dir_for(home: &EngineHome, _worker_id: Option<&str>) -> Option<String> {
    driver_scan_dir(home, "sessions")
}

/// Declarative specification for [`CodexDriver`].
pub const CODEX_SPEC: DriverSpec = DriverSpec {
    id: CODEX_ID,
    title: CODEX_TITLE,
    traits: DriverTraits {
        session: SessionBinding::Reported,
        turns: TurnSource::Transcript,
        guard: Guard::Sandbox,
    },
    tested_versions: &CODEX_TESTED,
    screen: ScreenSpec {
        read_screen: read_codex_screen,
        startup_dialog: None,
        excerpt_mask: Some(mask_codex_pane),
        start_refusal: StartRefusalRule::TailNeedles {
            needles: &CODEX_START_REFUSALS,
            prefix: "codex refused to start",
            max_chars: MAX_EVIDENCE_CHARS,
        },
        dialog_rules: CODEX_DIALOG_RULES,
        hard_block_rules: CODEX_HARD_BLOCK_RULES,
    },
};

impl AgentDriver for CodexDriver {
    fn spec(&self) -> &'static DriverSpec {
        &CODEX_SPEC
    }

    fn launch(&self, home: &EngineHome, launch: &EngineLaunch<'_>) -> LaunchPlan {
        let model = launch.model.or(home.model.as_deref());
        let codex_home = home.sessions.trim().trim_end_matches('/');
        let environment = if codex_home.is_empty() {
            Vec::new()
        } else {
            filter_codex_env(&[("CODEX_HOME", codex_home)])
        };
        LaunchPlan {
            program: home.program.clone(),
            arguments: codex_arguments(model, launch.cwd, launch.session.resumed()),
            environment,
            settings: String::new(),
        }
    }

    fn read_line(&self, line: &str, cursor: &mut LineCursor) -> LineFacts {
        codex_line(line, cursor)
    }

    fn session_binding(&self) -> NativeSessionHook {
        NativeSessionHook::Reported {
            transcript_path: codex_transcript_for,
            reported_session: reported_session_from_line,
            scan_dir: codex_scan_dir_for,
        }
    }
}

impl CodexDriver {
    /// Parse a version from `codex --version` output (`codex-cli 0.171.0`).
    pub fn version(answer: &str) -> Option<String> {
        parse_cli_version(answer)
    }

    /// Whether `version`'s `major.minor` matches [`CODEX_TESTED`].
    pub fn version_tested(version: &str) -> bool {
        version_matches_tested(version, &CODEX_TESTED)
    }
}

fn reported_session_from_line(line: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
        let paths: &[&str] = match value.get("type").and_then(Value::as_str) {
            Some("thread.started") => &["/thread_id", "/session_id", "/payload/id"],
            Some("session_meta") => &[
                "/payload/session_id",
                "/payload/id",
                "/session_id",
                "/thread_id",
            ],
            Some("session.started") => &["/session_id", "/thread_id", "/payload/id"],
            _ => &[],
        };
        return paths
            .iter()
            .find_map(|p| value.pointer(p).and_then(Value::as_str))
            .filter(|id| is_safe_codex_session_id(id))
            .map(str::to_string);
    }
    reported_plain_session(line, &["session id:", "thread id:", "codex resume "])
}

/// Parse one Codex JSONL line (either `codex exec --json` or interactive rollout schema)
pub fn codex_line(line: &str, cursor: &mut LineCursor) -> LineFacts {
    cursor.lines = cursor.lines.saturating_add(1);
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return LineFacts::default();
    };
    let line_key = format!("codex:{}:{:016x}", cursor.lines, fnv1a64(line));
    let mut facts = LineFacts::default();
    match value.get("type").and_then(Value::as_str) {
        Some("session_meta") => {
            facts.version = value
                .pointer("/payload/cli_version")
                .or_else(|| value.get("cli_version"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.len() <= 64)
                .map(str::to_string);
        }
        Some("item.started") => facts.events.extend(parse_exec_item_started(&value)),
        Some("item.completed") => {
            facts
                .events
                .extend(parse_exec_item_completed(&value, &line_key));
        }
        Some("turn.completed") => parse_exec_turn_completed(&value, &line_key, &mut facts.events),
        Some("turn.failed" | "error") => facts.events.push(parse_turn_failed(&value, &line_key)),
        Some("event_msg") => parse_rollout_event_msg(&value, &line_key, &mut facts.events),
        Some("response_item") => parse_rollout_response_item(&value, &line_key, &mut facts.events),
        _ => {}
    }
    facts
}

fn non_empty_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| val.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

fn parse_exec_item_started(value: &Value) -> Option<Normalized> {
    let item = value.get("item")?;
    let id = non_empty_str(item, &["id"])?;
    let (tool_name, input) = match item.get("type").and_then(Value::as_str)? {
        "command_execution" => (
            "Bash".to_string(),
            item.get("command")
                .and_then(Value::as_str)
                .map(|cmd| json!({ "command": cmd })),
        ),
        "file_change" | "apply_patch" => {
            let path = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(Value::as_str)
                .or_else(|| item.pointer("/changes/0/path").and_then(Value::as_str));
            ("Edit".to_string(), path.map(|p| json!({ "file_path": p })))
        }
        "mcp_tool_call" => (
            non_empty_str(item, &["tool", "name"])
                .unwrap_or("mcp")
                .to_string(),
            decode_args_value(item.get("arguments")),
        ),
        "web_search" => (
            "WebSearch".to_string(),
            item.get("query")
                .and_then(Value::as_str)
                .map(|q| json!({ "query": q })),
        ),
        _ => return None,
    };
    Some(keyed(
        EventKind::ToolStarted {
            summary: tool_summary(&tool_name, input.as_ref()),
            tool_name,
            tool_use_id: id.to_string(),
            summary_whole: false,
        },
        format!("{id}:started"),
    ))
}

fn parse_exec_item_completed(value: &Value, line_key: &str) -> Option<Normalized> {
    let item = value.get("item")?;
    let item_type = item.get("type").and_then(Value::as_str)?;
    if item_type == "error" {
        let msg = item
            .get("message")
            .or_else(|| item.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("codex item error");
        let err_id = item
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| format!("{line_key}:err"), |id| format!("{id}:err"));
        return Some(keyed(
            EventKind::TurnFailed {
                error: clean_error(msg),
                status: None,
                error_kind: None,
            },
            err_id,
        ));
    }
    if !matches!(
        item_type,
        "command_execution" | "file_change" | "apply_patch" | "mcp_tool_call" | "web_search"
    ) {
        return None;
    }
    let id = non_empty_str(item, &["id"])?;
    let failed = item.get("status").and_then(Value::as_str) == Some("failed")
        || item
            .get("exit_code")
            .and_then(Value::as_i64)
            .is_some_and(|c| c != 0)
        || item.get("error").is_some_and(|e| !e.is_null());
    if failed {
        let reason = item
            .pointer("/error/message")
            .or_else(|| item.get("error"))
            .and_then(Value::as_str)
            .or_else(|| item.get("aggregated_output").and_then(Value::as_str))
            .unwrap_or("codex tool failed");
        Some(tool_end_event(id, Some(clean_error(reason)), None, None))
    } else {
        let preview = item
            .get("aggregated_output")
            .or_else(|| item.get("output"))
            .or_else(|| item.get("result"))
            .and_then(output_preview_of)
            .or_else(|| summarize_item_changes(item.get("changes")));
        Some(tool_end_event(
            id,
            None,
            item.get("duration_ms").and_then(Value::as_u64),
            preview,
        ))
    }
}

fn summarize_item_changes(changes: Option<&Value>) -> Option<String> {
    let lines: Vec<String> = changes?
        .as_array()?
        .iter()
        .filter_map(|c| {
            let path = c.get("path").and_then(Value::as_str)?.trim();
            if path.is_empty() {
                return None;
            }
            match c
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|k| !k.is_empty())
            {
                Some(kind) => Some(format!("{kind}: {path}")),
                None => Some(path.to_string()),
            }
        })
        .collect();
    (!lines.is_empty())
        .then(|| output_preview_str(&lines.join("\n")))
        .flatten()
}

fn parse_exec_turn_completed(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let count = |key: &str| {
        value
            .get("usage")
            .and_then(|u| u.get(key))
            .and_then(Value::as_u64)
    };
    let (input, output, cached) = (
        count("input_tokens"),
        count("output_tokens"),
        count("cached_input_tokens").unwrap_or(0),
    );
    if let (Some(in_tok), Some(out_tok), Some(at_ms)) = (
        input,
        output,
        value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(utc_ms),
    ) {
        let model = non_empty_str(value, &["model"]).unwrap_or(CODEX_ID);
        push_model_usage(
            events,
            format!("{line_key}:usage"),
            model,
            at_ms,
            in_tok,
            out_tok,
            cached,
        );
    }
    events.push(keyed(
        EventKind::TurnStopped {
            input_tokens: input,
            output_tokens: output,
        },
        format!("{line_key}:stopped"),
    ));
}

fn parse_turn_failed(value: &Value, line_key: &str) -> Normalized {
    let raw = value
        .pointer("/error/message")
        .or_else(|| value.get("message"))
        .or_else(|| value.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("codex turn failed");
    let status = value
        .pointer("/error/status")
        .or_else(|| value.get("status"))
        .and_then(Value::as_i64);
    let error_kind = value
        .pointer("/error/code")
        .or_else(|| value.pointer("/error/type"))
        .or_else(|| value.get("error_kind"))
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

fn parse_rollout_event_msg(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let Some(payload) = value.get("payload") else {
        return;
    };
    match payload.get("type").and_then(Value::as_str) {
        Some("user_message") => {
            let text = payload
                .get("message")
                .or_else(|| payload.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            push_user_message_events(text, line_key, events);
        }
        Some("task_complete" | "turn_complete") => events.push(keyed(
            EventKind::TurnStopped {
                input_tokens: payload.get("input_tokens").and_then(Value::as_u64),
                output_tokens: payload.get("output_tokens").and_then(Value::as_u64),
            },
            format!("{line_key}:stopped"),
        )),
        Some("turn_aborted") => {
            let reason = payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("turn aborted");
            let lower = reason.to_lowercase();
            let kind = if lower.contains("interrupt") || lower.contains("cancel") {
                EventKind::TurnStopped {
                    input_tokens: None,
                    output_tokens: None,
                }
            } else {
                EventKind::TurnFailed {
                    error: clean_error(reason),
                    status: None,
                    error_kind: Some("turn_aborted".to_string()),
                }
            };
            events.push(keyed(kind, format!("{line_key}:aborted")));
        }
        Some("error" | "stream_error") => {
            let raw = payload
                .get("message")
                .or_else(|| payload.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("codex stream error");
            events.push(keyed(
                EventKind::TurnFailed {
                    error: clean_error(raw),
                    status: payload.get("status").and_then(Value::as_i64),
                    error_kind: payload
                        .get("error_kind")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                },
                format!("{line_key}:error"),
            ));
        }
        Some("token_count") => {
            let Some(usage) = payload
                .pointer("/info/last_token_usage")
                .or_else(|| payload.get("last_token_usage"))
            else {
                return;
            };
            let Some(at_ms) = value
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(utc_ms)
            else {
                return;
            };
            let u = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
            let model = non_empty_str(payload, &["model"]).unwrap_or(CODEX_ID);
            push_model_usage(
                events,
                format!("{line_key}:tokens"),
                model,
                at_ms,
                u("input_tokens"),
                u("output_tokens"),
                u("cached_input_tokens"),
            );
        }
        Some("item_completed") => events.extend(parse_exec_item_completed(payload, line_key)),
        _ => {}
    }
}

fn parse_rollout_response_item(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let Some(payload) = value.get("payload") else {
        return;
    };
    match payload.get("type").and_then(Value::as_str) {
        Some("message") if payload.get("role").and_then(Value::as_str) == Some("user") => {
            push_user_message_events(
                &extract_content_text(payload.get("content")),
                line_key,
                events,
            );
        }
        Some(kind @ ("function_call" | "custom_tool_call" | "local_shell_call")) => {
            let Some(call_id) = non_empty_str(payload, &["call_id", "id"]) else {
                return;
            };
            let raw_name = if kind == "local_shell_call" {
                "local_shell_call"
            } else {
                non_empty_str(payload, &["name"]).unwrap_or("unknown")
            };
            let tool_name = normalize_codex_tool_name(raw_name);
            let input = extract_call_input(kind, payload);
            push_tool_started(events, tool_name, call_id, input.as_ref());
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            if let Some(call_id) = non_empty_str(payload, &["call_id", "id"]) {
                events.push(classify_call_output(call_id, payload));
            }
        }
        _ => {}
    }
}

fn extract_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .or_else(|| item.get("input_text"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn normalize_codex_tool_name(raw: &str) -> &str {
    match raw {
        "shell" | "shell_command" | "exec_command" | "local_shell_call" => "Bash",
        "apply_patch" => "Edit",
        other => other,
    }
}

fn decode_args_value(raw: Option<&Value>) -> Option<Value> {
    match raw? {
        obj @ Value::Object(_) => Some(obj.clone()),
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object),
        _ => None,
    }
}

fn extract_apply_patch_path(raw: &str) -> Option<&str> {
    const PREFIXES: [&str; 4] = [
        "*** Update File:",
        "*** Add File:",
        "*** Delete File:",
        "*** Move to:",
    ];
    raw.lines().find_map(|line| {
        let trimmed = line.trim();
        PREFIXES
            .iter()
            .find_map(|p| trimmed.strip_prefix(p))
            .map(str::trim)
            .filter(|p| !p.is_empty())
    })
}

fn join_cmd_array(val: Option<&Value>) -> Option<Value> {
    let words: Vec<&str> = val?.as_array()?.iter().filter_map(Value::as_str).collect();
    (!words.is_empty()).then(|| json!({ "command": words.join(" ") }))
}

fn extract_call_input(kind: &str, payload: &Value) -> Option<Value> {
    if kind == "local_shell_call"
        && let Some(cmd) = join_cmd_array(payload.pointer("/action/command"))
    {
        return Some(cmd);
    }
    let raw_args = payload.get("arguments").or_else(|| payload.get("input"));
    if payload.get("name").and_then(Value::as_str) == Some("apply_patch")
        && let Some(path) = raw_args
            .and_then(Value::as_str)
            .and_then(extract_apply_patch_path)
    {
        return Some(json!({ "file_path": path }));
    }
    let parsed = decode_args_value(raw_args)?;
    if parsed.get("file_path").is_none()
        && parsed.get("path").is_none()
        && let Some(path) = parsed
            .get("patch")
            .or_else(|| parsed.get("input"))
            .and_then(Value::as_str)
            .and_then(extract_apply_patch_path)
    {
        return Some(json!({ "file_path": path }));
    }
    if let Some(cmd) = parsed
        .get("cmd")
        .or_else(|| parsed.get("command"))
        .and_then(Value::as_str)
    {
        return Some(json!({ "command": cmd }));
    }
    join_cmd_array(parsed.get("command")).or(Some(parsed))
}

fn classify_call_output(call_id: &str, payload: &Value) -> Normalized {
    let explicit_err = payload.get("is_error").and_then(Value::as_bool) == Some(true);
    let output_val = payload.get("output");
    let parsed_output = output_val.and_then(|v| match v {
        Value::Object(_) => Some(v.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s).ok(),
        _ => None,
    });
    let exit_nonzero = parsed_output
        .as_ref()
        .and_then(|o| {
            o.pointer("/metadata/exit_code")
                .or_else(|| o.get("exit_code"))
                .and_then(Value::as_i64)
        })
        .is_some_and(|code| code != 0);
    let status_failed = parsed_output
        .as_ref()
        .and_then(|o| o.get("status").and_then(Value::as_str))
        .is_some_and(|s| matches!(s, "failed" | "error"));
    if explicit_err || exit_nonzero || status_failed {
        let raw_err = parsed_output
            .as_ref()
            .and_then(|o| {
                o.get("output")
                    .or_else(|| o.get("error"))
                    .and_then(Value::as_str)
            })
            .or_else(|| output_val.and_then(Value::as_str))
            .unwrap_or("codex tool failed");
        tool_end_event(call_id, Some(clean_error(raw_err)), None, None)
    } else {
        let preview_source = parsed_output
            .as_ref()
            .and_then(|o| {
                o.get("output")
                    .or_else(|| o.get("content"))
                    .or_else(|| o.get("result"))
            })
            .or(output_val);
        tool_end_event(
            call_id,
            None,
            payload.get("duration_ms").and_then(Value::as_u64),
            preview_source.and_then(output_preview_of),
        )
    }
}

fn mask_codex_pane(pane: &str) -> String {
    mask_pane_lines(pane, |line| {
        has_key_assignment(&line.to_lowercase(), "openai_api_key")
            || has_prefixed_token(line.as_bytes(), b"sk-", 8)
    })
}

/// Whether the pane shows Codex's interactive directory trust prompt with no prompt below.
pub fn is_codex_trust_dialog(pane: &str) -> bool {
    let lines = tail_non_empty_lines(pane);
    let text = lines[lines.len().saturating_sub(10)..]
        .join("\n")
        .to_lowercase();
    (text.contains("do you trust the contents of this directory")
        || text.contains("trust this directory"))
        && text.contains("1. yes")
        && find_codex_prompt(&lines).is_none()
}

/// Read the live Codex terminal tail deterministically into [`ScreenReading`].
pub fn read_codex_screen(pane: &str) -> ScreenReading {
    const DETECTOR: TailScreenDetector = TailScreenDetector {
        mask: mask_codex_pane,
        permission: detect_permission_prompt,
        trust: is_codex_trust_dialog,
        busy: is_codex_busy_line,
        error: is_codex_error_line,
        prompt: find_codex_prompt,
        idle_body: is_codex_idle_body,
    };
    DETECTOR.read(pane)
}

fn detect_permission_prompt(lines: &[String]) -> Option<&str> {
    let bottom = &lines[lines.len().saturating_sub(8)..];
    if let Some(confirm) = bottom.iter().rev().find(|line| {
        line.to_lowercase()
            .contains("press enter to confirm or esc to cancel")
    }) {
        return Some(confirm.as_str());
    }
    let joined = bottom.join("\n").to_lowercase();
    let asks = [
        "allow command?",
        "approve this command?",
        "would you like to run",
    ]
    .iter()
    .any(|needle| joined.contains(needle));
    let has_numbered = bottom.iter().any(|line| {
        line.trim_start_matches([' ', '▌', '›', '>'])
            .trim_start()
            .starts_with("1.")
    });
    (asks && has_numbered)
        .then(|| bottom.last().map(String::as_str))
        .flatten()
}

fn is_codex_busy_line(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    lower.contains("esc to interrupt")
        || lower.starts_with("• working")
        || lower.starts_with("• thinking")
        || lower.starts_with("• running")
        || has_braille_spinner(trimmed)
}

fn is_codex_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    trimmed.starts_with('■')
        || lower.starts_with("error:")
        || [
            "api error",
            "stream error",
            "rate limit",
            "unexpected status",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn find_codex_prompt(lines: &[String]) -> Option<(usize, &str)> {
    find_footer_prompt(lines, &['›', '>'], &CODEX_FOOTER_HINTS, |_| false)
}

fn is_codex_idle_body(body: &str) -> bool {
    let trimmed = body.trim();
    trimmed.is_empty() || {
        let lower = trimmed.to_lowercase();
        CODEX_PLACEHOLDERS
            .iter()
            .any(|hint| lower.starts_with(hint))
    }
}
