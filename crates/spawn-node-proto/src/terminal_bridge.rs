//! Wire contract for the node-to-gateway terminal bridge (`GET /node/v1/terminal-bridge`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use spawn_core::agent_events::{SessionAttachment, TerminalTelemetrySummary};
use spawn_core::port::AgentStatus;
pub use spawn_core::tui::{
    AgentPhase, MAX_RESPOND_ANSWER_BYTES, MAX_RESPOND_ANSWER_CHARS, MAX_RESPOND_ANSWER_ITEMS,
    RespondAnswerValue,
};
use spawn_core::tui::{DiscoveredTerminal, TerminalLiveState, TerminalOrigin};

use crate::keys::decode_signature;
use crate::response::{RequestId, response_signing_input};
use crate::{Error, PublicKey, json};

pub use crate::heartbeat::{GuardianBeat, GuardianFallbackReason};

/// WebSocket subprotocol negotiated on `GET /node/v1/terminal-bridge`.
pub const BRIDGE_WS_SUBPROTOCOL: &str = "spawn-node-bridge.v1";
/// Signed timestamp header carried on HTTP `101 Switching Protocols` upgrades.
pub const HEADER_SERVER_TIME_MS: &str = "Spawn-Server-Time-Ms";
/// Loopback upgrade subprotocol negotiated on `/internal/v1/terminals/<node>/<local>/attach`.
pub const ADMIN_RELAY_SUBPROTOCOL: &str = "spawn-herdr-relay.v1";
/// Validity window in seconds for a cached terminal inventory pushed by a node
/// (>3x `spawn-node`'s ~9 s idle refresh cadence; disconnect/revocation evicts immediately).
pub const INVENTORY_TTL_SECS: u64 = 30;
/// Maximum terminals permitted in one inventory push frame.
pub const MAX_TERMINALS_PER_PUSH: usize = 256;
/// Maximum WebSocket frame payload accepted on the bridge (256 KiB).
pub const MAX_BRIDGE_WS_PAYLOAD: usize = 256 * 1024;
/// Maximum ASCII byte length for an attach stream identifier.
pub const MAX_STREAM_ID_LEN: usize = 64;
/// Maximum styled/plain snapshot payload inside a [`RemoteRawSnapshot`].
pub const MAX_SNAPSHOT_VT_BYTES: usize = 192 * 1024;
/// Binary WebSocket bridge frame format version.
pub const BINARY_FRAME_VERSION: u8 = 1;
/// `herdr-core` wire frame type for raw PTY output/input bytes.
pub const WIRE_DATA: u8 = 0;
/// `herdr-core` wire frame type for byte-credit grants (`u32` LE).
pub const WIRE_CREDIT: u8 = 1;
/// `herdr-core` wire frame type for orderly channel close.
pub const WIRE_CLOSE: u8 = 2;
/// `herdr-core` wire frame type for PTY resize (`cols: u16le, rows: u16le`).
pub const WIRE_RESIZE: u8 = 3;
/// `BridgeAttachOpen.mode` value for passive observe-only attachment.
pub const ATTACH_MODE_OBSERVE: &str = "observe";
/// `BridgeAttachOpen.mode` value for bidirectional interactive attachment.
pub const ATTACH_MODE_INTERACTIVE: &str = "interactive";
/// Maximum raw stdin bytes in one interactive client→node `WIRE_DATA` frame.
pub const MAX_ATTACH_INPUT_PAYLOAD: usize = 64 * 1024;
/// Maximum character count for [`NodeTerminalSummary::current_activity`].
pub const MAX_ACTIVITY_CHARS: usize = 120;
/// Maximum number of tail lines carried in [`NodeTerminalSummary::screen_preview`].
pub const MAX_SCREEN_PREVIEW_LINES: usize = 8;
/// Maximum character count per line in [`NodeTerminalSummary::screen_preview`].
pub const MAX_SCREEN_PREVIEW_LINE_CHARS: usize = 120;
/// Reserved node-local target accepted exclusively for [`BridgeRpcCommand::EnsureGuardian`].
pub const GUARDIAN_RPC_LOCAL: &str = "_guardian";

/// Typed mode of one attach stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BridgeAttachMode {
    /// Passive observe-only attach (default).
    #[default]
    Observe,
    /// Bidirectional interactive attach.
    Interactive,
}

impl BridgeAttachMode {
    /// Exact wire/query string for this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observe => ATTACH_MODE_OBSERVE,
            Self::Interactive => ATTACH_MODE_INTERACTIVE,
        }
    }

    /// Parse the strict wire vocabulary.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            ATTACH_MODE_OBSERVE => Some(Self::Observe),
            ATTACH_MODE_INTERACTIVE => Some(Self::Interactive),
            _ => None,
        }
    }

    /// Whether this mode permits upstream stdin/resize frames.
    #[must_use]
    pub const fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }
}

fn is_safe_ident(value: &str, max_len: usize) -> bool {
    if value.is_empty() || value.len() > max_len || value.contains("..") {
        return false;
    }
    let bytes = value.as_bytes();
    bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate a node-local terminal address.
pub fn is_safe_local_terminal(value: &str) -> bool {
    is_safe_ident(value, 128)
}

/// Validate a canonical node name before `<node>/<local>` composition.
pub fn is_safe_node_name(value: &str) -> bool {
    is_safe_ident(value, 128)
}

/// Validate a bridge attach stream identifier.
pub fn is_safe_stream_id(value: &str) -> bool {
    is_safe_ident(value, MAX_STREAM_ID_LEN)
}

/// Return `true` if `value` contains an ASCII NUL byte.
pub fn has_nul(value: &str) -> bool {
    value.as_bytes().contains(&0)
}

/// Return `true` if `value` contains any control character (C0, DEL, or C1).
pub(crate) fn has_control(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn any_opt_nul(fields: &[Option<&str>]) -> bool {
    fields.iter().flatten().any(|s| has_nul(s))
}

fn validate_response_pair<T>(
    id: &str,
    id_err: &'static str,
    ok: Option<&T>,
    err: Option<&BridgeRpcError>,
    both_err: &'static str,
    validate_ok: impl FnOnce(&T) -> Result<(), Error>,
) -> Result<(), Error> {
    if !is_safe_stream_id(id) {
        return Err(Error::Body(id_err));
    }
    match (ok, err) {
        (Some(val), None) => validate_ok(val),
        (None, Some(e)) => e.validate(),
        _ => Err(Error::Body(both_err)),
    }
}

/// Caller visibility enforced before touching external terminals on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeScope {
    /// Only Spawn-managed terminals.
    SpawnManagedOnly,
    /// Both Spawn-managed and external user terminals.
    All,
}

/// Float-free wire mirror of `herdr-core` OSC 7501 status metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeOscStatus {
    /// Agent activity state word.
    pub state: String,
    /// Optional structured wait/notification kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Optional bounded progress percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    /// Emitting application identifier.
    #[serde(default)]
    pub app: String,
    /// Optional status title.
    #[serde(default)]
    pub title: String,
    /// Detailed status message body.
    #[serde(default)]
    pub msg: String,
}

impl BridgeOscStatus {
    /// Reject embedded NUL bytes and out-of-range progress percentages.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            !has_control(&self.state)
                && self.kind.as_deref().is_none_or(|k| !has_control(k))
                && !has_control(&self.app)
                && !has_control(&self.title)
                && !has_control(&self.msg)
                && self.progress.is_none_or(|pct| pct <= 100),
            "invalid osc_status field",
        )
    }

    /// Convert to the raw JSON shape accepted by `herdr-witness` `OscStatus::from_json`.
    pub fn to_json_value(&self) -> serde_json::Value {
        let mut val = serde_json::to_value(self).unwrap_or_default();
        if let Some(map) = val.as_object_mut() {
            map.retain(|_, v| v.as_str() != Some(""));
            map.insert("state".into(), serde_json::json!(self.state));
        }
        val
    }
}

/// Summary of one `herdr-core` terminal hosted on a remote node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTerminalSummary {
    /// Supports structured turns without PTY input.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub structured_driver: bool,
    /// Driver advertised by the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_kind: Option<String>,
    /// Node-local terminal address.
    pub local: String,
    /// Optional human-assigned terminal name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Spawn-managed vs external terminal origin.
    pub origin: TerminalOrigin,
    /// Live vs exited state.
    pub state: TerminalLiveState,
    /// Terminal working directory.
    #[serde(default)]
    pub cwd: String,
    /// Window / OSC title.
    #[serde(default)]
    pub title: String,
    /// Original launch argv.
    #[serde(default)]
    pub argv: Vec<String>,
    /// Arbitrary metadata labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Width in columns.
    pub cols: u16,
    /// Height in rows.
    pub rows: u16,
    /// Detected agent runtime name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Observed coarse agent activity status.
    pub agent_status: AgentStatus,
    /// Optional fine-grained 7-state agent execution phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_phase: Option<AgentPhase>,
    /// Concise human-readable current activity line (<= 120 chars, no NUL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_activity: Option<String>,
    /// Bounded plain-text tail lines from the live terminal screen (<= 8 lines, <= 120 chars each).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_preview: Option<Vec<String>>,
    /// Discovered native session attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionAttachment>,
    /// Host-observed process tree, memory, and session telemetry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TerminalTelemetrySummary>,
    /// Monotonic turn counter.
    #[serde(default)]
    pub turn: u64,
    /// Whether shell stays open after exit.
    #[serde(default)]
    pub keep: bool,
}

impl NodeTerminalSummary {
    /// Validate identifier safety, bounded activity length, and NUL absence.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_safe_local_terminal(&self.local)
                && !has_control(&self.cwd)
                && self.name.as_deref().is_none_or(|s| !has_control(s))
                && self.driver_kind.as_deref().is_none_or(|s| !has_control(s))
                && self.agent.as_deref().is_none_or(|s| !has_control(s))
                && !has_control(&self.title)
                && self
                    .current_activity
                    .as_deref()
                    .is_none_or(|a| a.chars().count() <= MAX_ACTIVITY_CHARS && !has_control(a))
                && self.screen_preview.as_ref().is_none_or(|lines| {
                    lines.len() <= MAX_SCREEN_PREVIEW_LINES
                        && lines.iter().all(|line| {
                            !has_control(line)
                                && line.chars().count() <= MAX_SCREEN_PREVIEW_LINE_CHARS
                        })
                })
                && !self.argv.iter().any(|a| has_control(a))
                && !self
                    .labels
                    .iter()
                    .any(|(k, v)| has_control(k) || has_control(v)),
            "invalid terminal summary field",
        )
    }

    /// Stamp gateway-verified `node_name` to produce a [`DiscoveredTerminal`].
    pub fn to_discovered(&self, node_name: &str) -> DiscoveredTerminal {
        let clean = |raw: &str, max: usize| -> String {
            spawn_core::tui::sanitize_title(raw)
                .chars()
                .take(max)
                .collect()
        };
        let mut discovered = DiscoveredTerminal {
            structured_driver: self.structured_driver,
            driver_kind: self.driver_kind.clone(),
            address: format!("{node_name}/{}", self.local),
            machine: Some(node_name.to_string()),
            name: self.name.clone(),
            origin: self.origin.clone(),
            state: self.state.clone(),
            cwd: self.cwd.clone(),
            title: spawn_core::tui::sanitize_title(&self.title),
            argv: self.argv.clone(),
            labels: self.labels.clone(),
            cols: self.cols,
            rows: self.rows,
            agent: self
                .agent
                .as_deref()
                .map(|s| clean(s, 128))
                .filter(|s| !s.is_empty()),
            agent_status: self.agent_status,
            agent_phase: self.agent_phase,
            current_activity: self
                .current_activity
                .as_deref()
                .map(|s| clean(s, MAX_ACTIVITY_CHARS))
                .filter(|s| !s.is_empty()),
            screen_preview: self
                .screen_preview
                .as_deref()
                .and_then(spawn_core::tui::sanitize_screen_preview),
            session: self.session.clone(),
            telemetry: self.telemetry.clone(),
            turn: self.turn,
            keep: self.keep,
        };
        discovered.redact_metadata();
        discovered
    }
}

/// Periodic or event-driven inventory snapshot pushed from a connected node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalInventoryPush {
    /// Monotonic per-connection inventory sequence number.
    pub seq: u64,
    /// Active/retained terminals currently hosted by the node.
    pub terminals: Vec<NodeTerminalSummary>,
}

impl TerminalInventoryPush {
    /// Enforce collection cap and per-terminal invariants.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            self.terminals.len() <= MAX_TERMINALS_PER_PUSH,
            "terminal inventory exceeds cap",
        )?;
        self.terminals
            .iter()
            .try_for_each(NodeTerminalSummary::validate)
    }
}

/// Control-plane request to inspect a single node-local terminal screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeSnapshotRequest {
    /// Correlation identifier.
    pub id: String,
    /// Safe node-local terminal name.
    pub local: String,
    /// Caller visibility scope.
    pub scope: BridgeScope,
}

impl BridgeSnapshotRequest {
    /// Validate identifiers.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_safe_stream_id(&self.id) && is_safe_local_terminal(&self.local),
            "invalid snapshot request identifier",
        )
    }
}

const fn default_agent_status() -> AgentStatus {
    AgentStatus::Unknown
}

/// Raw snapshot material captured on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRawSnapshot {
    /// Safe node-local terminal name.
    pub local: String,
    /// Terminal ownership classification.
    pub origin: TerminalOrigin,
    /// Live vs exited state.
    pub state: TerminalLiveState,
    /// Width in columns.
    pub cols: u16,
    /// Height in rows.
    pub rows: u16,
    /// Optional window / OSC title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Framed `first_paint` styled VT bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_vt: Option<String>,
    /// Plain text captured from `terminal.read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
    /// Source mode reported by `terminal.read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
    /// Whether `terminal.read` included the complete requested range.
    #[serde(default)]
    pub complete: bool,
    /// Optional truncation reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Optional structured OSC 7501 status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub osc_status: Option<BridgeOscStatus>,
    /// Node-detected agent engine name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Fallback observed coarse agent status.
    #[serde(default = "default_agent_status")]
    pub agent_status: AgentStatus,
    /// Optional fine-grained 7-state agent execution phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_phase: Option<AgentPhase>,
    /// Monotonic turn counter.
    #[serde(default)]
    pub turn: u64,
    /// Optional structured T3 Code projection JSON (`messages` + `pending_requests`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t3_json: Option<String>,
}

impl RemoteRawSnapshot {
    /// Validate payload sizes, identifier safety, and optional NUL absence.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_safe_local_terminal(&self.local)
                && !self.title.as_deref().is_some_and(has_control)
                && !self.how.as_deref().is_some_and(has_control)
                && !self.why.as_deref().is_some_and(has_control)
                && !self.agent.as_deref().is_some_and(has_control)
                && !self.t3_json.as_deref().is_some_and(has_nul)
                && self
                    .raw_vt
                    .as_ref()
                    .is_none_or(|v| v.len() <= MAX_SNAPSHOT_VT_BYTES)
                && self
                    .raw_text
                    .as_ref()
                    .is_none_or(|t| t.len() <= MAX_SNAPSHOT_VT_BYTES)
                && self.t3_json.as_ref().is_none_or(|j| j.len() <= 128 * 1024),
            "invalid remote snapshot field",
        )?;
        self.osc_status
            .as_ref()
            .map_or(Ok(()), BridgeOscStatus::validate)
    }
}

/// Typed, allowlisted `herdr-core` action RPCs permitted across the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeRpcCommand {
    /// Submit pasted text + Enter via `terminal.send`.
    #[serde(rename = "terminal.send")]
    Send {
        /// Text payload to paste and submit.
        text: String,
        /// Bypass busy checks when `true`.
        #[serde(default)]
        force: bool,
        /// Conditional delivery precondition.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        only_if: Option<String>,
        /// Optional settle wait timeout in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_timeout_ms: Option<u64>,
    },
    /// Deliver validated VT key chords via `terminal.keys`.
    #[serde(rename = "terminal.keys")]
    Keys {
        /// Key chord specs.
        keys: Vec<String>,
    },
    /// Interrupt the foreground program via `terminal.interrupt`.
    #[serde(rename = "terminal.interrupt")]
    Interrupt {
        /// Optional observation timeout in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Event-driven wait via `terminal.wait`.
    #[serde(rename = "terminal.wait")]
    Wait {
        /// Previously observed turn counter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_turn: Option<u64>,
        /// Optional substring matcher.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_contains: Option<String>,
        /// Maximum wait duration in milliseconds.
        timeout_ms: u64,
    },
    /// On-demand summon/ensure of the node's guardian terminal via `guardian.ensure`.
    #[serde(rename = "guardian.ensure")]
    EnsureGuardian {},
    /// Respond to a pending T3 Code runtime request (approval or user input) via `terminal.respond`.
    #[serde(rename = "terminal.respond")]
    RespondRequest {
        /// Pending runtime request identifier.
        request_id: String,
        /// Approval decision (`accept`, `acceptForSession`, `acceptAlways`, `decline`, `cancel`, `dismiss`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<String>,
        /// Optional feedback accompanying a decision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
        /// Answers keyed by question identifier for `user_input` requests.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        answers: BTreeMap<String, RespondAnswerValue>,
    },
}

impl BridgeRpcCommand {
    /// Validate command bounds and NUL safety.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Send { text, only_if, .. }
                if text.len() > 64 * 1024
                    || any_opt_nul(&[Some(text.as_str()), only_if.as_deref()]) =>
            {
                Err(Error::Body("invalid terminal.send command"))
            }
            Self::Keys { keys }
                if keys.is_empty()
                    || keys.len() > 64
                    || keys.iter().any(|k| k.is_empty() || has_nul(k)) =>
            {
                Err(Error::Body("invalid terminal.keys command"))
            }
            Self::Wait {
                output_contains, ..
            } if output_contains.as_deref().is_some_and(has_nul) => {
                Err(Error::Body("invalid terminal.wait command"))
            }
            Self::RespondRequest {
                request_id,
                decision,
                feedback,
                answers,
            } if request_id.is_empty()
                || request_id.len() > 256
                || has_nul(request_id)
                || (decision.is_none() && answers.is_empty())
                || decision
                    .as_deref()
                    .is_some_and(|d| d.is_empty() || d.len() > 64 || has_nul(d))
                || feedback
                    .as_deref()
                    .is_some_and(|f| f.len() > 8192 || has_nul(f))
                || answers.len() > 32
                || answers
                    .iter()
                    .any(|(k, v)| k.is_empty() || k.len() > 128 || has_nul(k) || !v.is_valid()) =>
            {
                Err(Error::Body("invalid terminal.respond command"))
            }
            _ => Ok(()),
        }
    }
}

/// Control-plane request to execute one allowlisted `herdr-core` action RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeRpcRequest {
    /// Correlation identifier.
    pub id: String,
    /// Safe node-local terminal name.
    pub local: String,
    /// Caller visibility scope.
    pub scope: BridgeScope,
    /// Typed allowlisted action command.
    pub command: BridgeRpcCommand,
}

impl BridgeRpcRequest {
    /// Validate request identifiers and nested command.
    pub fn validate(&self) -> Result<(), Error> {
        let local_ok = match &self.command {
            BridgeRpcCommand::EnsureGuardian {} => {
                self.local == GUARDIAN_RPC_LOCAL || is_safe_local_terminal(&self.local)
            }
            _ => is_safe_local_terminal(&self.local),
        };
        crate::ensure_body(
            is_safe_stream_id(&self.id) && local_ok,
            "invalid rpc request identifier",
        )?;
        self.command.validate()
    }
}

/// Loopback `POST /internal/v1/terminals/<node>/<local>/rpc` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminRpcBody {
    /// Caller visibility scope.
    pub scope: BridgeScope,
    /// Typed allowlisted action command.
    pub command: BridgeRpcCommand,
}

impl AdminRpcBody {
    /// Validate the nested action command.
    pub fn validate(&self) -> Result<(), Error> {
        self.command.validate()
    }
}

/// Typed float-free outcome of executing a [`BridgeRpcCommand`] on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeRpcResult {
    /// Outcome of `terminal.send`.
    #[serde(rename = "terminal.send")]
    Send {
        /// Current OSC 7501 status word.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Terminal turn counter after send.
        #[serde(default)]
        turn: u64,
        /// Whether `terminal.send` started a turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started: Option<bool>,
    },
    /// Outcome of `terminal.keys`.
    #[serde(rename = "terminal.keys")]
    Keys {
        /// Current OSC 7501 status word.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Terminal turn counter after keys delivery.
        #[serde(default)]
        turn: u64,
    },
    /// Outcome of `terminal.interrupt`.
    #[serde(rename = "terminal.interrupt")]
    Interrupt {
        /// Raw Herdr outcome string.
        outcome: String,
        /// Key specification actually sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Outcome of `terminal.wait`.
    #[serde(rename = "terminal.wait")]
    Wait {
        /// Resolved terminal address.
        terminal: String,
        /// Whether the foreground process exited while waiting.
        ended: bool,
        /// Raw Herdr wait reason.
        reason: String,
        /// Numeric exit status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// Signal number when killed by a signal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        /// Prior state name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// Current OSC 7501 status word.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Terminal turn counter at wait completion.
        #[serde(default)]
        turn: u64,
    },
    /// Outcome of `guardian.ensure`.
    #[serde(rename = "guardian.ensure")]
    EnsureGuardian {
        /// Node-local guardian terminal identifier.
        terminal: String,
        /// Guardian readiness status (`"live"`, `"starting"`, `"degraded"`, ...).
        status: String,
        /// Active guardian engine name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<String>,
        /// Active guardian model identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Whether the guardian is currently running on a fallback model.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fallback: bool,
        /// Closed failover reason when `fallback` is true or `status` is `"degraded"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback_reason: Option<GuardianFallbackReason>,
    },
    /// Outcome of `terminal.respond`.
    #[serde(rename = "terminal.respond")]
    RespondRequest {
        /// Runtime request identifier answered.
        request_id: String,
        /// Outcome word (`"responded"`, `"dismissed"`).
        outcome: String,
    },
}

impl BridgeRpcResult {
    /// Reject NUL bytes across string fields.
    pub fn validate(&self) -> Result<(), Error> {
        let bad = match self {
            Self::Send { status, .. } | Self::Keys { status, .. } => {
                any_opt_nul(&[status.as_deref()])
            }
            Self::Interrupt { outcome, key } => any_opt_nul(&[Some(outcome), key.as_deref()]),
            Self::Wait {
                terminal,
                reason,
                from,
                status,
                ..
            } => any_opt_nul(&[
                Some(terminal),
                Some(reason),
                from.as_deref(),
                status.as_deref(),
            ]),
            Self::EnsureGuardian {
                terminal,
                status,
                engine,
                model,
                fallback,
                fallback_reason,
            } => {
                !is_safe_local_terminal(terminal)
                    || status.is_empty()
                    || status.len() > 64
                    || engine.as_deref().is_some_and(|e| e.len() > 64)
                    || model
                        .as_deref()
                        .is_some_and(|m| m.len() > crate::heartbeat::MAX_GUARDIAN_CANDIDATE_LEN)
                    || (fallback_reason.is_some() && !*fallback && status != "degraded")
                    || any_opt_nul(&[
                        Some(terminal),
                        Some(status),
                        engine.as_deref(),
                        model.as_deref(),
                    ])
            }
            Self::RespondRequest {
                request_id,
                outcome,
            } => {
                request_id.is_empty()
                    || request_id.len() > 256
                    || outcome.is_empty()
                    || outcome.len() > 64
                    || any_opt_nul(&[Some(request_id), Some(outcome)])
            }
        };
        if bad {
            Err(Error::Body("invalid rpc result field"))
        } else {
            Ok(())
        }
    }
}

/// Structured HTTP-mappable error returned across the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeRpcError {
    /// Suggested HTTP status code (`400..=599`).
    pub status: u16,
    /// Stable machine error kind.
    pub kind: String,
    /// Bounded human diagnostic string without secrets.
    pub message: String,
}

impl BridgeRpcError {
    /// Validate HTTP status range and NUL-free error fields.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            (400..=599).contains(&self.status)
                && !self.kind.is_empty()
                && !any_opt_nul(&[Some(&self.kind), Some(&self.message)]),
            "invalid bridge error payload",
        )
    }
}

/// Node response to a [`BridgeSnapshotRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeSnapshotResponse {
    /// Matching request identifier.
    pub id: String,
    /// Captured snapshot payload on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<RemoteRawSnapshot>,
    /// Failure details on error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeRpcError>,
}

impl BridgeSnapshotResponse {
    /// Ensure exactly one of `snapshot` or `error` is present and valid.
    pub fn validate(&self) -> Result<(), Error> {
        validate_response_pair(
            &self.id,
            "invalid snapshot response id",
            self.snapshot.as_ref(),
            self.error.as_ref(),
            "snapshot response must carry snapshot or error",
            RemoteRawSnapshot::validate,
        )
    }
}

/// Node response to a [`BridgeRpcRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeRpcResponse {
    /// Matching request identifier.
    pub id: String,
    /// Action RPC outcome on success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<BridgeRpcResult>,
    /// Failure details on error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeRpcError>,
}

impl BridgeRpcResponse {
    /// Ensure exactly one of `result` or `error` is present and valid.
    pub fn validate(&self) -> Result<(), Error> {
        validate_response_pair(
            &self.id,
            "invalid rpc response id",
            self.result.as_ref(),
            self.error.as_ref(),
            "rpc response must carry result or error",
            BridgeRpcResult::validate,
        )
    }
}

/// Control-plane request to open an attach stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachOpen {
    /// Unique stream identifier.
    pub stream_id: String,
    /// Safe node-local terminal name.
    pub local: String,
    /// Caller visibility scope.
    pub scope: BridgeScope,
    /// Column width hint.
    pub cols: u16,
    /// Row height hint.
    pub rows: u16,
    /// Optional attach mode (`"observe"` | `"interactive"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl BridgeAttachOpen {
    /// Validate identifiers and optional mode vocabulary.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_safe_stream_id(&self.stream_id) && is_safe_local_terminal(&self.local),
            "invalid attach_open identifier",
        )?;
        crate::ensure_body(
            self.mode
                .as_deref()
                .is_none_or(|m| BridgeAttachMode::parse(m).is_some()),
            "invalid attach_open mode",
        )
    }

    /// Return the typed attach mode (defaults to observe).
    #[must_use]
    pub fn attach_mode(&self) -> BridgeAttachMode {
        self.mode
            .as_deref()
            .and_then(BridgeAttachMode::parse)
            .unwrap_or_default()
    }
}

/// Node acknowledgment once `terminal.attach` succeeds or fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachReady {
    /// Matching stream identifier.
    pub stream_id: String,
    /// Whether `WIRE_RESIZE` notifications will be emitted.
    #[serde(default)]
    pub resize_notifications: bool,
    /// Present when opening the attach stream failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeRpcError>,
}

impl BridgeAttachReady {
    /// Validate identifier and optional error.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_safe_stream_id(&self.stream_id),
            "invalid attach_ready stream_id",
        )?;
        self.error.as_ref().map_or(Ok(()), BridgeRpcError::validate)
    }
}

/// Backpressure byte-credit notification forwarded to `herdr-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachCredit {
    /// Matching stream identifier.
    pub stream_id: String,
    /// Number of observed bytes acked by the consumer.
    pub bytes: u32,
}

impl BridgeAttachCredit {
    /// Ensure valid stream id and non-zero credit grant.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_safe_stream_id(&self.stream_id) && self.bytes > 0,
            "invalid attach_credit frame",
        )
    }
}

/// Close signal for an active attach stream in either direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachClose {
    /// Matching stream identifier.
    pub stream_id: String,
    /// Optional bounded UTF-8 close reason.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

impl BridgeAttachClose {
    /// Validate stream identifier and bounded NUL-free reason.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(
            is_safe_stream_id(&self.stream_id)
                && !has_nul(&self.reason)
                && self.reason.len() <= 256,
            "invalid attach_close frame",
        )
    }
}

/// Outcome of a structured driver submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnDisposition {
    /// Applied to an active turn.
    Steered,
    /// Accepted for the next turn.
    Queued,
    /// Stopped the requested turn.
    Interrupted,
    /// Refused without falling back to PTY.
    Rejected,
}

/// Timeline vocabulary shared with the node driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnItemKind {
    /// Streaming text.
    AssistantDelta,
    /// Complete message.
    AssistantMessage,
    /// Invocation.
    ToolCall,
    /// Invocation output.
    ToolResult,
    /// Reasoning summary.
    Reasoning,
    /// Waiting for intervention.
    Blocked,
    /// Successful end.
    Completed,
    /// Failed end.
    Failed,
}

/// Closed MCP allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolName {
    /// Report progress or yield.
    SpawnReport,
    /// Assign a child.
    SpawnDelegateTask,
    /// Subscribe to an event.
    SpawnWait,
    /// Read a bounded timeline page.
    SpawnReadThread,
}

/// One typed event. Tool metadata may be omitted for plain messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnItem {
    /// Event kind.
    pub kind: TurnItemKind,
    /// Display text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Invoked tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Correlates call and result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Driver-specific details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

/// Additive frames use `type`; legacy PTY frames retain `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum RuntimeFrame {
    /// Amend an active turn.
    #[serde(rename = "turn.steer")]
    Steer {
        /// Managed session.
        session_id: String,
        /// Active turn.
        turn_id: String,
        /// Idempotency key.
        msg_id: String,
        /// Instruction.
        text: String,
    },
    /// Queue the next turn.
    #[serde(rename = "turn.followup")]
    Followup {
        /// Managed session.
        session_id: String,
        /// Idempotency key.
        msg_id: String,
        /// Instruction.
        text: String,
    },
    /// Interrupt; the turn id correlates the ack.
    #[serde(rename = "turn.interrupt")]
    Interrupt {
        /// Managed session.
        session_id: String,
        /// Active turn.
        turn_id: String,
        /// Reason for stopping.
        reason: String,
    },
    /// Driver receipt.
    #[serde(rename = "turn.ack")]
    Ack {
        /// Managed session.
        session_id: String,
        /// Corresponding message.
        msg_id: String,
        /// Delivery outcome.
        disposition: TurnDisposition,
        /// Optional refusal detail.
        reason: Option<String>,
    },
    /// Append-only timeline event.
    #[serde(rename = "turn.item")]
    Item {
        /// Managed session.
        session_id: String,
        /// Producing turn.
        turn_id: String,
        /// Per-turn sequence.
        seq: u64,
        /// Node timestamp.
        ts_ms: u64,
        /// Event contents.
        item: TurnItem,
    },
    /// Node-side MCP invocation.
    #[serde(rename = "mcp.request")]
    Request {
        /// Managed session.
        session_id: String,
        /// Correlation key.
        call_id: String,
        /// Allowed operation.
        tool: McpToolName,
        /// Tool parameters.
        arguments: serde_json::Map<String, serde_json::Value>,
    },
    /// Control-plane MCP result.
    #[serde(rename = "mcp.response")]
    Response {
        /// Managed session.
        session_id: String,
        /// Correlation key.
        call_id: String,
        /// True only for a successful result.
        ok: bool,
        /// Success value.
        result: Option<serde_json::Value>,
        /// Error detail.
        error: Option<String>,
    },
}

impl RuntimeFrame {
    /// Session whose authority must be checked against the authenticated node.
    pub fn session_id(&self) -> &str {
        match self {
            Self::Steer { session_id, .. }
            | Self::Followup { session_id, .. }
            | Self::Interrupt { session_id, .. }
            | Self::Ack { session_id, .. }
            | Self::Item { session_id, .. }
            | Self::Request { session_id, .. }
            | Self::Response { session_id, .. } => session_id,
        }
    }

    fn validate(&self) -> Result<(), Error> {
        let id =
            |s: &str| !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control);
        let valid = match self {
            Self::Steer {
                turn_id,
                msg_id,
                text,
                ..
            } => id(turn_id) && id(msg_id) && !text.trim().is_empty() && !has_nul(text),
            Self::Followup { msg_id, text, .. } => {
                id(msg_id) && !text.trim().is_empty() && !has_nul(text)
            }
            Self::Interrupt {
                turn_id, reason, ..
            } => id(turn_id) && !has_nul(reason),
            Self::Ack { msg_id, reason, .. } => {
                id(msg_id) && !reason.as_deref().is_some_and(has_nul)
            }
            Self::Item {
                turn_id,
                seq,
                ts_ms,
                ..
            } => {
                id(turn_id)
                    && *seq > 0
                    && *seq <= crate::codec::MAX_SAFE
                    && *ts_ms <= crate::codec::MAX_SAFE
            }
            Self::Request { call_id, .. } => id(call_id),
            Self::Response {
                call_id,
                ok,
                result,
                error,
                ..
            } => {
                id(call_id)
                    && matches!(
                        (ok, result, error),
                        (true, Some(_), None) | (false, None, Some(_))
                    )
            }
        };
        crate::ensure_body(id(self.session_id()) && valid, "invalid runtime frame")
    }
}

/// Multiplexed JSON control frame carried over the terminal bridge WebSocket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeFrame {
    /// Node -> Gateway: current local terminal inventory.
    Inventory(TerminalInventoryPush),
    /// Gateway -> Node: capture styled/plain snapshot.
    SnapshotReq(BridgeSnapshotRequest),
    /// Node -> Gateway: captured snapshot or error.
    SnapshotResp(Box<BridgeSnapshotResponse>),
    /// Gateway -> Node: execute allowlisted action RPC.
    RpcReq(BridgeRpcRequest),
    /// Node -> Gateway: action RPC outcome or error.
    RpcResp(BridgeRpcResponse),
    /// Gateway -> Node: open attach channel.
    AttachOpen(BridgeAttachOpen),
    /// Node -> Gateway: attach open result.
    AttachReady(BridgeAttachReady),
    /// Gateway -> Node: consumer byte-credit grant.
    AttachCredit(BridgeAttachCredit),
    /// Either direction: end attach stream.
    AttachClose(BridgeAttachClose),
    /// Keepalive probe.
    Ping {
        /// Sender timestamp in milliseconds.
        ts_ms: u64,
    },
    /// Keepalive reply.
    Pong {
        /// Echoed `ts_ms`.
        ts_ms: u64,
    },
    /// Structured driver and MCP frames have their own discriminator.
    #[serde(untagged)]
    Runtime(RuntimeFrame),
}

impl BridgeFrame {
    /// Validate all fields, bounds, and safety invariants.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Inventory(v) => v.validate(),
            Self::Runtime(v) => v.validate(),
            Self::SnapshotReq(v) => v.validate(),
            Self::SnapshotResp(v) => v.validate(),
            Self::RpcReq(v) => v.validate(),
            Self::RpcResp(v) => v.validate(),
            Self::AttachOpen(v) => v.validate(),
            Self::AttachReady(v) => v.validate(),
            Self::AttachCredit(v) => v.validate(),
            Self::AttachClose(v) => v.validate(),
            Self::Ping { .. } | Self::Pong { .. } => Ok(()),
        }
    }
}

/// Strictly parse and validate one UTF-8 JSON [`BridgeFrame`].
pub fn parse_bridge_frame(bytes: &[u8]) -> Result<BridgeFrame, Error> {
    if bytes.is_empty() || bytes.len() > MAX_BRIDGE_WS_PAYLOAD {
        return Err(Error::Body("bridge frame exceeds size cap or is empty"));
    }
    let frame: BridgeFrame = json::parse(bytes)?;
    frame.validate()?;
    Ok(frame)
}

/// Validate and serialize one [`BridgeFrame`] within [`MAX_BRIDGE_WS_PAYLOAD`].
pub fn encode_bridge_frame(frame: &BridgeFrame) -> Result<Vec<u8>, Error> {
    frame.validate()?;
    let bytes = json::to_vec(frame);
    if bytes.len() > MAX_BRIDGE_WS_PAYLOAD {
        return Err(Error::Body("encoded bridge frame exceeds cap"));
    }
    Ok(bytes)
}

/// Decoded binary WebSocket bridge frame carrying one `herdr-core` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedBinaryFrame<'a> {
    /// Validated ASCII attach stream identifier.
    pub stream_id: &'a str,
    /// `herdr-core` wire frame type (`WIRE_DATA..=WIRE_RESIZE`).
    pub wire_type: u8,
    /// Raw payload bytes.
    pub payload: &'a [u8],
}

fn check_binary_parts(stream_id: &str, wire_type: u8, payload: &[u8]) -> Result<(), Error> {
    crate::ensure_body(
        is_safe_stream_id(stream_id) && wire_type <= WIRE_RESIZE,
        "invalid binary bridge header",
    )?;
    crate::ensure_body(
        !((wire_type == WIRE_CREDIT || wire_type == WIRE_RESIZE) && payload.len() != 4),
        "invalid binary bridge control length",
    )
}

/// Encode one binary bridge frame: `[ver=1][id_len][stream_id][wire_type][payload]`.
pub fn encode_binary_frame(
    stream_id: &str,
    wire_type: u8,
    payload: &[u8],
) -> Result<Vec<u8>, Error> {
    check_binary_parts(stream_id, wire_type, payload)?;
    let id_bytes = stream_id.as_bytes();
    let total = 3usize
        .saturating_add(id_bytes.len())
        .saturating_add(payload.len());
    crate::ensure_body(
        total <= MAX_BRIDGE_WS_PAYLOAD,
        "binary bridge frame exceeds cap",
    )?;
    let id_len = u8::try_from(id_bytes.len()).map_err(|_| Error::Body("stream_id too long"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&[BINARY_FRAME_VERSION, id_len]);
    out.extend_from_slice(id_bytes);
    out.push(wire_type);
    out.extend_from_slice(payload);
    Ok(out)
}

/// Validate and zero-copy decode one binary bridge WebSocket payload.
pub fn decode_binary_frame(bytes: &[u8]) -> Result<DecodedBinaryFrame<'_>, Error> {
    crate::ensure_body(
        (4..=MAX_BRIDGE_WS_PAYLOAD).contains(&bytes.len()),
        "binary bridge frame length out of bounds",
    )?;
    crate::ensure_body(
        bytes[0] == BINARY_FRAME_VERSION,
        "unsupported binary bridge version",
    )?;
    let id_len = usize::from(bytes[1]);
    crate::ensure_body(
        (1..=MAX_STREAM_ID_LEN).contains(&id_len) && bytes.len() >= 3 + id_len,
        "invalid binary bridge stream_id length",
    )?;
    let stream_id = std::str::from_utf8(&bytes[2..2 + id_len])
        .map_err(|_| Error::Body("non-utf8 binary bridge stream_id"))?;
    let (wire_type, payload) = (bytes[2 + id_len], &bytes[3 + id_len..]);
    check_binary_parts(stream_id, wire_type, payload)?;
    Ok(DecodedBinaryFrame {
        stream_id,
        wire_type,
        payload,
    })
}

/// Verify the primary gateway's signature on an HTTP `101 Switching Protocols` response.
pub fn verify_upgrade_response(
    primary: &PublicKey,
    request: RequestId<'_>,
    primary_key_header: &str,
    sig_header: &str,
    server_time_ms_header: &str,
) -> Result<u64, Error> {
    if primary_key_header != primary.key_id() {
        return Err(Error::Signature);
    }
    if server_time_ms_header.is_empty()
        || !server_time_ms_header.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Error::Body("invalid Spawn-Server-Time-Ms header"));
    }
    let server_time_ms = server_time_ms_header
        .parse::<u64>()
        .map_err(|_| Error::Body("invalid Spawn-Server-Time-Ms value"))?;
    primary.verify(
        &response_signing_input(101, request, server_time_ms, &[]),
        &decode_signature(sig_header)?,
    )?;
    Ok(server_time_ms)
}

#[cfg(test)]
mod audit115_tests {
    use super::*;

    fn osc() -> BridgeOscStatus {
        BridgeOscStatus {
            state: "working".to_string(),
            kind: Some("approval".to_string()),
            progress: Some(50),
            app: "claude".to_string(),
            title: "Title".to_string(),
            msg: "Message".to_string(),
        }
    }

    fn summary() -> NodeTerminalSummary {
        NodeTerminalSummary {
            structured_driver: false,
            driver_kind: Some("pty".to_string()),
            local: "t1".to_string(),
            name: Some("agent".to_string()),
            origin: TerminalOrigin::External {},
            state: TerminalLiveState::Live { pid: Some(7) },
            cwd: "/tmp/ws".to_string(),
            title: "Title".to_string(),
            argv: vec!["claude".to_string()],
            labels: BTreeMap::from([("spawn.carrier".to_string(), "t3_code".to_string())]),
            cols: 80,
            rows: 24,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::Idle,
            agent_phase: None,
            current_activity: Some("idle".to_string()),
            screen_preview: Some(vec!["ok".to_string()]),
            session: None,
            telemetry: None,
            turn: 0,
            keep: false,
        }
    }

    fn snapshot() -> RemoteRawSnapshot {
        RemoteRawSnapshot {
            local: "t1".to_string(),
            origin: TerminalOrigin::External {},
            state: TerminalLiveState::Live { pid: Some(7) },
            cols: 80,
            rows: 24,
            title: None,
            raw_vt: None,
            raw_text: None,
            how: Some("screen".to_string()),
            complete: true,
            why: None,
            osc_status: None,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::Idle,
            agent_phase: None,
            turn: 0,
            t3_json: None,
        }
    }

    #[test]
    fn remote_raw_snapshot_accepts_optional_agent_phase() {
        let with_phase = br#"{"kind":"snapshot_resp","id":"snap_1","snapshot":{"local":"t13","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"complete":true,"agent":"claude","agent_status":"idle","agent_phase":"idle","turn":2}}"#;
        let frame = parse_bridge_frame(with_phase).expect("snapshot_resp with agent_phase");
        match frame {
            BridgeFrame::SnapshotResp(resp) => {
                let snap = resp.snapshot.expect("snapshot");
                assert_eq!(snap.agent_phase, Some(AgentPhase::Idle {}));
                assert!(
                    serde_json::to_string(&snap)
                        .unwrap()
                        .contains(r#""agent_phase":"idle""#)
                );
            }
            other => panic!("unexpected frame: {other:?}"),
        }

        let without_phase = br#"{"kind":"snapshot_resp","id":"snap_2","snapshot":{"local":"t13","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"complete":true,"agent_status":"unknown","turn":0}}"#;
        let legacy = parse_bridge_frame(without_phase).expect("legacy snapshot_resp");
        match legacy {
            BridgeFrame::SnapshotResp(resp) => {
                let snap = resp.snapshot.expect("snapshot");
                assert_eq!(snap.agent_phase, None);
                assert!(
                    !serde_json::to_string(&snap)
                        .unwrap()
                        .contains("agent_phase")
                );
            }
            other => panic!("unexpected frame: {other:?}"),
        }

        let bogus_phase = br#"{"kind":"snapshot_resp","id":"snap_3","snapshot":{"local":"t13","origin":{"kind":"external"},"state":{"state":"live","pid":7},"cols":80,"rows":24,"complete":true,"agent_status":"idle","agent_phase":"bogus","turn":0}}"#;
        assert!(parse_bridge_frame(bogus_phase).is_err());
    }

    #[test]
    fn telemetry_display_fields_reject_terminal_controls() {
        assert!(osc().validate().is_ok());
        assert!(summary().validate().is_ok());
        assert!(snapshot().validate().is_ok());
        for bad in [
            "\x1b]8;;https://evil\x07click",
            "esc\u{1b}[31m",
            "c1\u{9b}31m",
            "del\u{7f}",
            "nul\0x",
            "tab\tx",
        ] {
            let mut o = osc();
            o.state = bad.to_string();
            assert!(o.validate().is_err());
            o = osc();
            o.kind = Some(bad.to_string());
            assert!(o.validate().is_err());
            o = osc();
            o.app = bad.to_string();
            assert!(o.validate().is_err());
            o = osc();
            o.msg = bad.to_string();
            assert!(o.validate().is_err());

            let mut s = summary();
            s.name = Some(bad.to_string());
            assert!(s.validate().is_err());
            s = summary();
            s.driver_kind = Some(bad.to_string());
            assert!(s.validate().is_err());
            s = summary();
            s.cwd = bad.to_string();
            assert!(s.validate().is_err());
            s = summary();
            s.agent = Some(bad.to_string());
            assert!(s.validate().is_err());
            s = summary();
            s.argv.push(bad.to_string());
            assert!(s.validate().is_err());
            s = summary();
            s.labels.insert("k".to_string(), bad.to_string());
            assert!(s.validate().is_err());
            s = summary();
            s.labels.insert(bad.to_string(), "v".to_string());
            assert!(s.validate().is_err());

            let mut r = snapshot();
            r.how = Some(bad.to_string());
            assert!(r.validate().is_err());
            r = snapshot();
            r.why = Some(bad.to_string());
            assert!(r.validate().is_err());
            r = snapshot();
            r.agent = Some(bad.to_string());
            assert!(r.validate().is_err());
        }
    }
}
