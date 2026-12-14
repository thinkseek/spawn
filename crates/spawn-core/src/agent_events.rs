//! Agent Runtime multi-source event fusion, content-based session schema

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ingest::utc_ms;
use crate::redact::redact;

/// Maximum Unicode scalar values kept in any free-text summary field.
pub const MAX_SUMMARY_CHARS: usize = 300;

/// Maximum events retained by default when callers do not pass an explicit cap.
pub const DEFAULT_FUSED_EVENT_LIMIT: usize = 100;

/// Coding-agent engine identified in a host terminal or native session log.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "engine", rename_all = "snake_case")]
pub enum AgentEngine {
    /// Anthropic Claude Code CLI (`claude`).
    Claude {},
    /// Antigravity CLI (`agy`).
    Agy {},
    /// OpenAI Codex CLI (`codex`).
    Codex {},
    /// OpenCode CLI (`opencode`).
    OpenCode {},
    /// Google Gemini CLI (`gemini`).
    Gemini {},
    /// Any other interactive coding CLI identified by executable basename.
    Generic {
        /// Executable basename identifying the generic coding CLI.
        name: String,
    },
}

impl AgentEngine {
    /// Canonical lowercase engine identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Claude {} => "claude",
            Self::Agy {} => "agy",
            Self::Codex {} => "codex",
            Self::OpenCode {} => "opencode",
            Self::Gemini {} => "gemini",
            Self::Generic { name } => name.as_str(),
        }
    }

    /// Match a known agent CLI binary basename (case-sensitive POSIX executable name).
    #[must_use]
    pub fn from_binary_name(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude {}),
            "agy" => Some(Self::Agy {}),
            "codex" => Some(Self::Codex {}),
            "opencode" => Some(Self::OpenCode {}),
            "gemini" => Some(Self::Gemini {}),
            _ => None,
        }
    }

    /// Construct a [`Self::Generic`] variant if `name` is a clean safe token
    #[must_use]
    pub fn generic(name: &str) -> Option<Self> {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 64
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return None;
        }
        Some(
            Self::from_binary_name(trimmed).unwrap_or_else(|| Self::Generic {
                name: trimmed.to_string(),
            }),
        )
    }
}

/// Format of an auto-discovered native agent session/transcript file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionFileFormat {
    /// Claude Code `$CLAUDE_CONFIG_DIR/projects/<ws>/<id>.jsonl`.
    ClaudeJsonl,
    /// Codex rollout JSONL (`YYYY/MM/DD/rollout-*.jsonl` or flat JSONL).
    CodexRolloutJsonl,
    /// Antigravity CLI (`agy`) `transcript_full.jsonl` or `transcript.jsonl`.
    AgyFullJsonl,
    /// OpenCode session JSONL log.
    OpenCodeJsonl,
    /// Generic structured agent JSONL log.
    GenericJsonl,
}

/// Mechanism that discovered the native session file for a live process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDiscoveryMethod {
    /// Reflected directly from an open file descriptor under `/proc/<pid>/fd/*`.
    ProcessOpenFd,
    /// Matched dynamically from target process `cwd` and non-secret env roots.
    ProcessEnvAndCwd,
    /// Resolved from explicit caller/driver root hints.
    DriverHint,
}

/// Confidence level assigned to an auto-discovered [`SessionAttachment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryConfidence {
    /// Exact open FD held by a live process inside the terminal tree.
    ExactFd,
    /// Closed/closed-between-writes file verified via matching `cwd` or session ID.
    MatchedMetadata,
    /// Recent valid session file inside an agent root without `cwd` metadata.
    HeuristicRecent,
}

/// Metadata linking a discovered [`DiscoveredTerminal`](crate::tui::DiscoveredTerminal)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAttachment {
    /// Canonical filesystem path of the discovered session log.
    pub path: String,
    /// Schema format verified by content sniffing.
    pub format: SessionFileFormat,
    /// Discovery mechanism that located the file.
    pub method: SessionDiscoveryMethod,
    /// Verification confidence of the match.
    pub confidence: DiscoveryConfidence,
    /// Native conversation/session identifier when extracted from file content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// Working directory recorded inside the session metadata, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// Source stream that contributed to a [`FusedAgentEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventOrigin {
    /// Live PTY/VT/OSC 7501 and OS `/proc` witness observation.
    HerdrPty,
    /// Incremental native session/transcript JSONL record.
    NativeSession,
    /// Explicit Spawn control-plane or queue command record.
    SpawnControl,
}

/// Semantic fidelity level of a [`FusedAgentEvent`] or [`FusedEventsReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventFidelity {
    /// Derived solely from PTY screen/process observation (no session log enrichment).
    ScreenOnly,
    /// Derived solely from Spawn control/queue records.
    ControlOnly,
    /// Enriched by parsed native agent session JSONL (alone or fused with PTY/control).
    SessionEnriched,
}

/// Tool lifecycle phase used to pair deduplication keys cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPhase {
    /// Invocation requested/started.
    Started,
    /// Invocation finished (success or failure).
    Completed,
}

/// Deterministic identity key used for union deduplication across event sources.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CanonicalEventKey {
    /// A tool call phase keyed by its tool-use/call identifier.
    ToolCall {
        /// Producer-assigned call ID (for example `toolu_...` or `call_...`).
        id: String,
        /// Start vs completion phase.
        phase: ToolPhase,
    },
    /// A native log record keyed by producer UUID or deterministic line key.
    NativeRecord {
        /// Unique identifier within the native session file.
        source_id: String,
    },
    /// A Spawn control command submission.
    ControlCommand {
        /// Command identifier or idempotency reference.
        id: String,
    },
    /// A screen-observed prompt/status transition keyed by frame digest + rule.
    ScreenSignal {
        /// Live screen/snapshot guard digest.
        digest: u64,
        /// Witness/screen rule identifier.
        rule: String,
    },
}

impl CanonicalEventKey {
    /// Stable string wire representation embedded into [`FusedAgentEvent::canonical_key`].
    #[must_use]
    pub fn canonical_string(&self) -> String {
        match self {
            Self::ToolCall { id, phase } => {
                let suffix = match phase {
                    ToolPhase::Started => "started",
                    ToolPhase::Completed => "completed",
                };
                format!("tool:{id}:{suffix}")
            }
            Self::NativeRecord { source_id } => format!("native:{source_id}"),
            Self::ControlCommand { id } => format!("ctrl:{id}"),
            Self::ScreenSignal { digest, rule } => format!("screen:{digest:016x}:{rule}"),
        }
    }
}

/// Normalized closed event payload produced by multi-source agent fusion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FusedEventKind {
    /// Session header/context metadata (engine, CLI version, cwd, model).
    SessionMeta {
        /// Engine identifier if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<String>,
        /// Agent CLI version string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cli_version: Option<String>,
        /// Workspace directory reported by the session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Active model identifier if recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    /// Model/agent execution turn started.
    TurnStarted {
        /// Turn identifier when provided by the runtime.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    /// Model/agent execution turn completed or terminated.
    TurnCompleted {
        /// Turn identifier when provided by the runtime.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        /// Elapsed turn duration in milliseconds if reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// Redacted error message if the turn failed/aborted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Prompt or input submitted to the agent.
    UserInput {
        /// Bounded, redacted preview of the input text.
        summary: String,
    },
    /// Reasoning/thinking block emitted by the agent.
    Thinking {
        /// Bounded, redacted summary of thinking text.
        summary: String,
        /// Elapsed thinking time in milliseconds if recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// Assistant textual response emitted by the agent.
    AssistantMessage {
        /// Bounded, redacted summary of assistant output.
        summary: String,
    },
    /// Tool call requested or begun.
    ToolStarted {
        /// Native tool call ID (`tool_use_id` / `call_id`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        /// Tool name (`Bash`, `Read`, `Edit`, ...).
        tool_name: String,
        /// Bounded, redacted summary of the call arguments.
        summary: String,
    },
    /// Tool call completed (succeeded or failed).
    ToolCompleted {
        /// Native tool call ID (`tool_use_id` / `call_id`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        /// Tool name if known from the completion record or correlated start.
        tool_name: String,
        /// Whether the invocation succeeded.
        ok: bool,
        /// Execution duration in milliseconds if recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// Bounded, redacted outcome/error summary.
        summary: String,
    },
    /// Token accounting checkpoint recorded for an API step/turn or cumulative session snapshot.
    UsageRecorded {
        /// Model name when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Prompt/input tokens billed.
        input_tokens: u64,
        /// Completion/output tokens billed.
        output_tokens: u64,
        /// Prompt cache read tokens.
        cache_read_tokens: u64,
        /// Prompt cache write tokens.
        cache_write_tokens: u64,
        /// True when this record reports a cumulative session-total snapshot
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cumulative: bool,
    },
    /// Interactive UI prompt/blocker observed directly on the live terminal.
    PromptBlocked {
        /// Matching screen/witness blocker rule.
        rule: String,
        /// Number of parsed selectable choices on screen.
        choices_count: usize,
    },
    /// Coarse live process/terminal activity state observed from PTY/OSC/process tree.
    ProcessState {
        /// Activity label (`working`, `idle`, `blocked`, `exited`, ...).
        status: String,
        /// Optional matched rule name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule: Option<String>,
    },
    /// Error message reported in the session log or terminal stream.
    ErrorObserved {
        /// Bounded, redacted diagnostic text.
        message: String,
    },
}

impl FusedEventKind {
    const fn richness_score(&self) -> u8 {
        match self {
            Self::ProcessState { .. } => 1,
            Self::PromptBlocked { .. } => 2,
            Self::TurnStarted { .. }
            | Self::TurnCompleted { .. }
            | Self::SessionMeta { .. }
            | Self::UsageRecorded { .. } => 3,
            Self::UserInput { .. }
            | Self::Thinking { .. }
            | Self::AssistantMessage { .. }
            | Self::ErrorObserved { .. } => 4,
            Self::ToolStarted { .. } | Self::ToolCompleted { .. } => 5,
        }
    }
}

/// One fused, deduplicated event in a terminal's chronological activity report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FusedAgentEvent {
    /// Deterministic deduplication identity key.
    pub canonical_key: String,
    /// UTC event timestamp in milliseconds when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    /// Derived provenance fidelity ([`EventFidelity::SessionEnriched`] when native data is present).
    pub fidelity: EventFidelity,
    /// Set of sources (`HerdrPty`, `NativeSession`, `SpawnControl`) that observed this event.
    pub origins: BTreeSet<EventOrigin>,
    /// Strongly typed normalized event payload.
    pub kind: FusedEventKind,
    /// Native session ID associated with the event when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Target Herdr terminal address (`t1` or `machine/t1`) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_address: Option<String>,
}

/// Silence threshold (`5 minutes`) past which a busy agent with no active child command
pub const STALL_THRESHOLD_MS: i64 = 300_000;

/// Closed enumeration of telemetry sources contributing to agent observability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservabilitySource {
    /// Live PTY/VT screen buffer witness.
    HerdrPty,
    /// Native agent JSONL session/transcript log.
    NativeSession,
    /// Spawn control-plane or queue command ledger.
    SpawnControl,
    /// Live OS `/proc` process tree & RSS telemetry.
    ProcTree,
    /// Terminal OSC 7501 structured status escapes.
    Osc7501,
}

/// Explicit diagnostic status explaining native session discovery outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SessionDiscoveryStatus {
    /// Matched and verified a native session file via content sniffing.
    Attached {
        /// Discovery tier that located the file.
        method: SessionDiscoveryMethod,
        /// Verification confidence level.
        confidence: DiscoveryConfidence,
    },
    /// Terminal has no live leader PID (e.g. exited or detached).
    NoLivePid {},
    /// Remote federated terminal was not scanned via local `/proc`.
    RemoteTerminalUnscanned {},
    /// Scanned `scanned_roots` candidate paths without finding a matching session file.
    NoMatchingSessionFile {
        /// Count of unique roots scanned across open FDs, env roots, and hints.
        scanned_roots: usize,
    },
    /// Discovered a matching session file, but reading/parsing its tail failed.
    ReadFailed {
        /// Diagnostic failure description (redacted/bounded).
        reason: String,
    },
}

impl SessionDiscoveryStatus {
    /// Concise human-readable status summary string.
    #[must_use]
    pub fn short_reason(&self) -> String {
        match self {
            Self::Attached { method, confidence } => format!("attached({method:?}/{confidence:?})"),
            Self::NoLivePid {} => "no_live_pid".to_string(),
            Self::RemoteTerminalUnscanned {} => "remote_unscanned".to_string(),
            Self::NoMatchingSessionFile { scanned_roots } => {
                format!("no_session_file(roots={scanned_roots})")
            }
            Self::ReadFailed { reason } => format!("read_failed({reason})"),
        }
    }
}

/// Snapshot of one live OS process inside a terminal's `/proc` subtree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessNode {
    /// Process ID.
    pub pid: u32,
    /// Parent process ID.
    pub ppid: u32,
    /// Kernel `comm` executable short name.
    pub comm: String,
    /// Kernel single-letter state (`S`, `R`, `D`, ...).
    pub state: String,
    /// Resident set size (`VmRSS`) in KiB.
    pub rss_kib: u64,
    /// Redacted, bounded command line summary.
    pub command: String,
}

/// Aggregated `/proc` process-tree telemetry for a live terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessTreeTelemetry {
    /// PTY foreground/leader process ID.
    pub leader_pid: u32,
    /// Total live non-zombie processes rooted at `leader_pid`.
    pub process_count: usize,
    /// Number of descendant child processes (`process_count.saturating_sub(1)`).
    pub child_count: usize,
    /// Sum of resident memory (`VmRSS`) across `processes` in KiB.
    pub total_rss_kib: u64,
    /// Deepest non-wrapper child command currently running, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf_command: Option<String>,
    /// Sampled live processes in BFS tree order.
    #[serde(default)]
    pub processes: Vec<ProcessNode>,
}

/// Compact per-terminal telemetry attached to [`crate::tui::DiscoveredTerminal`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalTelemetrySummary {
    /// Live non-zombie process count in the terminal subtree.
    pub process_count: usize,
    /// Descendant child process count (`process_count.saturating_sub(1)`).
    pub child_count: usize,
    /// Combined resident memory in KiB across sampled processes.
    pub total_rss_kib: u64,
    /// Active leaf child command currently executing, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_command: Option<String>,
    /// Explicit diagnostic status of native session file discovery.
    pub discovery_status: SessionDiscoveryStatus,
    /// Size in bytes of the discovered session file when stat'd.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_bytes: Option<u64>,
    /// Last modification UTC timestamp in milliseconds of the discovered session file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_mtime_ms: Option<i64>,
}

/// Tool invocation observed as started without a subsequent completion record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightTool {
    /// Native tool call ID if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool name (`Bash`, `Read`, ...).
    pub tool_name: String,
    /// Bounded, redacted summary of tool input arguments.
    pub summary: String,
    /// UTC start timestamp in milliseconds when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
}

/// Cumulative token accounting rolled up across observed usage records.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UsageTotals {
    /// Most recently observed model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    /// Cumulative input/prompt tokens.
    pub input_tokens: u64,
    /// Cumulative output/completion tokens.
    pub output_tokens: u64,
    /// Cumulative prompt cache read tokens.
    pub cache_read_tokens: u64,
    /// Cumulative prompt cache creation/write tokens.
    pub cache_write_tokens: u64,
}

/// Closed health classification derived from live PTY state, `/proc` activity,
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "health", rename_all = "snake_case")]
pub enum AgentHealth {
    /// Live and idle with no active blocker or unresolved error tail.
    Healthy {},
    /// Actively executing a turn or running a child tool.
    Busy {},
    /// Waiting on a live interactive prompt/dialog blocker.
    Blocked {
        /// Matching screen/witness blocker rule.
        rule: String,
    },
    /// Working status with no active child leaf command and extended silence (`>= 5m`).
    Stalled {
        /// Elapsed milliseconds since `last_event_at_ms`.
        silent_ms: u64,
    },
    /// Recent unresolved errors observed in session/tool execution.
    Erroring {
        /// Total observed turn/stream errors plus failed tool calls.
        error_count: usize,
    },
    /// Partial observability degradation (e.g. session log read failure).
    Degraded {
        /// Redacted degradation reason.
        reason: String,
    },
    /// Backing terminal process has exited.
    Exited {},
}

/// Rolled-up structured observability summary computed across full fused events
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentObservabilitySummary {
    /// Derived health verdict.
    pub health: AgentHealth,
    /// Native session discovery status.
    pub discovery_status: SessionDiscoveryStatus,
    /// Distinct telemetry sources contributing to this report.
    pub sources_observed: BTreeSet<ObservabilitySource>,
    /// Total completed turns seen in the event window.
    pub turn_count: usize,
    /// Total tool invocations started in the event window.
    pub tool_call_count: usize,
    /// Total tool calls ending with failure (`ok == false`).
    pub tool_error_count: usize,
    /// Total turn/stream/system errors observed.
    pub error_count: usize,
    /// Total interactive blocker signals observed.
    pub blocked_count: usize,
    /// Tools started without a matching completion in the window.
    #[serde(default)]
    pub in_flight_tools: Vec<InFlightTool>,
    /// Cumulative token usage across observed checkpoints.
    pub usage_totals: UsageTotals,
    /// Earliest UTC event timestamp in the full fused window, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_event_at_ms: Option<i64>,
    /// Latest UTC event timestamp in the full fused window, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at_ms: Option<i64>,
    /// Most recent tool name invoked or completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool_name: Option<String>,
    /// Most recent redacted error message, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Pure input bundle passed to [`summarize_agent_observability`].
pub struct SummaryInput<'a> {
    /// Full chronological fused event list prior to `after_key`/`limit` slicing.
    pub events: &'a [FusedAgentEvent],
    /// Whether the underlying Herdr terminal process is still live.
    pub is_live: bool,
    /// Current screen/witness coarse status.
    pub agent_status: crate::port::AgentStatus,
    /// Matching screen/witness rule name if any.
    pub active_rule: Option<&'a str>,
    /// Whether live OSC 7501 status metadata is present.
    pub has_osc_signal: bool,
    /// Optional `/proc` tree telemetry snapshot.
    pub process_tree: Option<&'a ProcessTreeTelemetry>,
    /// Outcome of native session discovery & log reading.
    pub discovery_status: SessionDiscoveryStatus,
    /// Explicit caller-supplied UTC millisecond timestamp for stall calculation.
    pub now_ms: Option<i64>,
}

/// Complete fused event report returned by `HerdrGlobalClient::events_scoped`,
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FusedEventsReport {
    /// Resolved Herdr terminal address.
    pub address: String,
    /// Detected running agent engine, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Auto-discovered native session attachment when found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionAttachment>,
    /// Overall report fidelity (`SessionEnriched` if any session-enriched event exists, else `ScreenOnly` / `ControlOnly`).
    pub fidelity: EventFidelity,
    /// Rolled-up structured health, tool, usage, and discovery summary.
    pub summary: AgentObservabilitySummary,
    /// Optional `/proc` subtree telemetry for live local terminals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_tree: Option<ProcessTreeTelemetry>,
    /// Canonical key of the newest event in the full fused stream (cursor for `--after-key`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_key: Option<String>,
    /// True when the requested `after_key` cursor was not found in the current window.
    #[serde(default)]
    pub cursor_reset: bool,
    /// Number of returned events in `events`.
    pub count: usize,
    /// Whether older events were omitted by the requested `limit`.
    pub truncated: bool,
    /// Chronologically ordered fused events.
    pub events: Vec<FusedAgentEvent>,
}

/// Metadata extracted during content-based schema sniffing of a candidate session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SniffedSessionMeta {
    /// Matched session format.
    pub format: SessionFileFormat,
    /// Native session/conversation identifier if extracted from the head lines.
    pub native_session_id: Option<String>,
    /// Workspace `cwd` recorded in the head lines, if any.
    pub cwd: Option<String>,
    /// First valid UTC timestamp in milliseconds found in the head lines.
    pub timestamp_ms: Option<i64>,
}

/// Collapse whitespace, redact secrets via [`redact`], and bound length to
#[must_use]
pub fn clean_summary(raw: &str) -> String {
    let redacted = redact(raw);
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (count, ch) in collapsed.chars().enumerate() {
        if count >= MAX_SUMMARY_CHARS {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn str_at<'a>(val: &'a Value, key: &str) -> Option<&'a str> {
    val.get(key).and_then(Value::as_str)
}

fn first_str(val: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        non_empty_str(if k.starts_with('/') {
            val.pointer(k)
        } else {
            val.get(*k)
        })
    })
}

fn clean_field(val: &Value, key: &str) -> String {
    clean_summary(str_at(val, key).unwrap_or_default())
}

fn clean_val(val: Option<&Value>) -> String {
    val.map_or_else(String::new, |v| clean_summary(&v.to_string()))
}

fn timestamp_ms_from_value(val: &Value) -> Option<i64> {
    for key in ["timestamp", "created_at", "started_at", "completed_at"] {
        if let Some(raw) = val.get(key) {
            if let Some(ms) = raw.as_i64() {
                if ms > 1_000_000_000_000 {
                    return Some(ms);
                }
                if ms > 1_000_000_000 {
                    return Some(ms.saturating_mul(1000));
                }
            }
            if let Some(text) = raw.as_str()
                && let Some(ms) = utc_ms(text)
            {
                return Some(ms);
            }
        }
    }
    None
}

fn fnv1a_hex(text: &str) -> String {
    format!("{:016x}", crate::server_error::fnv1a64(text))
}

fn classify_json_line(obj: &Value) -> Option<SniffedSessionMeta> {
    const CLAUDE_TYPES: &[&str] = &[
        "custom-title",
        "atis-latch",
        "tools-used",
        "user",
        "assistant",
        "cost-state",
        "queue-operation",
        "api-request",
        "api-request-shape",
        "api-request-blob",
        "last-prompt",
        "attachment",
        "system",
    ];
    let typ = str_at(obj, "type");
    let ts = timestamp_ms_from_value(obj);
    let mk = |format, native_session_id, cwd| {
        Some(SniffedSessionMeta {
            format,
            native_session_id,
            cwd,
            timestamp_ms: ts,
        })
    };
    if matches!(
        typ,
        Some("session_meta" | "turn_context" | "event_msg" | "response_item" | "world_state")
    ) && let Some(p) = obj.get("payload").filter(|v| v.is_object())
    {
        return mk(
            SessionFileFormat::CodexRolloutJsonl,
            first_str(p, &["session_id", "id"]).or_else(|| non_empty_str(obj.get("session_id"))),
            first_str(p, &["cwd", "/runtime_workspace_roots/0"]),
        );
    }
    if typ.is_some_and(|t| CLAUDE_TYPES.contains(&t))
        && (obj.get("sessionId").is_some()
            || (typ == Some("system") && obj.get("retryAttempt").is_some()))
    {
        return mk(
            SessionFileFormat::ClaudeJsonl,
            first_str(obj, &["sessionId"]),
            first_str(obj, &["cwd"]),
        );
    }
    if matches!(
        typ,
        Some("USER_INPUT" | "PLANNER_RESPONSE" | "SYSTEM_MESSAGE" | "GENERIC" | "CHECKPOINT")
    ) && obj.get("step_index").is_some()
        && obj.get("created_at").is_some()
    {
        return mk(
            SessionFileFormat::AgyFullJsonl,
            first_str(obj, &["session_id"]),
            None,
        );
    }
    if obj.get("sessionID").is_some()
        || (obj.get("part").is_some_and(Value::is_object) && obj.get("type").is_some())
    {
        return mk(
            SessionFileFormat::OpenCodeJsonl,
            first_str(obj, &["sessionID", "/part/sessionID"]),
            first_str(obj, &["cwd", "/part/cwd"]),
        );
    }
    let has_disc = ["type", "event", "kind"]
        .iter()
        .any(|k| obj.get(*k).is_some_and(Value::is_string));
    let has_agent = ["role", "message", "tool", "tool_name", "usage", "turn_id"]
        .iter()
        .any(|k| obj.get(*k).is_some());
    if has_disc && has_agent {
        return mk(
            SessionFileFormat::GenericJsonl,
            first_str(obj, &["session_id", "sessionId", "thread_id"]),
            first_str(obj, &["cwd"]),
        );
    }
    None
}

/// Inspect head lines from a candidate session file and determine its
#[must_use]
pub fn sniff_session_metadata(head_lines: &[&str]) -> Option<SniffedSessionMeta> {
    let mut best: Option<SniffedSessionMeta> = None;
    for line in head_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(meta) = classify_json_line(&obj) else {
            continue;
        };
        match &mut best {
            None => best = Some(meta),
            Some(prev) => {
                if prev.format == SessionFileFormat::GenericJsonl
                    && meta.format != SessionFileFormat::GenericJsonl
                {
                    prev.format = meta.format;
                }
                if prev.native_session_id.is_none() {
                    prev.native_session_id = meta.native_session_id;
                }
                if prev.cwd.is_none() {
                    prev.cwd = meta.cwd;
                }
                if prev.timestamp_ms.is_none() {
                    prev.timestamp_ms = meta.timestamp_ms;
                }
            }
        }
        if let Some(cur) = &best
            && cur.format != SessionFileFormat::GenericJsonl
            && cur.native_session_id.is_some()
            && cur.cwd.is_some()
        {
            break;
        }
    }
    best
}

fn stable_line_fallback(prefix: &str, ts: Option<i64>, raw_line: &str) -> String {
    let hash = fnv1a_hex(raw_line);
    match ts {
        Some(t) => format!("{prefix}:t{t}:{hash}"),
        None => format!("{prefix}:h:{hash}"),
    }
}

struct LineCtx<'a> {
    ts: Option<i64>,
    key: &'a str,
    sid: Option<String>,
    addr: Option<&'a str>,
    out: &'a mut Vec<FusedAgentEvent>,
}

impl LineCtx<'_> {
    fn push(&mut self, key: &CanonicalEventKey, ts: Option<i64>, kind: FusedEventKind) {
        self.out.push(FusedAgentEvent {
            canonical_key: key.canonical_string(),
            timestamp_ms: ts,
            fidelity: EventFidelity::SessionEnriched,
            origins: BTreeSet::from([EventOrigin::NativeSession]),
            kind,
            session_id: self.sid.clone(),
            terminal_address: self.addr.map(str::to_string),
        });
    }

    fn sub(&self, suffix: &str) -> String {
        format!("{}:{suffix}", self.key)
    }

    fn rec(&mut self, id: String, kind: FusedEventKind) {
        self.rec_at(self.ts, id, kind);
    }

    fn rec_at(&mut self, ts: Option<i64>, source_id: String, kind: FusedEventKind) {
        self.push(&CanonicalEventKey::NativeRecord { source_id }, ts, kind);
    }

    fn user(&mut self, id: String, summary: String) {
        if !summary.is_empty() {
            self.rec(id, FusedEventKind::UserInput { summary });
        }
    }

    fn assistant(&mut self, ts: Option<i64>, id: String, summary: String) {
        if !summary.is_empty() {
            self.rec_at(ts, id, FusedEventKind::AssistantMessage { summary });
        }
    }

    fn think(&mut self, id: String, summary: String, duration_ms: Option<u64>) {
        if !summary.is_empty() {
            self.rec(
                id,
                FusedEventKind::Thinking {
                    summary,
                    duration_ms,
                },
            );
        }
    }

    fn err(&mut self, ts: Option<i64>, id: String, message: String) {
        if !message.is_empty() {
            self.rec_at(ts, id, FusedEventKind::ErrorObserved { message });
        }
    }

    fn tool(&mut self, ts: Option<i64>, phase: ToolPhase, fallback: String, kind: FusedEventKind) {
        let tool_id = match &kind {
            FusedEventKind::ToolStarted { tool_call_id, .. }
            | FusedEventKind::ToolCompleted { tool_call_id, .. } => tool_call_id.as_deref(),
            _ => None,
        };
        let key = tool_id.map_or(
            CanonicalEventKey::NativeRecord {
                source_id: fallback,
            },
            |id| CanonicalEventKey::ToolCall {
                id: id.to_string(),
                phase,
            },
        );
        self.push(&key, ts, kind);
    }

    fn tool_start(&mut self, fallback: String, id: Option<String>, name: String, summary: String) {
        let kind = FusedEventKind::ToolStarted {
            tool_call_id: id,
            tool_name: name,
            summary,
        };
        self.tool(self.ts, ToolPhase::Started, fallback, kind);
    }

    fn usage(&mut self, id: String, model: Option<String>, u: &Value, keys: [&str; 4]) {
        let t = (
            u64_field(u, keys[0]),
            u64_field(u, keys[1]),
            u64_field(u, keys[2]),
            if keys[3].is_empty() {
                0
            } else {
                u64_field(u, keys[3])
            },
        );
        if t != (0, 0, 0, 0) {
            self.rec(
                id,
                FusedEventKind::UsageRecorded {
                    model,
                    input_tokens: t.0,
                    output_tokens: t.1,
                    cache_read_tokens: t.2,
                    cache_write_tokens: t.3,
                    cumulative: false,
                },
            );
        }
    }
}

fn u64_field(val: &Value, key: &str) -> u64 {
    val.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn parse_claude_line(
    obj: &Value,
    raw: &str,
    addr: Option<&str>,
    fb_sid: Option<&str>,
    out: &mut Vec<FusedAgentEvent>,
) {
    let ts = timestamp_ms_from_value(obj);
    let sid = first_str(obj, &["sessionId"]).or_else(|| fb_sid.map(str::to_string));
    let key = first_str(obj, &["uuid"]).unwrap_or_else(|| stable_line_fallback("claude", ts, raw));
    let mut c = LineCtx {
        ts,
        key: &key,
        sid,
        addr,
        out,
    };
    match str_at(obj, "type") {
        Some("user") => parse_claude_user(obj, &mut c),
        Some("assistant") => parse_claude_assistant(obj, &mut c),
        Some("system") => parse_claude_system(obj, &mut c),
        Some("cost-state") => {
            if let Some(usage) = parse_claude_cost_usage(obj) {
                c.rec("claude:cost-state".into(), usage);
            }
        }
        _ => {}
    }
}

fn parse_claude_system(obj: &Value, c: &mut LineCtx<'_>) {
    let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) else {
        return;
    };
    let raw_msg = first_str(err_val, &["formatted", "message"])
        .or_else(|| non_empty_str(Some(err_val)))
        .unwrap_or_else(|| clean_summary(&err_val.to_string()));
    if raw_msg.is_empty() {
        return;
    }
    let status = err_val
        .get("status")
        .and_then(Value::as_i64)
        .map_or_else(String::new, |s| format!("status={s} "));
    let retry = match (
        obj.get("retryAttempt").and_then(Value::as_u64),
        obj.get("maxRetries").and_then(Value::as_u64),
    ) {
        (Some(a), Some(m)) => format!("(retry {a}/{m}) "),
        _ => String::new(),
    };
    let msg = clean_summary(&format!("{status}{retry}{raw_msg}"));
    c.err(c.ts, c.sub("sys_err"), msg);
}

fn extract_text_content(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => clean_summary(s),
        Some(Value::Array(items)) => {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(|i| {
                    i.get("text")
                        .or_else(|| i.get("input_text"))
                        .and_then(Value::as_str)
                })
                .collect();
            clean_summary(&parts.join(" "))
        }
        _ => String::new(),
    }
}

fn parse_claude_user(obj: &Value, c: &mut LineCtx<'_>) {
    let Some(content) = obj.pointer("/message/content") else {
        return;
    };
    if let Value::String(text) = content {
        c.user(c.key.to_string(), clean_summary(text));
        return;
    }
    let Some(blocks) = content.as_array() else {
        return;
    };
    let mut texts = Vec::new();
    for b in blocks {
        match str_at(b, "type") {
            Some("tool_result") => {
                if let Some(id) = first_str(b, &["tool_use_id"]) {
                    let ok = b.get("is_error").and_then(Value::as_bool) != Some(true);
                    let kind = FusedEventKind::ToolCompleted {
                        tool_call_id: Some(id),
                        tool_name: String::new(),
                        ok,
                        duration_ms: None,
                        summary: extract_text_content(b.get("content")),
                    };
                    c.tool(c.ts, ToolPhase::Completed, String::new(), kind);
                }
            }
            Some("text") | None => {
                if let Some(t) = str_at(b, "text") {
                    texts.push(t);
                }
            }
            _ => {}
        }
    }
    c.user(c.sub("user"), clean_summary(&texts.join(" ")));
}

fn parse_claude_assistant(obj: &Value, c: &mut LineCtx<'_>) {
    let model = first_str(obj, &["/message/model", "requestedModel"]);
    let mid = first_str(obj, &["/message/id"]);
    let think_ms = obj.get("thinkingDurationMs").and_then(Value::as_u64);
    let mkey = |c: &LineCtx<'_>, tag: &str| {
        mid.as_deref()
            .map_or_else(|| c.sub(tag), |m| format!("claude:msg:{m}:{tag}"))
    };
    if let Some(blocks) = obj.pointer("/message/content").and_then(Value::as_array) {
        for (i, b) in blocks.iter().enumerate() {
            match str_at(b, "type") {
                Some("thinking") => c.think(
                    format!("{}:think:{i}", c.key),
                    clean_field(b, "thinking"),
                    think_ms,
                ),
                Some("text") => {
                    c.assistant(c.ts, format!("{}:text:{i}", c.key), clean_field(b, "text"));
                }
                Some("tool_use") => c.tool_start(
                    format!("{}:tool:{i}", c.key),
                    first_str(b, &["id"]),
                    first_str(b, &["name"]).unwrap_or_else(|| "tool".into()),
                    clean_val(b.get("input")),
                ),
                _ => {}
            }
        }
    }
    if let Some(u) = obj.pointer("/message/usage") {
        let k = mkey(c, "usage");
        c.usage(
            k,
            model,
            u,
            [
                "input_tokens",
                "output_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ],
        );
    }
    if let Some(r @ ("end_turn" | "max_tokens")) =
        obj.pointer("/message/stop_reason").and_then(Value::as_str)
    {
        let k = mkey(c, "stop");
        c.rec(
            k,
            FusedEventKind::TurnCompleted {
                turn_id: mid,
                duration_ms: think_ms,
                error: (r == "max_tokens").then(|| "max_tokens".into()),
            },
        );
    }
}

fn parse_claude_cost_usage(obj: &Value) -> Option<FusedEventKind> {
    let models = obj.get("modelUsage")?.as_object()?;
    let (mut input, mut output, mut cr, mut cw) = (0_u64, 0_u64, 0_u64, 0_u64);
    let mut first_model = None;
    for (name, stats) in models {
        first_model.get_or_insert_with(|| name.clone());
        input = input.saturating_add(u64_field(stats, "inputTokens"));
        output = output.saturating_add(u64_field(stats, "outputTokens"));
        cr = cr.saturating_add(u64_field(stats, "cacheReadInputTokens"));
        cw = cw.saturating_add(u64_field(stats, "cacheCreationInputTokens"));
    }
    ((input, output, cr, cw) != (0, 0, 0, 0)).then_some(FusedEventKind::UsageRecorded {
        model: first_model,
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cr,
        cache_write_tokens: cw,
        cumulative: true,
    })
}

fn parse_codex_rollout_line(
    obj: &Value,
    raw: &str,
    addr: Option<&str>,
    fb_sid: Option<&str>,
    out: &mut Vec<FusedAgentEvent>,
) {
    let Some(p) = obj.get("payload") else { return };
    let ts = timestamp_ms_from_value(obj);
    let sid = first_str(p, &["session_id", "id"]).or_else(|| fb_sid.map(str::to_string));
    let key = obj.get("ordinal").and_then(Value::as_u64).map_or_else(
        || stable_line_fallback("codex", ts, raw),
        |n| format!("codex:o{n}:{}", fnv1a_hex(raw)),
    );
    let mut c = LineCtx {
        ts,
        key: &key,
        sid,
        addr,
        out,
    };
    match str_at(obj, "type") {
        Some(tag @ ("session_meta" | "turn_context")) => {
            let (suf, ver, model) = if tag == "session_meta" {
                (
                    "meta",
                    first_str(p, &["cli_version"]),
                    first_str(p, &["model_provider"]),
                )
            } else {
                ("ctx", None, first_str(p, &["model"]))
            };
            let k = c.sub(suf);
            c.rec(
                k,
                FusedEventKind::SessionMeta {
                    engine: Some("codex".into()),
                    cli_version: ver,
                    cwd: first_str(p, &["cwd", "/runtime_workspace_roots/0"]),
                    model,
                },
            );
        }
        Some("event_msg") => parse_codex_event_msg(p, &mut c),
        Some("response_item") => parse_codex_response_item(p, &mut c),
        _ => {}
    }
}

fn extract_codex_error_text(val: Option<&Value>) -> Option<String> {
    let err = val.filter(|v| !v.is_null())?;
    let raw = first_str(err, &["message", "codex_error_info"])
        .or_else(|| non_empty_str(Some(err)))
        .unwrap_or_else(|| err.to_string());
    let cleaned = clean_summary(&raw);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn parse_codex_event_msg(p: &Value, c: &mut LineCtx<'_>) {
    let turn_id = first_str(p, &["turn_id", "root_turn_id"]);
    let ts = c.ts.or_else(|| timestamp_ms_from_value(p));
    let tkey = |tag: &str| format!("codex:{tag}:{}", turn_id.as_deref().unwrap_or(c.key));
    match str_at(p, "type") {
        Some("task_started") => c.rec_at(
            ts,
            tkey("turn_start"),
            FusedEventKind::TurnStarted { turn_id },
        ),
        Some("task_complete" | "turn_complete") => c.rec_at(
            ts,
            tkey("turn_end"),
            FusedEventKind::TurnCompleted {
                turn_id,
                duration_ms: p.get("duration_ms").and_then(Value::as_u64),
                error: extract_codex_error_text(p.get("error")),
            },
        ),
        Some("user_message") => {
            let txt = clean_summary(
                str_at(p, "message")
                    .or_else(|| str_at(p, "text"))
                    .unwrap_or_default(),
            );
            c.user(c.sub("user"), txt);
        }
        Some("token_count") => {
            if let Some(u) = p
                .pointer("/info/last_token_usage")
                .or_else(|| p.get("last_token_usage"))
            {
                c.usage(
                    c.sub("tokens"),
                    first_str(p, &["model"]),
                    u,
                    ["input_tokens", "output_tokens", "cached_input_tokens", ""],
                );
            }
        }
        Some("error" | "stream_error") => {
            let msg = extract_codex_error_text(p.get("message").or_else(|| p.get("error")))
                .unwrap_or_else(|| "codex error".into());
            c.err(c.ts, c.sub("err"), msg);
        }
        Some("item_completed") => parse_codex_item_completed(p, c),
        _ => {}
    }
}

fn parse_codex_item_completed(p: &Value, c: &mut LineCtx<'_>) {
    let (Some(item), Some(kind)) = (
        p.get("item"),
        p.pointer("/item/type").and_then(Value::as_str),
    ) else {
        return;
    };
    let ts = p.get("completed_at_ms").and_then(Value::as_i64).or(c.ts);
    let dur = item.get("duration_ms").and_then(Value::as_u64).or_else(|| {
        p.get("started_at_ms")
            .and_then(Value::as_i64)
            .zip(ts)
            .and_then(|(s, e)| u64::try_from(e.saturating_sub(s)).ok())
    });
    let item_id = first_str(item, &["id"]);
    match kind {
        "agent_message" | "assistant_message" => {
            let s = extract_text_content(item.get("content"));
            let summary = if s.is_empty() {
                clean_summary(
                    str_at(item, "text")
                        .or_else(|| str_at(item, "message"))
                        .unwrap_or_default(),
                )
            } else {
                s
            };
            c.assistant(ts, item_id.unwrap_or_else(|| c.sub("item")), summary);
        }
        "error" => {
            let msg = extract_codex_error_text(item.get("message").or_else(|| item.get("text")))
                .unwrap_or_else(|| "codex item error".into());
            c.err(ts, item_id.unwrap_or_else(|| c.sub("item_err")), msg);
        }
        "command_execution" | "file_change" | "apply_patch" | "mcp_tool_call" | "web_search" => {
            let tool_name = match kind {
                "command_execution" => "Bash".into(),
                "file_change" | "apply_patch" => "Edit".into(),
                "web_search" => "WebSearch".into(),
                _ => first_str(item, &["tool", "name"]).unwrap_or_else(|| "mcp".into()),
            };
            let err = item.get("error").filter(|v| !v.is_null());
            let ok = str_at(item, "status") != Some("failed")
                && item
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .is_none_or(|x| x == 0)
                && err.is_none();
            let raw = err
                .and_then(|e| non_empty_str(e.get("message").or(Some(e))))
                .or_else(|| first_str(item, &["aggregated_output", "command", "path", "query"]))
                .unwrap_or_else(|| kind.to_string());
            let ev = FusedEventKind::ToolCompleted {
                tool_call_id: item_id,
                tool_name,
                ok,
                duration_ms: dur,
                summary: clean_summary(&raw),
            };
            c.tool(ts, ToolPhase::Completed, c.sub("item_tool"), ev);
        }
        _ => {}
    }
}

fn parse_codex_response_item(p: &Value, c: &mut LineCtx<'_>) {
    match str_at(p, "type") {
        Some("message") => {
            let role = str_at(p, "role").unwrap_or_default();
            let s = extract_text_content(p.get("content"));
            let id = first_str(p, &["id"]).unwrap_or_else(|| format!("{}:msg:{role}", c.key));
            match role {
                "user" => c.user(id, s),
                "assistant" => c.assistant(c.ts, id, s),
                _ => {}
            }
        }
        Some("reasoning") => {
            let id = first_str(p, &["id"]).unwrap_or_else(|| c.sub("reason"));
            c.think(
                id,
                clean_val(p.get("summary").or_else(|| p.get("text"))),
                None,
            );
        }
        Some(tag @ ("function_call" | "custom_tool_call" | "local_shell_call")) => c.tool_start(
            c.sub("call"),
            first_str(p, &["call_id", "id"]),
            if tag == "local_shell_call" {
                "Bash".into()
            } else {
                first_str(p, &["name"]).unwrap_or_else(|| "tool".into())
            },
            clean_val(
                p.get("arguments")
                    .or_else(|| p.get("input"))
                    .or_else(|| p.get("action")),
            ),
        ),
        Some("function_call_output" | "custom_tool_call_output") => {
            let ev = FusedEventKind::ToolCompleted {
                tool_call_id: first_str(p, &["call_id", "id"]),
                tool_name: String::new(),
                ok: p.get("is_error").and_then(Value::as_bool) != Some(true),
                duration_ms: p.get("duration_ms").and_then(Value::as_u64),
                summary: clean_val(p.get("output")),
            };
            c.tool(c.ts, ToolPhase::Completed, c.sub("out"), ev);
        }
        _ => {}
    }
}

fn parse_agy_line(
    obj: &Value,
    raw: &str,
    addr: Option<&str>,
    fb_sid: Option<&str>,
    out: &mut Vec<FusedAgentEvent>,
) {
    let ts = timestamp_ms_from_value(obj);
    let sid = first_str(obj, &["session_id"]).or_else(|| fb_sid.map(str::to_string));
    let key = obj.get("step_index").and_then(Value::as_u64).map_or_else(
        || stable_line_fallback("agy", ts, raw),
        |s| format!("agy:{s}"),
    );
    let mut c = LineCtx {
        ts,
        key: &key,
        sid,
        addr,
        out,
    };
    let st = || {
        str_at(obj, "status")
            .unwrap_or_default()
            .to_ascii_uppercase()
    };
    match str_at(obj, "type") {
        Some("USER_INPUT") => c.user(key.clone(), clean_field(obj, "content")),
        Some("PLANNER_RESPONSE") => parse_agy_planner_response(obj, &mut c),
        Some("GENERIC") => {
            let s = clean_field(obj, "content");
            if !s.is_empty() {
                let up = st();
                let src = first_str(obj, &["source"]).unwrap_or_else(|| "step".into());
                let kind = if up.contains("ERR") || up.contains("FAIL") {
                    FusedEventKind::ErrorObserved { message: s }
                } else if src == "MODEL" {
                    FusedEventKind::AssistantMessage { summary: s }
                } else {
                    FusedEventKind::ToolCompleted {
                        tool_call_id: None,
                        tool_name: src,
                        ok: true,
                        duration_ms: None,
                        summary: s,
                    }
                };
                c.rec(c.sub("generic"), kind);
            }
        }
        Some("CHECKPOINT") => c.usage(
            c.sub("checkpoint"),
            first_str(obj, &["model"]),
            obj,
            ["input_tokens", "output_tokens", "cache_read_tokens", ""],
        ),
        Some("SYSTEM_MESSAGE") => {
            let up = st();
            if up.contains("ERR") || up.contains("FAIL") || up.contains("WARN") {
                c.err(ts, c.sub("sys"), clean_field(obj, "content"));
            }
        }
        _ => {}
    }
}

fn parse_agy_planner_response(obj: &Value, c: &mut LineCtx<'_>) {
    c.think(c.sub("think"), clean_field(obj, "thinking"), None);
    if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
        for (i, call) in calls.iter().enumerate() {
            c.tool_start(
                format!("{}:tool:{i}", c.key),
                first_str(call, &["id"]),
                first_str(call, &["name"]).unwrap_or_else(|| "tool".into()),
                clean_val(call.get("args")),
            );
        }
    }
    c.usage(
        c.sub("usage"),
        first_str(obj, &["model"]),
        obj,
        ["input_tokens", "output_tokens", "cache_read_tokens", ""],
    );
}

fn parse_generic_line(
    obj: &Value,
    raw: &str,
    addr: Option<&str>,
    fb_sid: Option<&str>,
    out: &mut Vec<FusedAgentEvent>,
) {
    let ts = timestamp_ms_from_value(obj);
    let sid = first_str(
        obj,
        &["session_id", "sessionId", "sessionID", "/part/sessionID"],
    )
    .or_else(|| fb_sid.map(str::to_string));
    let key =
        first_str(obj, &["id", "uuid"]).unwrap_or_else(|| stable_line_fallback("gen", ts, raw));
    let mut c = LineCtx {
        ts,
        key: &key,
        sid,
        addr,
        out,
    };
    if let Some(tool) = first_str(obj, &["tool", "tool_name", "/part/tool"]) {
        c.rec(
            key.clone(),
            FusedEventKind::ToolStarted {
                tool_call_id: first_str(obj, &["call_id", "/part/callID"]),
                tool_name: tool,
                summary: clean_val(
                    obj.get("input")
                        .or_else(|| obj.get("args"))
                        .or_else(|| obj.pointer("/part/state/input")),
                ),
            },
        );
        return;
    }
    let msg = extract_text_content(
        obj.get("content")
            .or_else(|| obj.get("message"))
            .or_else(|| obj.get("text"))
            .or_else(|| obj.pointer("/part/text")),
    );
    if first_str(obj, &["role"]).as_deref() == Some("user") {
        c.user(key.clone(), msg);
    } else {
        c.assistant(ts, key.clone(), msg);
    }
}

/// Parse bounded JSONL lines of a known [`SessionFileFormat`] into normalized,
#[must_use]
pub fn parse_session_lines(
    format: SessionFileFormat,
    lines: &[&str],
    terminal_address: Option<&str>,
    fallback_session_id: Option<&str>,
) -> Vec<FusedAgentEvent> {
    let mut out = Vec::new();
    let parser: fn(&Value, &str, Option<&str>, Option<&str>, &mut Vec<FusedAgentEvent>) =
        match format {
            SessionFileFormat::ClaudeJsonl => parse_claude_line,
            SessionFileFormat::CodexRolloutJsonl => parse_codex_rollout_line,
            SessionFileFormat::AgyFullJsonl => parse_agy_line,
            SessionFileFormat::OpenCodeJsonl | SessionFileFormat::GenericJsonl => {
                parse_generic_line
            }
        };
    for line in lines {
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && let Ok(obj) = serde_json::from_str::<Value>(trimmed)
        {
            parser(
                &obj,
                trimmed,
                terminal_address,
                fallback_session_id,
                &mut out,
            );
        }
    }
    let mut out = dedup_usage_records(out);
    correlate_tool_names(&mut out);
    out
}

fn merge_usage_kind(existing: &mut FusedEventKind, incoming: FusedEventKind) {
    if let (
        FusedEventKind::UsageRecorded {
            model: ex_model,
            input_tokens: ex_in,
            output_tokens: ex_out,
            cache_read_tokens: ex_cr,
            cache_write_tokens: ex_cw,
            cumulative: ex_cum,
        },
        FusedEventKind::UsageRecorded {
            model: in_model,
            input_tokens: in_in,
            output_tokens: in_out,
            cache_read_tokens: in_cr,
            cache_write_tokens: in_cw,
            cumulative: in_cum,
        },
    ) = (existing, incoming)
    {
        if in_model.is_some() {
            *ex_model = in_model;
        }
        *ex_in = (*ex_in).max(in_in);
        *ex_out = (*ex_out).max(in_out);
        *ex_cr = (*ex_cr).max(in_cr);
        *ex_cw = (*ex_cw).max(in_cw);
        *ex_cum = *ex_cum || in_cum;
    }
}

fn dedup_usage_records(events: Vec<FusedAgentEvent>) -> Vec<FusedAgentEvent> {
    let mut out: Vec<FusedAgentEvent> = Vec::with_capacity(events.len());
    let mut seen_usage: BTreeMap<String, usize> = BTreeMap::new();
    for ev in events {
        if matches!(ev.kind, FusedEventKind::UsageRecorded { .. }) {
            if let Some(&idx) = seen_usage.get(&ev.canonical_key) {
                merge_event(&mut out[idx], ev);
            } else {
                seen_usage.insert(ev.canonical_key.clone(), out.len());
                out.push(ev);
            }
        } else {
            out.push(ev);
        }
    }
    out
}

fn correlate_tool_names(events: &mut [FusedAgentEvent]) {
    let mut names = BTreeMap::new();
    for ev in events.iter() {
        if let FusedEventKind::ToolStarted {
            tool_call_id: Some(id),
            tool_name,
            ..
        } = &ev.kind
            && !tool_name.is_empty()
        {
            names.insert(id.clone(), tool_name.clone());
        }
    }
    for ev in events.iter_mut() {
        if let FusedEventKind::ToolCompleted {
            tool_call_id: Some(id),
            tool_name,
            ..
        } = &mut ev.kind
            && tool_name.is_empty()
            && let Some(known) = names.get(id)
        {
            tool_name.clone_from(known);
        }
    }
}

fn merge_event(existing: &mut FusedAgentEvent, incoming: FusedAgentEvent) {
    existing.origins.extend(incoming.origins);
    if existing.origins.contains(&EventOrigin::NativeSession) {
        existing.fidelity = EventFidelity::SessionEnriched;
    } else if incoming.fidelity > existing.fidelity {
        existing.fidelity = incoming.fidelity;
    }
    existing.timestamp_ms = match (existing.timestamp_ms, incoming.timestamp_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if existing.session_id.is_none() {
        existing.session_id = incoming.session_id;
    }
    if existing.terminal_address.is_none() {
        existing.terminal_address = incoming.terminal_address;
    }
    if matches!(existing.kind, FusedEventKind::UsageRecorded { .. })
        && matches!(incoming.kind, FusedEventKind::UsageRecorded { .. })
    {
        merge_usage_kind(&mut existing.kind, incoming.kind);
    } else if incoming.kind.richness_score() > existing.kind.richness_score() {
        existing.kind = incoming.kind;
    }
}

/// Return `true` when `ev` originates from a timestamped durable session or
#[must_use]
pub fn is_cursor_anchor_event(ev: &FusedAgentEvent) -> bool {
    ev.timestamp_ms.is_some()
        && (ev.origins.contains(&EventOrigin::NativeSession)
            || ev.origins.contains(&EventOrigin::SpawnControl))
}

/// Fuse live `HerdrPty`, `NativeSession`, and `SpawnControl` streams via union,
#[must_use]
pub fn fuse_all_agent_events(
    herdr_events: Vec<FusedAgentEvent>,
    session_events: Vec<FusedAgentEvent>,
    control_events: Vec<FusedAgentEvent>,
) -> Vec<FusedAgentEvent> {
    let mut by_key: BTreeMap<String, (usize, FusedAgentEvent)> = BTreeMap::new();
    let mut seq = 0_usize;

    for ev in session_events
        .into_iter()
        .chain(control_events)
        .chain(herdr_events)
    {
        if let Some((_, existing)) = by_key.get_mut(&ev.canonical_key) {
            merge_event(existing, ev);
        } else {
            let key = ev.canonical_key.clone();
            by_key.insert(key, (seq, ev));
            seq += 1;
        }
    }

    let mut merged: Vec<(usize, FusedAgentEvent)> = by_key.into_values().collect();
    merged.sort_by_key(|(order, ev)| {
        (
            !is_cursor_anchor_event(ev),
            ev.timestamp_ms.unwrap_or(i64::MAX),
            *order,
        )
    });
    let mut events: Vec<FusedAgentEvent> = merged.into_iter().map(|(_, ev)| ev).collect();
    correlate_tool_names(&mut events);
    events
}

/// Slice a chronological fused event list strictly after `after_key` and keep at
#[must_use]
pub fn slice_events_after_key(
    events: Vec<FusedAgentEvent>,
    after_key: Option<&str>,
    limit: usize,
) -> (Vec<FusedAgentEvent>, Option<String>, bool, bool) {
    let (mut durable, transient): (Vec<FusedAgentEvent>, Vec<FusedAgentEvent>) =
        events.into_iter().partition(is_cursor_anchor_event);
    let latest_key = durable.last().map(|ev| ev.canonical_key.clone());
    let effective_limit = limit.max(1);
    let mut cursor_reset = false;
    let mut out = if let Some(cursor) = after_key.filter(|k| !k.is_empty()) {
        if let Some(pos) = durable.iter().rposition(|ev| ev.canonical_key == cursor) {
            durable.drain(..=pos);
            durable
        } else {
            cursor_reset = true;
            durable.extend(transient);
            durable
        }
    } else {
        durable.extend(transient);
        durable
    };
    let truncated = out.len() > effective_limit;
    if truncated {
        let drop_count = out.len() - effective_limit;
        out.drain(..drop_count);
    }
    (out, latest_key, truncated, cursor_reset)
}

#[derive(Default)]
struct SummaryAccum {
    sources_observed: BTreeSet<ObservabilitySource>,
    turn_count: usize,
    tool_call_count: usize,
    tool_error_count: usize,
    error_count: usize,
    blocked_count: usize,
    in_flight_tools: Vec<InFlightTool>,
    usage_by_key: BTreeMap<String, FusedEventKind>,
    first_event_at_ms: Option<i64>,
    last_event_at_ms: Option<i64>,
    last_tool_name: Option<String>,
    last_error: Option<String>,
    latest_failed: bool,
}

fn accumulate_event(acc: &mut SummaryAccum, ev: &FusedAgentEvent) {
    accumulate_origins_and_time(acc, ev);
    match &ev.kind {
        FusedEventKind::ProcessState {
            rule: Some(rule), ..
        } if rule.starts_with("osc7501") => {
            acc.sources_observed.insert(ObservabilitySource::Osc7501);
        }
        FusedEventKind::TurnCompleted { error, .. } => {
            acc.turn_count += 1;
            if let Some(err) = error {
                acc.error_count += 1;
                acc.last_error = Some(err.clone());
                acc.latest_failed = true;
            } else {
                acc.latest_failed = false;
            }
        }
        FusedEventKind::ToolStarted { .. } | FusedEventKind::ToolCompleted { .. } => {
            accumulate_tool_event(acc, ev);
        }
        FusedEventKind::UsageRecorded { .. } => {
            accumulate_usage_event(acc, &ev.canonical_key, &ev.kind);
        }
        FusedEventKind::PromptBlocked { .. } => {
            acc.blocked_count += 1;
        }
        FusedEventKind::ErrorObserved { message } => {
            acc.error_count += 1;
            acc.last_error = Some(message.clone());
            acc.latest_failed = true;
        }
        FusedEventKind::AssistantMessage { .. } => {
            acc.latest_failed = false;
        }
        _ => {}
    }
}

fn accumulate_origins_and_time(acc: &mut SummaryAccum, ev: &FusedAgentEvent) {
    for origin in &ev.origins {
        acc.sources_observed.insert(match origin {
            EventOrigin::HerdrPty => ObservabilitySource::HerdrPty,
            EventOrigin::NativeSession => ObservabilitySource::NativeSession,
            EventOrigin::SpawnControl => ObservabilitySource::SpawnControl,
        });
    }
    if let Some(ts) = ev.timestamp_ms {
        acc.first_event_at_ms = Some(acc.first_event_at_ms.map_or(ts, |p| p.min(ts)));
        acc.last_event_at_ms = Some(acc.last_event_at_ms.map_or(ts, |p| p.max(ts)));
    }
}

fn accumulate_tool_event(acc: &mut SummaryAccum, ev: &FusedAgentEvent) {
    match &ev.kind {
        FusedEventKind::ToolStarted {
            tool_call_id,
            tool_name,
            summary,
        } => {
            acc.tool_call_count += 1;
            acc.last_tool_name = Some(tool_name.clone());
            acc.latest_failed = false;
            let already_tracked = tool_call_id.as_deref().is_some_and(|id| {
                acc.in_flight_tools
                    .iter()
                    .any(|t| t.tool_call_id.as_deref() == Some(id))
            });
            if !already_tracked {
                acc.in_flight_tools.push(InFlightTool {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    summary: summary.clone(),
                    started_at_ms: ev.timestamp_ms,
                });
            }
        }
        FusedEventKind::ToolCompleted {
            tool_call_id,
            tool_name,
            ok,
            summary,
            ..
        } => {
            if !tool_name.is_empty() {
                acc.last_tool_name = Some(tool_name.clone());
            }
            if let Some(id) = tool_call_id {
                acc.in_flight_tools
                    .retain(|t| t.tool_call_id.as_deref() != Some(id.as_str()));
            }
            if *ok {
                acc.latest_failed = false;
            } else {
                acc.tool_error_count += 1;
                if !summary.is_empty() {
                    acc.last_error = Some(summary.clone());
                }
                acc.latest_failed = true;
            }
        }
        _ => {}
    }
}

fn accumulate_usage_event(acc: &mut SummaryAccum, key: &str, kind: &FusedEventKind) {
    if !matches!(kind, FusedEventKind::UsageRecorded { .. }) {
        return;
    }
    if let Some(existing) = acc.usage_by_key.get_mut(key) {
        merge_usage_kind(existing, kind.clone());
    } else {
        acc.usage_by_key.insert(key.to_string(), kind.clone());
    }
}

fn fold_usage_totals(usage_by_key: &BTreeMap<String, FusedEventKind>) -> UsageTotals {
    let (mut per_msg, mut max_cum) = (UsageTotals::default(), UsageTotals::default());
    for kind in usage_by_key.values() {
        if let FusedEventKind::UsageRecorded {
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cumulative,
        } = kind
        {
            let (dst, op): (&mut UsageTotals, fn(u64, u64) -> u64) = if *cumulative {
                (&mut max_cum, u64::max)
            } else {
                (&mut per_msg, u64::saturating_add)
            };
            if let Some(m) = model {
                dst.last_model = Some(m.clone());
            }
            dst.input_tokens = op(dst.input_tokens, *input_tokens);
            dst.output_tokens = op(dst.output_tokens, *output_tokens);
            dst.cache_read_tokens = op(dst.cache_read_tokens, *cache_read_tokens);
            dst.cache_write_tokens = op(dst.cache_write_tokens, *cache_write_tokens);
        }
    }
    UsageTotals {
        last_model: per_msg.last_model.or(max_cum.last_model),
        input_tokens: per_msg.input_tokens.max(max_cum.input_tokens),
        output_tokens: per_msg.output_tokens.max(max_cum.output_tokens),
        cache_read_tokens: per_msg.cache_read_tokens.max(max_cum.cache_read_tokens),
        cache_write_tokens: per_msg.cache_write_tokens.max(max_cum.cache_write_tokens),
    }
}

fn derive_agent_health(input: &SummaryInput<'_>, acc: &SummaryAccum) -> AgentHealth {
    if !input.is_live {
        return AgentHealth::Exited {};
    }
    if input.agent_status == crate::port::AgentStatus::Blocked {
        return AgentHealth::Blocked {
            rule: input.active_rule.unwrap_or("blocked").to_string(),
        };
    }
    if let SessionDiscoveryStatus::ReadFailed { reason } = &input.discovery_status {
        return AgentHealth::Degraded {
            reason: reason.clone(),
        };
    }
    let combined_errors = acc.error_count.saturating_add(acc.tool_error_count);
    if acc.latest_failed && combined_errors > 0 {
        return AgentHealth::Erroring {
            error_count: combined_errors,
        };
    }
    if input.agent_status == crate::port::AgentStatus::Working {
        let has_active_child = input
            .process_tree
            .is_some_and(|t| t.child_count > 0 && t.active_leaf_command.is_some());
        if !has_active_child
            && let (Some(now), Some(last)) = (input.now_ms, acc.last_event_at_ms)
            && let Some(diff) = now.checked_sub(last)
            && diff >= STALL_THRESHOLD_MS
        {
            return AgentHealth::Stalled {
                silent_ms: u64::try_from(diff).unwrap_or(u64::MAX),
            };
        }
        return AgentHealth::Busy {};
    }
    if combined_errors > 0 && input.agent_status == crate::port::AgentStatus::Unknown {
        return AgentHealth::Erroring {
            error_count: combined_errors,
        };
    }
    AgentHealth::Healthy {}
}

/// Compute structured [`AgentObservabilitySummary`] across the full fused event
#[must_use]
pub fn summarize_agent_observability(input: &SummaryInput<'_>) -> AgentObservabilitySummary {
    let mut acc = SummaryAccum::default();
    if input.has_osc_signal {
        acc.sources_observed.insert(ObservabilitySource::Osc7501);
    }
    if input.process_tree.is_some() {
        acc.sources_observed.insert(ObservabilitySource::ProcTree);
    }
    for ev in input.events {
        accumulate_event(&mut acc, ev);
    }
    let health = derive_agent_health(input, &acc);
    AgentObservabilitySummary {
        health,
        discovery_status: input.discovery_status.clone(),
        sources_observed: acc.sources_observed,
        turn_count: acc.turn_count,
        tool_call_count: acc.tool_call_count,
        tool_error_count: acc.tool_error_count,
        error_count: acc.error_count,
        blocked_count: acc.blocked_count,
        in_flight_tools: acc.in_flight_tools,
        usage_totals: fold_usage_totals(&acc.usage_by_key),
        first_event_at_ms: acc.first_event_at_ms,
        last_event_at_ms: acc.last_event_at_ms,
        last_tool_name: acc.last_tool_name,
        last_error: acc.last_error,
    }
}
