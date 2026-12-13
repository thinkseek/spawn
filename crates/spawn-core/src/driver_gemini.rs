//! Google Gemini CLI driver (`gemini`), interactive in a terminal under Herdr
//! (issue #383, Wave 2B-2).
//!
//! Pure domain rules following the [`crate::driver::AgentDriver`] 3-hook seam
//! and the declarative [`crate::driver::ScreenSpec`] tables: launch planning,
//! incremental JSONL/stream parsing into canonical Spawn events, deterministic
//! terminal-tail classification, static dialog and hard-block rule tables,
//! safe session identifiers, and a non-secret environment allowlist. Performs
//! no IO and reads no clock.
//!
//! The parsers are grounded in the upstream Gemini CLI schemas
//! (`google-gemini/gemini-cli`):
//!
//! - `gemini --output-format stream-json` emits newline-delimited events with
//!   `type` in `init | message | tool_use | tool_result | error | result`
//!   (`packages/core/src/output/types.ts`);
//! - the interactive TUI appends its full conversation to
//!   `~/.gemini/tmp/<project>/chats/` as JSONL: a metadata record carrying
//!   `sessionId`, then `MessageRecord` lines (`type` is `user | gemini | info |
//!   error | warning`; gemini records carry `toolCalls`, `tokens` and `model`),
//!   and append-only `$patch` / `$set` / `$rewindTo` records
//!   (`packages/core/src/services/chatRecordingTypes.ts` and
//!   `chatRecordingService.ts`). Main-session files are named
//!   `session-<timestamp>-<first-8-of-session-id>.jsonl`; subagent sessions
//!   use `<session-id>.jsonl` below the parent session's directory.
//!
//! Like Codex and agy, Gemini has no deny rules of its own that Spawn hands
//! over at launch, so [`crate::driver::Guard::Sandbox`] is the boundary: the
//! Bridge starts it only inside the host filesystem view (`bwrap`), or refuses
//! it (`engine_unavailable`) on a host that requires one and has none.

use serde_json::Value;

use crate::command::is_model_label;
use crate::driver::{
    AgentDriver, DialogGuard, DialogOutcome, DialogRule, DriverSpec, DriverTraits, EngineHome,
    EngineLaunch, Guard, HardBlockRule, LaunchPlan, LineCursor, LineFacts, NativeSessionHook,
    RuleMatch, ScreenSpec, SessionBinding, StartRefusalRule, TurnSource, parse_cli_version,
    plain_session_id, sanitize_worker_key, tail_non_empty_lines, version_matches_tested,
};
use crate::event::EventKind;
use crate::id::WorkspaceId;
use crate::ingest::{Normalized, output_preview_of, tool_summary, utc_ms};
use crate::message::markers;
use crate::redact::redact;
use crate::screen::{ScreenReading, ScreenState, drop_agy_account_lines, strip_ansi};
use crate::server_error::fnv1a64;

/// Wire identifier for the Gemini CLI driver.
pub const GEMINI_ID: &str = "gemini";

/// Human-readable title for the Gemini CLI driver.
pub const GEMINI_TITLE: &str = "Gemini CLI";

/// Default Gemini home directory relative to `$HOME` (`SPAWN_GEMINI_HOME`
/// overrides): upstream's `Storage::getGlobalGeminiDir` is `$HOME/.gemini`,
/// holding `settings.json`, `oauth_creds.json` and the `tmp/` session tree.
pub const GEMINI_HOME: &str = ".gemini";

/// Gemini CLI `major.minor` releases Spawn's parser and screen rules were
/// live-verified against. Empty for this registration slice: the contract
/// fixtures below are derived from the upstream stream/chat schemas, and a
/// live pane capture plus `gemini --version` probe is the follow-up that adds
/// the first entry (the same discipline [`crate::driver::CLAUDE_SPEC`] uses).
pub const GEMINI_TESTED: &[&str] = &[];

/// Explicit non-secret environment variable allowlist forwarded to Gemini
/// launches.
///
/// Credentials (`GEMINI_API_KEY`, `GOOGLE_API_KEY`, OAuth tokens) are
/// deliberately excluded: authentication lives in the host's configured
/// `~/.gemini/oauth_creds.json` (or the sandboxed relay environment), and the
/// filesystem view keeps the engine off the host's other credentials.
pub const GEMINI_ENV_ALLOWLIST: &[&str] = &[
    "HOME", "PATH", "TERM", "LANG", "LC_ALL", "NO_COLOR", "TMPDIR",
];

/// Maximum error message characters retained in normalized events.
const MAX_ERROR_CHARS: usize = 2000;

/// Maximum terminal excerpt evidence characters retained in [`ScreenReading`].
const MAX_EVIDENCE_CHARS: usize = 200;

/// Minimum token length for plain-text reported session IDs.
const MIN_PLAIN_SESSION_LEN: usize = 8;

/// Uncaptured dialog escalation reason (fail-closed until a live Gemini pane
/// is captured and a keyed answer is verified, per the resolver table's
/// evidence discipline).
const GEMINI_UNCAPTURED: &str = "no captured screen of this dialog yet: a person answers it";

/// Declarative dialog rules for Gemini (`#383`). All rows currently
/// fail-closed to human escalation: the launch flags skip Gemini's own trust
/// and approval gates (`--skip-trust`, `--approval-mode yolo`) inside the
/// sandbox, and any dialog the screen still shows is one nobody has seen work
/// live through Spawn's resolver.
pub const GEMINI_DIALOG_RULES: &[DialogRule] = &[
    // FolderTrustDialog: "Do you trust the files in this folder?" with
    // "Trust folder (<name>)", "Trust parent folder (<parent>)", "Don't trust".
    DialogRule {
        engine: GEMINI_ID,
        rule: RuleMatch::Exact("folder_trust"),
        kind: Some("trust"),
        guard: DialogGuard::Always,
        outcome: DialogOutcome::Escalate(GEMINI_UNCAPTURED),
    },
    // ToolConfirmationMessage ("Action Required"): "Allow once",
    // "Allow for this session", "Allow this command for all future sessions",
    // "No, suggest changes (esc)".
    DialogRule {
        engine: GEMINI_ID,
        rule: RuleMatch::Exact("tool_confirmation"),
        kind: Some("permission"),
        guard: DialogGuard::Always,
        outcome: DialogOutcome::Escalate(GEMINI_UNCAPTURED),
    },
    // Generic host manifest permission rule.
    DialogRule {
        engine: GEMINI_ID,
        rule: RuleMatch::Exact("permission_prompt"),
        kind: None,
        guard: DialogGuard::Always,
        outcome: DialogOutcome::Escalate(GEMINI_UNCAPTURED),
    },
    // LoopDetectionConfirmation ("Loop detected, stopping execution").
    DialogRule {
        engine: GEMINI_ID,
        rule: RuleMatch::Exact("loop_detection"),
        kind: Some("confirm"),
        guard: DialogGuard::Always,
        outcome: DialogOutcome::Escalate(GEMINI_UNCAPTURED),
    },
];

/// Declarative hard-block tail rules evaluated on Gemini panes (`#383`).
/// The generic login/rate/quota/update needles shared by every driver are
/// kept explicit here, plus Gemini/Google-API-specific strings from the
/// upstream auth and error paths.
pub const GEMINI_HARD_BLOCK_RULES: &[HardBlockRule] = &[
    HardBlockRule {
        needle: "please run /login",
        reason: "login required",
    },
    HardBlockRule {
        needle: "login required",
        reason: "login required",
    },
    HardBlockRule {
        needle: "not logged in",
        reason: "login required",
    },
    HardBlockRule {
        needle: "gemini_api_key",
        reason: "login required",
    },
    HardBlockRule {
        needle: "api_key_invalid",
        reason: "login required",
    },
    HardBlockRule {
        needle: "api key not valid",
        reason: "login required",
    },
    HardBlockRule {
        needle: "invalid api key",
        reason: "login required",
    },
    HardBlockRule {
        needle: "oauth token has expired",
        reason: "login expired",
    },
    HardBlockRule {
        needle: "authentication_error",
        reason: "login expired",
    },
    HardBlockRule {
        needle: "invalid_grant",
        reason: "login expired",
    },
    HardBlockRule {
        needle: "rate limit reached",
        reason: "rate limit",
    },
    HardBlockRule {
        needle: "rate limit exceeded",
        reason: "rate limit",
    },
    HardBlockRule {
        needle: "rate_limit_error",
        reason: "rate limit",
    },
    HardBlockRule {
        needle: "rate_limit_exceeded",
        reason: "rate limit",
    },
    HardBlockRule {
        needle: "too many requests",
        reason: "rate limit",
    },
    HardBlockRule {
        needle: "usage limit reached",
        reason: "quota reached",
    },
    HardBlockRule {
        needle: "quota exceeded",
        reason: "quota reached",
    },
    HardBlockRule {
        needle: "exceeded your quota",
        reason: "quota reached",
    },
    HardBlockRule {
        needle: "resource_exhausted",
        reason: "quota reached",
    },
    HardBlockRule {
        needle: "resource has been exhausted",
        reason: "quota reached",
    },
    HardBlockRule {
        needle: "update required",
        reason: "update required",
    },
    HardBlockRule {
        needle: "please update to continue",
        reason: "update required",
    },
];

/// Fatal startup refusal phrases printed when Gemini declines to run as
/// configured (model unknown or no credential). Matched against the masked
/// tail lines by [`crate::driver::ScreenSpec::start_refusal`].
const GEMINI_START_REFUSALS: [&str; 6] = [
    "must specify the gemini_api_key",
    "api key not valid",
    "model_not_found",
    "model is not supported",
    "unknown model",
    "invalid model",
];

/// Idle placeholder text in Gemini's `InputPrompt` (the default placeholder
/// is `  Type your message or @path/to/file`).
const GEMINI_PLACEHOLDERS: [&str; 3] = [
    "type your message or @path/to/file",
    "type your message",
    "ask gemini",
];

/// Footer tokens that identify a real Gemini TUI status bar below the input
/// line: the `context` column header, the `NN% used` context display, and the
/// sandbox indicator. The model column usually names a `gemini-*` label.
const GEMINI_FOOTER_HINTS: [&str; 6] = [
    "% used",
    "context",
    "gemini-",
    "no sandbox",
    "all tools",
    "current process",
];

/// Google API key prefix (`AIza` + 35 URL-safe characters, 39 total).
const GOOGLE_API_KEY_PREFIX: &[u8] = b"AIza";

/// Gemini CLI driver registered alongside Claude Code, agy and Codex.
#[derive(Debug, Clone, Copy, Default)]
pub struct GeminiDriver;

/// Validate that `native` is safe to embed in paths and CLI resume arguments.
///
/// Gemini's own `--session-id` coerce accepts only `[A-Za-z0-9-_]+`; the
/// shared [`plain_session_id`] rule is exactly that charset with a 128-char
/// cap, and the extra leading-dash/dot checks keep the id from becoming a flag
/// or a path component trick.
#[must_use]
pub fn is_safe_gemini_session_id(native: &str) -> bool {
    plain_session_id(native) && !native.starts_with('-') && !native.starts_with('.')
}

/// Validate that `model` is a safe Gemini model identifier for `--model`.
#[must_use]
pub fn is_safe_gemini_model(model: &str) -> bool {
    is_model_label(model.trim())
}

/// Filter `(key, value)` environment pairs to [`GEMINI_ENV_ALLOWLIST`],
/// dropping empty values and any string carrying NUL/CR/LF control characters,
/// and de-duplicating by key (last value wins, matching the Bridge's own
/// environment merge).
pub fn filter_gemini_env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut allowed = Vec::new();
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
            .find(|(existing_key, _): &&mut (String, String)| existing_key == key)
        {
            existing.1 = clean.to_string();
        } else {
            allowed.push((key.to_string(), clean.to_string()));
        }
    }
    allowed
}

/// Build safe CLI arguments for the interactive Gemini CLI.
///
/// Prompt delivery stays strictly separate (the Bridge types the prompt into
/// the Herdr terminal pane, as for every driver). A resume names the native
/// session UUID (`gemini --resume <id>`; upstream also accepts `latest` and an
/// index, but Spawn always passes a validated id). The model is the launch's
/// `model_label` or the home's `SPAWN_GEMINI_MODEL`. The fixed flags skip
/// Gemini's own workspace trust and tool approval gates for this session: the
/// Spawn filesystem view is the security boundary ([`Guard::Sandbox`]), and
/// the declarative dialog/hard-block tables remain the backstop.
pub fn gemini_arguments(model: Option<&str>, resume: Option<&str>) -> Vec<String> {
    let resume_id = resume
        .map(str::trim)
        .filter(|id| is_safe_gemini_session_id(id));
    let mut arguments = Vec::new();
    if let Some(id) = resume_id {
        arguments.push("--resume".to_string());
        arguments.push(id.to_string());
    }
    if let Some(label) = model.map(str::trim).filter(|m| is_safe_gemini_model(m)) {
        arguments.push("--model".to_string());
        arguments.push(label.to_string());
    }
    arguments.extend([
        "--approval-mode".to_string(),
        "yolo".to_string(),
        "--skip-trust".to_string(),
    ]);
    arguments
}

/// The environment a Gemini launch needs of its own.
///
/// Upstream resolves its state as `$HOME/.gemini` and has no `GEMINI_HOME`
/// override (verified against `Storage::getGlobalGeminiDir`). For the standard
/// `<home>/.gemini` EngineHome layout, pin `HOME` to its parent so the
/// isolated home is the one Gemini reads; a custom `SPAWN_GEMINI_HOME` that
/// does not end in `/.gemini` is left to the host view wiring (the engine's
/// transcript paths still resolve below `home.sessions`).
fn gemini_launch_environment(home: &EngineHome) -> Vec<(String, String)> {
    let sessions = home.sessions.trim().trim_end_matches('/');
    let Some(parent) = sessions.strip_suffix("/.gemini") else {
        return Vec::new();
    };
    let parent = parent.trim_end_matches('/');
    if parent.is_empty() || !parent.starts_with('/') {
        return Vec::new();
    }
    filter_gemini_env(&[("HOME", parent)])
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
        let cleaned = sanitize_worker_key(native)
            .chars()
            .map(|c| if c == '.' { '_' } else { c })
            .collect::<String>();
        if cleaned.is_empty() {
            "invalid".to_string()
        } else {
            cleaned
        }
    };
    let base = home.sessions.trim().trim_end_matches('/');
    // Logical canonical chat log below the Gemini home. The physical main
    // session file additionally carries the project-slug segment and a
    // `session-<timestamp>-<short8>` prefix; host discovery resolves those
    // (see [`is_gemini_chat_filename`]), exactly as Codex's nested rollouts.
    format!("{base}/tmp/chats/{safe}.jsonl")
}

#[allow(clippy::unnecessary_wraps)]
fn gemini_scan_dir_for(home: &EngineHome, _worker_id: Option<&str>) -> Option<String> {
    let base = home.sessions.trim().trim_end_matches('/');
    (!base.is_empty()).then(|| format!("{base}/tmp"))
}

/// Whether `name` is a Gemini chat session file belonging to session `native`.
///
/// Accepts both the subagent/legacy flat `<native>.jsonl` and the main-session
/// `session-<timestamp>-<first-8-of-native>.jsonl` naming (including the
/// collision suffix `session-<timestamp>-<n>-<short8>.jsonl`).
#[must_use]
pub fn is_gemini_chat_filename(name: &str, native: &str) -> bool {
    if !is_safe_gemini_session_id(native) {
        return false;
    }
    if name == format!("{native}.jsonl") {
        return true;
    }
    let short: String = native.chars().take(8).collect();
    name.starts_with("session-") && name.ends_with(&format!("-{short}.jsonl"))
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
        let model = launch.model.or(home.model.as_deref());
        let resume = launch.session.resumed();
        LaunchPlan {
            program: home.program.clone(),
            arguments: gemini_arguments(model, resume),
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
    /// prefixed `gemini-cli 0.32.0`).
    #[must_use]
    pub fn version(answer: &str) -> Option<String> {
        parse_cli_version(answer)
    }

    /// Whether `version`'s `major.minor` is one Spawn was checked against
    /// ([`GEMINI_TESTED`], empty until a live verification).
    #[must_use]
    pub fn version_tested(version: &str) -> bool {
        version_matches_tested(version, GEMINI_TESTED)
    }
}

/// Extract a reported native Gemini session id from a stream/JSONL line or a
/// plain pane line.
fn reported_session_from_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        // stream-json `init` event: {"type":"init","session_id":"<uuid>",...}
        if value.get("type").and_then(Value::as_str) == Some("init")
            && let Some(id) = value.get("session_id").and_then(Value::as_str)
        {
            return safe_session(id);
        }
        // Chat session metadata record: {"sessionId":"<uuid>","projectHash":...}
        if let Some(id) = value.get("sessionId").and_then(Value::as_str) {
            return safe_session(id);
        }
        // Headless `--output-format json` envelope: {"session_id":...,"response":...,"stats":...}
        if value.get("session_id").is_some()
            && (value.get("response").is_some()
                || value.get("stats").is_some()
                || value.get("error").is_some())
            && let Some(id) = value.get("session_id").and_then(Value::as_str)
        {
            return safe_session(id);
        }
    }

    let plain = strip_ansi(line);
    let lower = plain.to_lowercase();
    for needle in ["session id:", "session-id:", "gemini --resume "] {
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

fn safe_session(id: &str) -> Option<String> {
    is_safe_gemini_session_id(id).then(|| id.to_string())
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

fn line_hash(line: &str) -> String {
    format!("{:016x}", fnv1a64(line))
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

/// Parse one Gemini transcript/stream line into normalized Spawn domain
/// events. Non-JSON and unrecognized lines count toward the cursor and yield
/// no events (the same fail-open-to-nothing behavior as the Codex driver).
pub fn gemini_line(line: &str, cursor: &mut LineCursor) -> LineFacts {
    cursor.lines = cursor.lines.saturating_add(1);
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return LineFacts::default();
    };
    let line_key = format!("gemini:{}:{}", cursor.lines, line_hash(line));
    let mut facts = LineFacts::default();

    if is_chat_message_record(&value) {
        parse_chat_message(&value, &line_key, &mut facts.events);
    } else if let Some(kind) = value.get("type").and_then(Value::as_str) {
        match kind {
            "message" => parse_stream_message(&value, &line_key, &mut facts.events),
            "tool_use" => parse_stream_tool_use(&value, &mut facts.events),
            "tool_result" => parse_stream_tool_result(&value, &mut facts.events),
            "error" => parse_stream_error(&value, &line_key, &mut facts.events),
            "result" => parse_stream_result(&value, &line_key, &mut facts.events),
            // `init` events name the session (read by
            // [`reported_session_from_line`]) and the model but carry no
            // domain events; unknown stream types are ignored likewise.
            _ => {}
        }
    } else if value.get("stats").is_some()
        || value.get("response").is_some()
        || value.get("error").is_some()
    {
        // Headless `--output-format json` single envelope.
        parse_json_output(&value, &line_key, &mut facts.events);
    }

    // Append-only session patches carry tool result updates.
    if value.get("$patch").is_some() {
        parse_patch_record(&value, &mut facts.events);
    }
    facts
}

/// A chat `MessageRecord`: has `content` and one of the record `type` tags
/// (`user | gemini | info | error | warning`). Stream events share the `type`
/// field but use the `init|message|tool_use|...` vocabulary and never carry
/// the chat record's `content` PartListUnion.
fn is_chat_message_record(value: &Value) -> bool {
    value.get("content").is_some()
        && matches!(
            value.get("type").and_then(Value::as_str),
            Some("user" | "gemini" | "info" | "error" | "warning")
        )
}

fn parse_stream_message(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let role = value.get("role").and_then(Value::as_str).unwrap_or("");
    let content = value.get("content").and_then(Value::as_str).unwrap_or("");
    if role == "user" {
        push_user_message_events(content, line_key, events);
    }
    // Assistant `message` events (including `delta` fragments) are model text;
    // canonical Spawn events carry usage/turn boundaries from `result` and
    // the chat records, not assistant prose.
}

fn parse_stream_tool_use(value: &Value, events: &mut Vec<Normalized>) {
    let Some(id) = value
        .get("tool_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let raw_name = value
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let tool_name = normalize_gemini_tool_name(raw_name);
    let parameters = value.get("parameters");
    events.push(keyed(
        EventKind::ToolStarted {
            summary: tool_summary(tool_name, parameters),
            tool_name: tool_name.to_string(),
            tool_use_id: id.to_string(),
            summary_whole: false,
        },
        format!("{id}:started"),
    ));
}

fn parse_stream_tool_result(value: &Value, events: &mut Vec<Normalized>) {
    let Some(id) = value
        .get("tool_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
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
        events.push(keyed(
            EventKind::ToolFailed {
                tool_use_id: id.to_string(),
                error: clean_error(raw),
            },
            format!("{id}:ended"),
        ));
    } else {
        let preview = value.get("output").and_then(output_preview_of);
        events.push(keyed(
            EventKind::ToolCompleted {
                tool_use_id: id.to_string(),
                duration_ms: None,
                output_preview: preview,
            },
            format!("{id}:ended"),
        ));
    }
}

fn parse_stream_error(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    // Severity `warning` (loop detected, blocked execution) is non-fatal and
    // has no canonical event; only `error` ends a model turn with a cause.
    if value.get("severity").and_then(Value::as_str) != Some("error") {
        return;
    }
    let raw = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("gemini stream error");
    events.push(keyed(
        EventKind::TurnFailed {
            error: clean_error(raw),
            status: None,
            error_kind: Some("gemini_error".to_string()),
        },
        format!("{line_key}:error"),
    ));
}

fn parse_stream_result(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    if value.get("status").and_then(Value::as_str) == Some("error")
        && let Some(raw) = value.pointer("/error/message").and_then(Value::as_str)
    {
        events.push(keyed(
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
    if let Some(stats) = value.get("stats") {
        push_stream_usage(stats, value, line_key, events);
    }
    let (input, output) = stats_token_pair(value.get("stats"));
    events.push(keyed(
        EventKind::TurnStopped {
            input_tokens: input,
            output_tokens: output,
        },
        format!("{line_key}:stopped"),
    ));
}

fn parse_json_output(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    if let Some(error) = value.get("error") {
        let raw = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .unwrap_or("gemini run failed");
        events.push(keyed(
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
    if let Some(stats) = value.get("stats") {
        push_stream_usage(stats, value, line_key, events);
    }
    let (input, output) = stats_token_pair(value.get("stats"));
    events.push(keyed(
        EventKind::TurnStopped {
            input_tokens: input,
            output_tokens: output,
        },
        format!("{line_key}:stopped"),
    ));
}

/// Aggregate a `StreamStats` object (`input_tokens`/`output_tokens`/`cached`
/// plus a per-model `models` map) into one canonical usage event.
fn push_stream_usage(
    stats: &Value,
    envelope: &Value,
    line_key: &str,
    events: &mut Vec<Normalized>,
) {
    let input = stats
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = stats
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = stats.get("cached").and_then(Value::as_u64).unwrap_or(0);
    if input == 0 && output == 0 && cached == 0 {
        return;
    }
    let Some(at_ms) = envelope
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(utc_ms)
    else {
        return;
    };
    let model = stats
        .get("models")
        .and_then(Value::as_object)
        .and_then(|models| models.keys().next())
        .map(String::as_str)
        .filter(|m| !m.is_empty())
        .unwrap_or(GEMINI_ID);
    let message_id = format!("{line_key}:usage");
    events.push(keyed(
        EventKind::ModelUsage {
            message_id: message_id.clone(),
            model: model.to_string(),
            at_ms,
            input_tokens: input,
            output_tokens: output,
            cache_write_tokens: 0,
            cache_read_tokens: cached,
        },
        message_id,
    ));
}

fn stats_token_pair(stats: Option<&Value>) -> (Option<u64>, Option<u64>) {
    let Some(stats) = stats else {
        return (None, None);
    };
    let input = stats.get("input_tokens").and_then(Value::as_u64);
    let output = stats.get("output_tokens").and_then(Value::as_u64);
    match (input, output) {
        (Some(0), Some(0)) => (None, None),
        _ => (input, output),
    }
}

fn parse_chat_message(value: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let msg_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    match msg_type {
        "user" => {
            let text = extract_part_text(value.get("content"));
            push_user_message_events(&text, line_key, events);
        }
        "error" | "warning" => {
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
            if let Some(calls) = value.get("toolCalls").and_then(Value::as_array) {
                for call in calls {
                    push_tool_call_record(call, events);
                }
            }
            if let Some(tokens) = value.get("tokens") {
                push_chat_usage(value, tokens, line_key, events);
            }
            // A gemini record without tool calls is the final text answer of
            // the turn; tool-call steps keep the turn open for their results.
            let has_tool_calls = value
                .get("toolCalls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty());
            if !has_tool_calls {
                let input = value
                    .get("tokens")
                    .and_then(|t| t.get("input"))
                    .and_then(Value::as_u64);
                let output = value
                    .get("tokens")
                    .and_then(|t| t.get("output"))
                    .and_then(Value::as_u64);
                events.push(keyed(
                    EventKind::TurnStopped {
                        input_tokens: input,
                        output_tokens: output,
                    },
                    format!("{line_key}:stopped"),
                ));
            }
        }
        // "info" records are narration/status, not canonical domain events.
        _ => {}
    }
}

fn push_chat_usage(message: &Value, tokens: &Value, line_key: &str, events: &mut Vec<Normalized>) {
    let input = tokens.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = tokens.get("output").and_then(Value::as_u64).unwrap_or(0);
    let cached = tokens.get("cached").and_then(Value::as_u64).unwrap_or(0);
    if input == 0 && output == 0 && cached == 0 {
        return;
    }
    let Some(at_ms) = message
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(utc_ms)
    else {
        return;
    };
    let model = message
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .unwrap_or(GEMINI_ID);
    let message_id = format!("{line_key}:usage");
    events.push(keyed(
        EventKind::ModelUsage {
            message_id: message_id.clone(),
            model: model.to_string(),
            at_ms,
            input_tokens: input,
            output_tokens: output,
            cache_write_tokens: 0,
            cache_read_tokens: cached,
        },
        message_id,
    ));
}

/// Emit the started/completed/failed events for one chat `ToolCallRecord`.
fn push_tool_call_record(call: &Value, events: &mut Vec<Normalized>) {
    let Some(id) = call
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let raw_name = call
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let tool_name = normalize_gemini_tool_name(raw_name);
    let args = call.get("args");
    events.push(keyed(
        EventKind::ToolStarted {
            summary: tool_summary(tool_name, args),
            tool_name: tool_name.to_string(),
            tool_use_id: id.to_string(),
            summary_whole: false,
        },
        format!("{id}:started"),
    ));

    let status = call.get("status").and_then(Value::as_str);
    let result = call.get("result");
    let final_state = matches!(status, Some("success" | "error" | "cancelled"))
        || result.is_some_and(|r| !r.is_null());
    if !final_state {
        return;
    }
    if status == Some("error") {
        let raw = tool_result_text(result).unwrap_or_else(|| "gemini tool call failed".to_string());
        events.push(keyed(
            EventKind::ToolFailed {
                tool_use_id: id.to_string(),
                error: clean_error(&raw),
            },
            format!("{id}:ended"),
        ));
    } else if status == Some("cancelled") {
        events.push(keyed(
            EventKind::ToolFailed {
                tool_use_id: id.to_string(),
                error: "gemini tool call cancelled".to_string(),
            },
            format!("{id}:ended"),
        ));
    } else {
        events.push(keyed(
            EventKind::ToolCompleted {
                tool_use_id: id.to_string(),
                duration_ms: None,
                output_preview: result.and_then(output_preview_of),
            },
            format!("{id}:ended"),
        ));
    }
}

/// Apply an append-only `$patch` record's tool-result updates.
fn parse_patch_record(value: &Value, events: &mut Vec<Normalized>) {
    let patch = value.get("$patch").unwrap_or(value);
    let mut patches: Vec<&Value> = Vec::new();
    if let Some(calls) = patch.get("toolCalls").and_then(Value::as_array) {
        patches.extend(calls);
    }
    if let Some(updates) = patch.get("updates").and_then(Value::as_array) {
        for update in updates {
            if let Some(calls) = update.get("toolCalls").and_then(Value::as_array) {
                patches.extend(calls);
            }
        }
    }
    for patch_call in patches {
        let Some(id) = patch_call
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(result) = patch_call.get("result") else {
            continue;
        };
        if result.is_null() {
            continue;
        }
        // Patches carry only `{id, result}`; the loader reconstructs status
        // from the full record. A result whose text carries an explicit error
        // is a failure; otherwise it is a completed call with a preview.
        let preview_text = tool_result_text(Some(result));
        let failed = preview_text.as_deref().is_some_and(is_error_result_text);
        if failed {
            events.push(keyed(
                EventKind::ToolFailed {
                    tool_use_id: id.to_string(),
                    error: clean_error(preview_text.as_deref().unwrap_or("gemini tool failed")),
                },
                format!("{id}:ended"),
            ));
        } else {
            events.push(keyed(
                EventKind::ToolCompleted {
                    tool_use_id: id.to_string(),
                    duration_ms: None,
                    output_preview: output_preview_of(result),
                },
                format!("{id}:ended"),
            ));
        }
    }
}

/// Extract plain text from a Gemini `PartListUnion` content/result value:
/// a bare string, or an array of parts carrying `text`.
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

/// Conservative error marker for patched tool results that lack a status.
fn is_error_result_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.starts_with("error:")
        || lower.contains("\nerror:")
        || lower.contains("tool execution error")
        || lower.contains("command failed with exit code")
}

fn push_user_message_events(text: &str, line_key: &str, events: &mut Vec<Normalized>) {
    events.push(keyed(
        EventKind::MessageReceived {},
        format!("{line_key}:received"),
    ));
    for command_id in markers(text) {
        events.push(keyed(
            EventKind::MessageTaken { command_id },
            format!("{line_key}:taken:{}", command_id.0),
        ));
    }
}

/// Canonicalize upstream Gemini tool names to the names Spawn's summary and
/// accounting helpers already understand (the same normalization the Codex
/// driver applies). Unknown names pass through unchanged.
fn normalize_gemini_tool_name(raw: &str) -> &str {
    match raw {
        // packages/core/src/tools/definitions/base-declarations.ts
        "run_shell_command" | "shell" | "bash" | "execute_command" => "Bash",
        // EDIT_TOOL_NAME is the string "replace".
        "replace" | "edit" => "Edit",
        "glob" => "Glob",
        "google_web_search" | "web_search" | "search_web" => "WebSearch",
        other => other,
    }
}

/// Mask e-mail/account lines and API-key-bearing lines from Gemini terminal
/// excerpts (fail-closed policy like the Codex pane mask).
fn mask_gemini_pane(pane: &str) -> String {
    let no_account = drop_agy_account_lines(pane);
    let mut kept = String::with_capacity(no_account.len());
    for line in no_account.lines() {
        let stripped = strip_ansi(line);
        if contains_sensitive_gemini_line(&stripped) {
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

fn contains_sensitive_gemini_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    if has_key_assignment(&lower, "gemini_api_key") || has_key_assignment(&lower, "google_api_key")
    {
        return true;
    }
    let bytes = line.as_bytes();
    // Google API keys: `AIza` + at least 30 URL-safe characters (real keys
    // carry 35 after the prefix).
    for (idx, window) in bytes.windows(4).enumerate() {
        if window != GOOGLE_API_KEY_PREFIX {
            continue;
        }
        let boundary_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let rest_len = bytes[idx + 4..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            .count();
        if boundary_ok && rest_len >= 30 {
            return true;
        }
    }
    // OAuth access tokens (`ya29.…`) and OpenAI-style `sk-…` secrets.
    if lower.contains("ya29.") {
        return true;
    }
    for (idx, window) in bytes.windows(3).enumerate() {
        if window != b"sk-" {
            continue;
        }
        let boundary_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let rest_len = bytes[idx + 3..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            .count();
        if boundary_ok && rest_len >= 8 {
            return true;
        }
    }
    false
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

/// Whether the pane tail shows Gemini's folder trust dialog with no input
/// prompt below it.
#[must_use]
pub fn is_gemini_trust_dialog(pane: &str) -> bool {
    let lines = tail_non_empty_lines(pane);
    let bottom = &lines[lines.len().saturating_sub(12)..];
    let text = bottom.join("\n").to_lowercase();
    let asks_trust = text.contains("do you trust the files in this folder");
    let has_choice = text.contains("trust folder")
        || text.contains("trust parent folder")
        || text.contains("don't trust");
    asks_trust && has_choice && find_gemini_prompt(&lines).is_none()
}

/// Read the live Gemini terminal tail deterministically into a
/// [`ScreenReading`]. Unrecognized layouts stay fail-closed [`ScreenState::Unknown`]
/// (the Bridge types nothing into a pane it cannot read).
#[must_use]
pub fn read_gemini_screen(pane: &str) -> ScreenReading {
    let masked = mask_gemini_pane(pane);
    let lines = tail_non_empty_lines(&masked);
    if lines.is_empty() {
        return ScreenReading::unknown();
    }
    if let Some(permission) = detect_permission_prompt(&lines) {
        return reading(ScreenState::Permission, permission);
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
    let bottom = &lines[lines.len().saturating_sub(10)..];
    let joined = bottom.join("\n").to_lowercase();
    let has_allow_once = joined.contains("allow once");
    let has_decline = joined.contains("no, suggest changes");
    let asks_action = joined.contains("action required")
        || joined.contains("allow gemini")
        || joined.contains("do you want to allow");
    if has_allow_once && (has_decline || joined.contains("allow for this session") || asks_action) {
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

fn detect_busy_tail(lines: &[String]) -> Option<&str> {
    let bottom = &lines[lines.len().saturating_sub(4)..];
    bottom
        .iter()
        .rev()
        .find(|line| is_gemini_busy_line(line))
        .map(String::as_str)
}

fn is_gemini_busy_line(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    if lower.contains("esc to cancel")
        || lower.contains("thinking...")
        || lower.contains("responding")
    {
        return true;
    }
    trimmed
        .chars()
        .next()
        .is_some_and(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch))
}

fn is_gemini_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    let lower = trimmed.to_lowercase();
    trimmed.starts_with('✖')
        || trimmed.starts_with('■')
        || trimmed.starts_with('×')
        || lower.starts_with("error:")
        || lower.contains("api error")
        || lower.contains("stream error")
        || lower.contains("rate limit")
        || lower.contains("resource exhausted")
        || lower.contains("authentication")
        || lower.contains("invalid api key")
}

fn activity_before(lines: &[String], prompt_idx: usize) -> &[String] {
    let start = prompt_idx.saturating_sub(4);
    &lines[start..prompt_idx]
}

/// Find Gemini's input line (`> ` prefix from `InputPrompt`), returning its
/// index and the trimmed body. The default placeholder is accepted without a
/// footer; a typed body requires a Gemini footer below so quoted `>` output
/// cannot be mistaken for the prompt.
fn find_gemini_prompt(lines: &[String]) -> Option<(usize, &str)> {
    let has_footer_below = |idx: usize| {
        lines[idx + 1..].iter().any(|line| {
            let lower = line.to_lowercase();
            GEMINI_FOOTER_HINTS.iter().any(|hint| lower.contains(hint))
        })
    };
    for (idx, line) in lines.iter().enumerate().rev() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix('>') else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let body = rest.trim();
        if is_gemini_placeholder(body) || has_footer_below(idx) {
            return Some((idx, body));
        }
    }
    None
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
