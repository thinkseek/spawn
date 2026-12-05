//! Wire contract for the persistent node-to-gateway terminal bridge
//! (`GET /node/v1/terminal-bridge` and loopback `/internal/v1/terminals*`).
//!
//! All control frames are strict JSON without duplicate keys, floats, or NUL
//! bytes so [`crate::json::parse`] validates every frame on both sides. Live
//! `herdr-core` attach output and flow-control frames ride on compact binary
//! WebSocket frames (`[ver=1][id_len][stream_id][wire_type][payload]`) without
//! base64 overhead or UTF-8 truncation of partial ANSI escape sequences.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use spawn_core::agent_events::{SessionAttachment, TerminalTelemetrySummary};
use spawn_core::port::AgentStatus;
use spawn_core::tui::{
    AgentCarrier, AgentControlMode, DiscoveredTerminal, TerminalLiveState, TerminalOrigin,
    default_agent_carrier, default_agent_control_mode, validate_carrier_control_pair,
};

use crate::keys::decode_signature;
use crate::response::{RequestId, response_signing_input};
use crate::{Error, PublicKey, json};

/// WebSocket subprotocol negotiated on `GET /node/v1/terminal-bridge`.
pub const BRIDGE_WS_SUBPROTOCOL: &str = "spawn-node-bridge.v1";

/// Response header carrying the gateway Unix millisecond timestamp signed on
/// HTTP `101 Switching Protocols` upgrades (where no JSON response body exists).
pub const HEADER_SERVER_TIME_MS: &str = "Spawn-Server-Time-Ms";

/// Loopback upgrade subprotocol negotiated on `/internal/v1/terminals/<node>/<local>/attach`.
pub const ADMIN_RELAY_SUBPROTOCOL: &str = "spawn-herdr-relay.v1";

/// Validity window in seconds for a cached terminal inventory pushed by a node.
pub const INVENTORY_TTL_SECS: u64 = 15;

/// Maximum number of terminals permitted in one inventory push frame.
pub const MAX_TERMINALS_PER_PUSH: usize = 256;

/// Maximum decoded WebSocket frame payload accepted on the bridge (256 KiB).
pub const MAX_BRIDGE_WS_PAYLOAD: usize = 256 * 1024;

/// Maximum length in ASCII bytes for an attach stream identifier.
pub const MAX_STREAM_ID_LEN: usize = 64;

/// Maximum captured styled VT payload carried inside a single [`RemoteRawSnapshot`].
pub const MAX_SNAPSHOT_VT_BYTES: usize = 192 * 1024;

/// Binary WebSocket bridge frame format version.
pub const BINARY_FRAME_VERSION: u8 = 1;

/// `herdr-core` wire frame type for raw PTY output bytes.
pub const WIRE_DATA: u8 = 0;

/// `herdr-core` wire frame type for consumer byte-credit grants (`u32` LE).
pub const WIRE_CREDIT: u8 = 1;

/// `herdr-core` wire frame type for orderly channel close.
pub const WIRE_CLOSE: u8 = 2;

/// `herdr-core` wire frame type for passive PTY resize notifications (`cols: u16le, rows: u16le`).
pub const WIRE_RESIZE: u8 = 3;

/// Wire frame type for interactive stdin bytes forwarded ONLY to ephemeral `ttyd` streams.
pub const WIRE_INPUT: u8 = 4;

/// Returns `true` when `value` is a safe ASCII identifier matching
/// `^[A-Za-z0-9][A-Za-z0-9._-]*$` with no `".."` path traversal and length at
/// most `max_len`.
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

/// Validates a node-local terminal address (no `/`, `\`, `..`, NUL, or control bytes).
pub fn is_safe_local_terminal(value: &str) -> bool {
    is_safe_ident(value, 128)
}

/// Validates a canonical node name before `<node>/<local>` composition.
pub fn is_safe_node_name(value: &str) -> bool {
    is_safe_ident(value, 128)
}

/// Validates a bridge attach stream identifier.
pub fn is_safe_stream_id(value: &str) -> bool {
    is_safe_ident(value, MAX_STREAM_ID_LEN)
}

/// Returns `true` if `value` contains an ASCII NUL byte.
pub fn has_nul(value: &str) -> bool {
    value.as_bytes().contains(&0)
}

/// Caller visibility enforced before touching external terminals on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeScope {
    /// Only terminals bearing Spawn ownership labels may be observed or inspected.
    SpawnManagedOnly,
    /// Both Spawn-managed and external user terminals may be observed or inspected.
    All,
}

/// Float-free wire mirror of `herdr-core` OSC 7501 status metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeOscStatus {
    /// Reported agent activity state word (`idle`, `working`, `blocked`, ...).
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
    /// Rejects embedded NUL bytes and out-of-range progress percentages.
    pub fn validate(&self) -> Result<(), Error> {
        if has_nul(&self.state)
            || self.kind.as_deref().is_some_and(has_nul)
            || has_nul(&self.app)
            || has_nul(&self.title)
            || has_nul(&self.msg)
            || self.progress.is_some_and(|pct| pct > 100)
        {
            return Err(Error::Body("invalid osc_status field"));
        }
        Ok(())
    }

    /// Converts this bridge status into the raw JSON shape accepted by
    /// `herdr-witness` `OscStatus::from_json`.
    pub fn to_json_value(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("state".to_string(), serde_json::json!(self.state));
        if let Some(kind) = &self.kind {
            map.insert("kind".to_string(), serde_json::json!(kind));
        }
        if let Some(progress) = self.progress {
            map.insert("progress".to_string(), serde_json::json!(progress));
        }
        if !self.app.is_empty() {
            map.insert("app".to_string(), serde_json::json!(self.app));
        }
        if !self.title.is_empty() {
            map.insert("title".to_string(), serde_json::json!(self.title));
        }
        if !self.msg.is_empty() {
            map.insert("msg".to_string(), serde_json::json!(self.msg));
        }
        serde_json::Value::Object(map)
    }
}

/// Summary of one `herdr-core` terminal hosted on a remote node.
///
/// The node pushes unprefixed `local` terminal names; the gateway and control
/// plane authoritatively stamp canonical `<node_name>/<local>` addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTerminalSummary {
    /// Node-local Herdr terminal address (`t1`, `spawn-dev-1`, ...).
    pub local: String,
    /// Optional human-assigned Herdr terminal name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Spawn-managed vs external terminal origin derived from labels.
    pub origin: TerminalOrigin,
    /// Underlying execution or observation carrier hosting this agent.
    #[serde(default = "default_agent_carrier")]
    pub carrier: AgentCarrier,
    /// Explicit control capabilities exposed for this agent.
    #[serde(default = "default_agent_control_mode")]
    pub control_mode: AgentControlMode,
    /// Current live vs exited execution state.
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
    /// Arbitrary metadata labels carried by the terminal.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Terminal width in columns.
    pub cols: u16,
    /// Terminal height in rows.
    pub rows: u16,
    /// Detected agent runtime name (`claude`, `codex`, `agy`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Observed coarse agent activity status.
    pub agent_status: AgentStatus,
    /// Discovered native session attachment when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionAttachment>,
    /// Host-observed process tree, memory, and session discovery telemetry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TerminalTelemetrySummary>,
    /// Monotonic turn counter tracked by `herdr-core`.
    #[serde(default)]
    pub turn: u64,
    /// Whether `keep` keeps the shell open after exit.
    #[serde(default)]
    pub keep: bool,
}

fn is_valid_opt_bounded(value: Option<&str>, max_len: usize) -> bool {
    value.is_none_or(|v| !v.is_empty() && v.len() <= max_len && !has_nul(v))
}

fn is_valid_http_link(link: &str) -> bool {
    (link.starts_with("http://") || link.starts_with("https://"))
        && link.len() <= 512
        && !link.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn validate_carrier_and_mode(
    carrier: &AgentCarrier,
    control_mode: &AgentControlMode,
) -> Result<(), Error> {
    let valid_carrier = match carrier {
        AgentCarrier::HerdrTerminal {} => true,
        AgentCarrier::TmuxPane {
            socket,
            pane_id,
            target,
        } => {
            !pane_id.is_empty()
                && pane_id.len() <= 64
                && !has_nul(pane_id)
                && is_valid_opt_bounded(socket.as_deref(), 256)
                && is_valid_opt_bounded(target.as_deref(), 256)
        }
        AgentCarrier::T3Thread { thread_id, link } => {
            !thread_id.is_empty()
                && thread_id.len() <= 128
                && !has_nul(thread_id)
                && link.as_deref().is_none_or(is_valid_http_link)
        }
        AgentCarrier::BareProcess {
            start_id,
            entrypoint,
        } => {
            is_valid_opt_bounded(start_id.as_deref(), 128)
                && is_valid_opt_bounded(entrypoint.as_deref(), 64)
        }
        AgentCarrier::ContainerProcess { runtime, container } => {
            !runtime.is_empty()
                && runtime.len() <= 64
                && !has_nul(runtime)
                && !container.is_empty()
                && container.len() <= 256
                && !has_nul(container)
        }
    };
    if !valid_carrier {
        return Err(Error::Body("invalid terminal carrier field"));
    }
    let valid_mode = match control_mode {
        AgentControlMode::FullPty {} => true,
        AgentControlMode::ObserveOnly { reason } => is_valid_opt_bounded(reason.as_deref(), 256),
        AgentControlMode::ObserveWithTtyd { target_kind } => {
            !target_kind.is_empty() && target_kind.len() <= 64 && !has_nul(target_kind)
        }
    };
    if !valid_mode {
        return Err(Error::Body("invalid terminal control_mode field"));
    }
    validate_carrier_control_pair(carrier, control_mode)
        .map_err(|_| Error::Body("incompatible carrier and control_mode"))
}

impl NodeTerminalSummary {
    /// Validates structural bounds and safe naming before indexing into cache.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_local_terminal(&self.local)
            || self.name.as_deref().is_some_and(has_nul)
            || has_nul(&self.cwd)
            || has_nul(&self.title)
            || self.argv.iter().any(|arg| has_nul(arg))
            || self.labels.iter().any(|(k, v)| has_nul(k) || has_nul(v))
            || self.agent.as_deref().is_some_and(has_nul)
        {
            return Err(Error::Body("invalid terminal summary field"));
        }
        validate_carrier_and_mode(&self.carrier, &self.control_mode)?;
        Ok(())
    }

    /// Stamps the gateway-verified `node_name` onto this summary to produce a
    /// canonical [`DiscoveredTerminal`].
    pub fn to_discovered(&self, node_name: &str) -> DiscoveredTerminal {
        DiscoveredTerminal {
            address: format!("{node_name}/{}", self.local),
            machine: Some(node_name.to_string()),
            name: self.name.clone(),
            origin: self.origin.clone(),
            carrier: self.carrier.clone(),
            control_mode: self.control_mode.clone(),
            state: self.state.clone(),
            cwd: self.cwd.clone(),
            title: self.title.clone(),
            argv: self.argv.clone(),
            labels: self.labels.clone(),
            cols: self.cols,
            rows: self.rows,
            agent: self.agent.clone(),
            agent_status: self.agent_status,
            session: self.session.clone(),
            telemetry: self.telemetry.clone(),
            turn: self.turn,
            keep: self.keep,
        }
    }
}

/// Periodic or event-driven inventory snapshot pushed from a connected node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalInventoryPush {
    /// Per-connection monotonically increasing inventory sequence number.
    pub seq: u64,
    /// Full set of active/retained terminals currently hosted by the node.
    pub terminals: Vec<NodeTerminalSummary>,
}

impl TerminalInventoryPush {
    /// Enforces collection cap and per-terminal name/NUL invariants.
    pub fn validate(&self) -> Result<(), Error> {
        if self.terminals.len() > MAX_TERMINALS_PER_PUSH {
            return Err(Error::Body("terminal inventory exceeds cap"));
        }
        for terminal in &self.terminals {
            terminal.validate()?;
        }
        Ok(())
    }
}

/// Control-plane request to inspect a single node-local terminal screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeSnapshotRequest {
    /// Correlation identifier unique among concurrent in-flight requests.
    pub id: String,
    /// Safe node-local terminal name.
    pub local: String,
    /// Caller scope checked on the node before reading screen contents.
    pub scope: BridgeScope,
}

impl BridgeSnapshotRequest {
    /// Validates identifiers and terminal name.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.id) || !is_safe_local_terminal(&self.local) {
            return Err(Error::Body("invalid snapshot request identifier"));
        }
        Ok(())
    }
}

const fn default_agent_status() -> AgentStatus {
    AgentStatus::Unknown
}

/// Raw snapshot material captured on the node and converted by `spawn-serve`
/// into an authenticated [`spawn_core::tui::TuiSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRawSnapshot {
    /// Safe node-local terminal name.
    pub local: String,
    /// Terminal ownership classification from `herdr-core` labels.
    pub origin: TerminalOrigin,
    /// Live vs exited state from `terminal.get`.
    pub state: TerminalLiveState,
    /// Terminal width in columns.
    pub cols: u16,
    /// Terminal height in rows.
    pub rows: u16,
    /// Optional window / OSC title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Framed `first_paint` styled VT bytes when the terminal is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_vt: Option<String>,
    /// Plain text captured from `terminal.read` when styled VT is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_text: Option<String>,
    /// Source mode reported by `terminal.read` (`visible`, `scrollback`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
    /// Whether `terminal.read` included the complete requested range.
    #[serde(default)]
    pub complete: bool,
    /// Optional truncation reason from `terminal.read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Structured OSC 7501 status emitted by the foreground agent, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub osc_status: Option<BridgeOscStatus>,
    /// Node-detected agent engine name (including host `/proc` detection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Fallback observed coarse agent status.
    #[serde(default = "default_agent_status")]
    pub agent_status: AgentStatus,
    /// Monotonic turn counter tracked by `herdr-core`.
    #[serde(default)]
    pub turn: u64,
}

impl RemoteRawSnapshot {
    /// Validates payload sizes, identifier safety, and optional NUL absence.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_local_terminal(&self.local)
            || self.title.as_deref().is_some_and(has_nul)
            || self
                .raw_vt
                .as_ref()
                .is_some_and(|vt| vt.len() > MAX_SNAPSHOT_VT_BYTES)
            || self
                .raw_text
                .as_ref()
                .is_some_and(|txt| txt.len() > MAX_SNAPSHOT_VT_BYTES)
            || self.how.as_deref().is_some_and(has_nul)
            || self.why.as_deref().is_some_and(has_nul)
            || self.agent.as_deref().is_some_and(has_nul)
        {
            return Err(Error::Body("invalid remote snapshot field"));
        }
        if let Some(osc) = &self.osc_status {
            osc.validate()?;
        }
        Ok(())
    }
}

/// Typed, allowlisted `herdr-core` action RPCs permitted across the bridge.
///
/// No free-form method strings or floating-point parameters cross the wire:
/// the node translates millisecond durations to `herdr-core` RPC parameters
/// locally.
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
        /// Conditional delivery precondition (`idle`, ...).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        only_if: Option<String>,
        /// Optional settle wait timeout in milliseconds (`wait: true`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_timeout_ms: Option<u64>,
    },
    /// Deliver validated VT key chords in a single `terminal.keys` RPC.
    #[serde(rename = "terminal.keys")]
    Keys {
        /// Herdr key chord specs (`ctrl+c`, `Enter`, ...).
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
        /// Previously observed turn counter enabling a fast-path check via `terminal.get`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_turn: Option<u64>,
        /// Optional substring matcher passed to `terminal.wait`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_contains: Option<String>,
        /// Maximum wait duration in milliseconds.
        timeout_ms: u64,
    },
}

impl BridgeRpcCommand {
    /// Returns the exact `herdr-core` JSON-RPC method name for this command.
    pub const fn method_name(&self) -> &'static str {
        match self {
            Self::Send { .. } => "terminal.send",
            Self::Keys { .. } => "terminal.keys",
            Self::Interrupt { .. } => "terminal.interrupt",
            Self::Wait { .. } => "terminal.wait",
        }
    }

    /// Validates command bounds and NUL safety.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Send { text, only_if, .. } => {
                if text.len() > 64 * 1024
                    || has_nul(text)
                    || only_if.as_deref().is_some_and(has_nul)
                {
                    return Err(Error::Body("invalid terminal.send command"));
                }
            }
            Self::Keys { keys } => {
                if keys.is_empty()
                    || keys.len() > 64
                    || keys.iter().any(|k| k.is_empty() || has_nul(k))
                {
                    return Err(Error::Body("invalid terminal.keys command"));
                }
            }
            Self::Interrupt { .. } => {}
            Self::Wait {
                output_contains, ..
            } => {
                if output_contains.as_deref().is_some_and(has_nul) {
                    return Err(Error::Body("invalid terminal.wait command"));
                }
            }
        }
        Ok(())
    }
}

/// Control-plane request to execute one allowlisted `herdr-core` action RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeRpcRequest {
    /// Correlation identifier unique among concurrent in-flight requests.
    pub id: String,
    /// Safe node-local terminal name.
    pub local: String,
    /// Caller visibility enforced before executing the RPC.
    pub scope: BridgeScope,
    /// Typed allowlisted action command.
    pub command: BridgeRpcCommand,
}

impl BridgeRpcRequest {
    /// Validates request identifiers and nested command fields.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.id) || !is_safe_local_terminal(&self.local) {
            return Err(Error::Body("invalid rpc request identifier"));
        }
        self.command.validate()
    }
}

/// Request body accepted on the gateway's loopback `POST /internal/v1/terminals/<node>/<local>/rpc`
/// endpoint and decoded cleanly by both `spawn-node-gateway` and `spawn-cli`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminRpcBody {
    /// Caller visibility enforced before executing the command.
    pub scope: BridgeScope,
    /// Typed allowlisted `herdr-core` action command.
    pub command: BridgeRpcCommand,
}

impl AdminRpcBody {
    /// Validates the nested action command under float-free node protocol rules.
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
        /// Current OSC 7501 status word if reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Terminal turn counter after send.
        #[serde(default)]
        turn: u64,
        /// Whether `terminal.send` reported starting a turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started: Option<bool>,
    },
    /// Outcome of `terminal.keys`.
    #[serde(rename = "terminal.keys")]
    Keys {
        /// Current OSC 7501 status word if reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Terminal turn counter after keys delivery.
        #[serde(default)]
        turn: u64,
    },
    /// Outcome of `terminal.interrupt`.
    #[serde(rename = "terminal.interrupt")]
    Interrupt {
        /// Raw Herdr outcome string (`stopped`, `exited`, `still_working`, ...).
        outcome: String,
        /// Key specification actually sent by Herdr, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Outcome of `terminal.wait`.
    #[serde(rename = "terminal.wait")]
    Wait {
        /// Resolved terminal address returned by `herdr-core`.
        terminal: String,
        /// Whether the foreground process exited while waiting.
        ended: bool,
        /// Raw Herdr wait reason (`exit`, `status`, `output`, `timeout`, ...).
        reason: String,
        /// Numeric exit status when the process exited normally.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// Signal number when killed by a signal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        /// Prior state name when waiting on a status transition.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// Current OSC 7501 status word if reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Terminal turn counter at wait completion.
        #[serde(default)]
        turn: u64,
    },
}

impl BridgeRpcResult {
    /// Rejects NUL bytes across optional string fields.
    pub fn validate(&self) -> Result<(), Error> {
        let bad = match self {
            Self::Send { status, .. } | Self::Keys { status, .. } => {
                status.as_deref().is_some_and(has_nul)
            }
            Self::Interrupt { outcome, key } => {
                has_nul(outcome) || key.as_deref().is_some_and(has_nul)
            }
            Self::Wait {
                terminal,
                reason,
                from,
                status,
                ..
            } => {
                has_nul(terminal)
                    || has_nul(reason)
                    || from.as_deref().is_some_and(has_nul)
                    || status.as_deref().is_some_and(has_nul)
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
    /// Suggested HTTP status code (`403`, `404`, `409`, `422`, `503`, `504`).
    pub status: u16,
    /// Stable machine error kind (`forbidden_external`, `not_found`, ...).
    pub kind: String,
    /// Bounded human diagnostic string without secrets.
    pub message: String,
}

impl BridgeRpcError {
    /// Validates HTTP status range and NUL-free error fields.
    pub fn validate(&self) -> Result<(), Error> {
        if !(400..=599).contains(&self.status)
            || self.kind.is_empty()
            || has_nul(&self.kind)
            || has_nul(&self.message)
        {
            return Err(Error::Body("invalid bridge error payload"));
        }
        Ok(())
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
    /// Failure details when capture failed or was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeRpcError>,
}

impl BridgeSnapshotResponse {
    /// Ensures exactly one of `snapshot` or `error` is present and valid.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.id) {
            return Err(Error::Body("invalid snapshot response id"));
        }
        match (&self.snapshot, &self.error) {
            (Some(snap), None) => snap.validate(),
            (None, Some(err)) => err.validate(),
            _ => Err(Error::Body(
                "snapshot response must carry snapshot or error",
            )),
        }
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
    /// Failure details when RPC execution failed or was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeRpcError>,
}

impl BridgeRpcResponse {
    /// Ensures exactly one of `result` or `error` is present and valid.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.id) {
            return Err(Error::Body("invalid rpc response id"));
        }
        match (&self.result, &self.error) {
            (Some(res), None) => res.validate(),
            (None, Some(err)) => err.validate(),
            _ => Err(Error::Body("rpc response must carry result or error")),
        }
    }
}

/// Control-plane request to open a passive `observe: true` attach stream
/// (or an explicit ephemeral interactive `ttyd` stream when `interactive` is true).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachOpen {
    /// Unique stream identifier binding subsequent binary frames and flow control.
    pub stream_id: String,
    /// Safe node-local terminal name.
    pub local: String,
    /// Caller visibility enforced before attaching.
    pub scope: BridgeScope,
    /// Observer hint column width (never alters remote PTY size under `observe: true`).
    pub cols: u16,
    /// Observer hint row height (never alters remote PTY size under `observe: true`).
    pub rows: u16,
    /// Explicit ephemeral interactive `ttyd` stream flag (`false` = strictly passive observe).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
}

impl BridgeAttachOpen {
    /// Validates identifiers and terminal name.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.stream_id) || !is_safe_local_terminal(&self.local) {
            return Err(Error::Body("invalid attach_open identifier"));
        }
        Ok(())
    }
}

/// Node acknowledgment once `herdr-core` `terminal.attach(observe: true)` succeeds or fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachReady {
    /// Matching stream identifier.
    pub stream_id: String,
    /// Whether `herdr-core` will emit `WIRE_RESIZE` frames on this channel.
    #[serde(default)]
    pub resize_notifications: bool,
    /// Present when opening the attach stream failed or was refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BridgeRpcError>,
}

impl BridgeAttachReady {
    /// Validates identifier and optional error fields.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.stream_id) {
            return Err(Error::Body("invalid attach_ready stream_id"));
        }
        if let Some(err) = &self.error {
            err.validate()?;
        }
        Ok(())
    }
}

/// Backpressure byte-credit notification forwarded from `spawn-serve` to `herdr-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachCredit {
    /// Matching stream identifier.
    pub stream_id: String,
    /// Number of observed bytes acked by the browser consumer.
    pub bytes: u32,
}

impl BridgeAttachCredit {
    /// Ensures valid stream id and non-zero credit grant.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.stream_id) || self.bytes == 0 {
            return Err(Error::Body("invalid attach_credit frame"));
        }
        Ok(())
    }
}

/// Orderly or abortive close signal for an active attach stream in either direction.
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
    /// Validates stream identifier and bounded NUL-free reason string.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.stream_id) || has_nul(&self.reason) || self.reason.len() > 256 {
            return Err(Error::Body("invalid attach_close frame"));
        }
        Ok(())
    }
}

/// Multiplexed JSON control frame carried inside WebSocket text messages on
/// `GET /node/v1/terminal-bridge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BridgeFrame {
    /// Node -> Gateway: current local terminal inventory.
    Inventory(TerminalInventoryPush),
    /// Gateway -> Node: capture styled/plain snapshot for one terminal.
    SnapshotReq(BridgeSnapshotRequest),
    /// Node -> Gateway: captured snapshot or structured refusal/error.
    SnapshotResp(Box<BridgeSnapshotResponse>),
    /// Gateway -> Node: execute allowlisted `herdr-core` action RPC.
    RpcReq(BridgeRpcRequest),
    /// Node -> Gateway: action RPC outcome or structured error.
    RpcResp(BridgeRpcResponse),
    /// Gateway -> Node: open passive `terminal.attach(observe: true)` channel.
    AttachOpen(BridgeAttachOpen),
    /// Node -> Gateway: attach open result (`resize_notifications` or refusal).
    AttachReady(BridgeAttachReady),
    /// Gateway -> Node: browser acked `bytes` of stream output (`WIRE_CREDIT`).
    AttachCredit(BridgeAttachCredit),
    /// Either direction: end attach stream (`WIRE_CLOSE`).
    AttachClose(BridgeAttachClose),
    /// Either direction: application-level keepalive probe.
    Ping {
        /// Sender monotonic/epoch timestamp in milliseconds.
        ts_ms: u64,
    },
    /// Either direction: application-level keepalive reply.
    Pong {
        /// Echoed `ts_ms` from [`BridgeFrame::Ping`].
        ts_ms: u64,
    },
}

impl BridgeFrame {
    /// Validates all fields, bounds, and safety invariants of this frame.
    pub fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Inventory(push) => push.validate(),
            Self::SnapshotReq(req) => req.validate(),
            Self::SnapshotResp(resp) => resp.validate(),
            Self::RpcReq(req) => req.validate(),
            Self::RpcResp(resp) => resp.validate(),
            Self::AttachOpen(open) => open.validate(),
            Self::AttachReady(ready) => ready.validate(),
            Self::AttachCredit(credit) => credit.validate(),
            Self::AttachClose(close) => close.validate(),
            Self::Ping { .. } | Self::Pong { .. } => Ok(()),
        }
    }
}

/// Strictly parses and validates one UTF-8 JSON [`BridgeFrame`] under the
/// node-protocol JSON rules (no duplicate keys, no floats, no NUL bytes) and
/// the bridge payload size cap.
pub fn parse_bridge_frame(bytes: &[u8]) -> Result<BridgeFrame, Error> {
    if bytes.is_empty() || bytes.len() > MAX_BRIDGE_WS_PAYLOAD {
        return Err(Error::Body("bridge frame exceeds size cap or is empty"));
    }
    let frame: BridgeFrame = json::parse(bytes)?;
    frame.validate()?;
    Ok(frame)
}

/// Serializes and validates one [`BridgeFrame`], rejecting frames exceeding
/// [`MAX_BRIDGE_WS_PAYLOAD`].
pub fn encode_bridge_frame(frame: &BridgeFrame) -> Result<Vec<u8>, Error> {
    frame.validate()?;
    let bytes = json::to_vec(frame);
    if bytes.len() > MAX_BRIDGE_WS_PAYLOAD {
        return Err(Error::Body("encoded bridge frame exceeds cap"));
    }
    Ok(bytes)
}

/// Decoded binary WebSocket bridge frame carrying one `herdr-core` channel
/// payload (`WIRE_DATA`, `WIRE_CREDIT`, `WIRE_CLOSE`, `WIRE_RESIZE`, or `WIRE_INPUT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedBinaryFrame<'a> {
    /// Validated ASCII attach stream identifier.
    pub stream_id: &'a str,
    /// Wire frame type (`WIRE_DATA..=WIRE_INPUT`).
    pub wire_type: u8,
    /// Raw payload bytes belonging to that wire frame.
    pub payload: &'a [u8],
}

/// Encodes one stream data/control frame into a WebSocket binary payload:
/// `[version=1][stream_id_len][stream_id ASCII][wire_type][payload]`.
pub fn encode_binary_frame(
    stream_id: &str,
    wire_type: u8,
    payload: &[u8],
) -> Result<Vec<u8>, Error> {
    if !is_safe_stream_id(stream_id) || wire_type > WIRE_INPUT {
        return Err(Error::Body("invalid binary bridge header"));
    }
    if (wire_type == WIRE_CREDIT || wire_type == WIRE_RESIZE) && payload.len() != 4 {
        return Err(Error::Body("invalid binary bridge control length"));
    }
    if wire_type == WIRE_INPUT && payload.is_empty() {
        return Err(Error::Body("empty binary input payload"));
    }
    let id_bytes = stream_id.as_bytes();
    let total = 3usize
        .saturating_add(id_bytes.len())
        .saturating_add(payload.len());
    if total > MAX_BRIDGE_WS_PAYLOAD {
        return Err(Error::Body("binary bridge frame exceeds cap"));
    }
    let id_len = u8::try_from(id_bytes.len()).map_err(|_| Error::Body("stream_id too long"))?;
    let mut out = Vec::with_capacity(total);
    out.push(BINARY_FRAME_VERSION);
    out.push(id_len);
    out.extend_from_slice(id_bytes);
    out.push(wire_type);
    out.extend_from_slice(payload);
    Ok(out)
}

/// Validates and zero-copy decodes one binary bridge WebSocket payload.
pub fn decode_binary_frame(bytes: &[u8]) -> Result<DecodedBinaryFrame<'_>, Error> {
    if bytes.len() < 4 || bytes.len() > MAX_BRIDGE_WS_PAYLOAD {
        return Err(Error::Body("binary bridge frame length out of bounds"));
    }
    if bytes[0] != BINARY_FRAME_VERSION {
        return Err(Error::Body("unsupported binary bridge version"));
    }
    let id_len = usize::from(bytes[1]);
    if id_len == 0 || id_len > MAX_STREAM_ID_LEN || bytes.len() < 3 + id_len {
        return Err(Error::Body("invalid binary bridge stream_id length"));
    }
    let stream_id = std::str::from_utf8(&bytes[2..2 + id_len])
        .map_err(|_| Error::Body("non-utf8 binary bridge stream_id"))?;
    if !is_safe_stream_id(stream_id) {
        return Err(Error::Body("unsafe binary bridge stream_id"));
    }
    let wire_type = bytes[2 + id_len];
    if wire_type > WIRE_INPUT {
        return Err(Error::Body("unknown binary bridge wire_type"));
    }
    let payload = &bytes[3 + id_len..];
    if (wire_type == WIRE_CREDIT || wire_type == WIRE_RESIZE) && payload.len() != 4 {
        return Err(Error::Body("invalid binary bridge control payload length"));
    }
    if wire_type == WIRE_INPUT && payload.is_empty() {
        return Err(Error::Body("empty binary bridge input payload"));
    }
    Ok(DecodedBinaryFrame {
        stream_id,
        wire_type,
        payload,
    })
}

/// Verifies the primary gateway's signature on an HTTP `101 Switching Protocols`
/// response to `GET /node/v1/terminal-bridge` over an empty response body and
/// returns the authenticated gateway timestamp from [`HEADER_SERVER_TIME_MS`].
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
        || !server_time_ms_header
            .bytes()
            .all(|byte| byte.is_ascii_digit())
    {
        return Err(Error::Body("invalid Spawn-Server-Time-Ms header"));
    }
    let server_time_ms = server_time_ms_header
        .parse::<u64>()
        .map_err(|_| Error::Body("invalid Spawn-Server-Time-Ms value"))?;
    let sig = decode_signature(sig_header)?;
    primary.verify(
        &response_signing_input(101, request, server_time_ms, &[]),
        &sig,
    )?;
    Ok(server_time_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_summary(local: &str, spawn_managed: bool) -> NodeTerminalSummary {
        let mut labels = BTreeMap::new();
        let origin = if spawn_managed {
            labels.insert("spawn_owner".to_string(), "supervisor".to_string());
            labels.insert("spawn_terminal".to_string(), local.to_string());
            TerminalOrigin::SpawnManaged {
                owner_session: "supervisor".to_string(),
                terminal_name: local.to_string(),
                workspace: Some("/Users/flora/ws".to_string()),
            }
        } else {
            TerminalOrigin::External
        };
        NodeTerminalSummary {
            local: local.to_string(),
            name: Some(local.to_string()),
            origin,
            carrier: AgentCarrier::HerdrTerminal {},
            control_mode: AgentControlMode::FullPty {},
            state: TerminalLiveState::Live { pid: Some(4242) },
            cwd: "/Users/flora/ws".to_string(),
            title: "Claude Code".to_string(),
            argv: vec!["claude".to_string()],
            labels,
            cols: 120,
            rows: 40,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::Idle,
            session: None,
            telemetry: None,
            turn: 7,
            keep: true,
        }
    }

    #[test]
    fn golden_bridge_frames_roundtrip_strictly_without_floats() {
        let inventory = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_summary("t1", true), sample_summary("ext1", false)],
        });
        let encoded_inv = encode_bridge_frame(&inventory).expect("inventory encodes");
        assert_eq!(parse_bridge_frame(&encoded_inv).unwrap(), inventory);

        let discovered = match &inventory {
            BridgeFrame::Inventory(push) => push.terminals[0].to_discovered("orb"),
            _ => unreachable!(),
        };
        assert_eq!(discovered.address, "orb/t1");
        assert_eq!(discovered.machine.as_deref(), Some("orb"));

        let rpc = BridgeFrame::RpcReq(BridgeRpcRequest {
            id: "req-1".to_string(),
            local: "t1".to_string(),
            scope: BridgeScope::SpawnManagedOnly,
            command: BridgeRpcCommand::Wait {
                after_turn: Some(7),
                output_contains: Some("done".to_string()),
                timeout_ms: 1500,
            },
        });
        let encoded_rpc = encode_bridge_frame(&rpc).expect("rpc encodes");
        let text = std::str::from_utf8(&encoded_rpc).unwrap();
        assert!(text.contains("\"kind\":\"rpc_req\""));
        assert!(text.contains("\"method\":\"terminal.wait\""));
        assert_eq!(parse_bridge_frame(&encoded_rpc).unwrap(), rpc);

        let keys = BridgeFrame::RpcReq(BridgeRpcRequest {
            id: "req-2".to_string(),
            local: "t1".to_string(),
            scope: BridgeScope::All,
            command: BridgeRpcCommand::Keys {
                keys: vec!["ctrl+c".to_string()],
            },
        });
        let keys_json = std::str::from_utf8(&encode_bridge_frame(&keys).unwrap())
            .unwrap()
            .to_owned();
        assert!(keys_json.contains("\"method\":\"terminal.keys\""));
    }

    #[test]
    fn rejects_unsafe_terminal_names_floats_duplicate_keys_and_nuls() {
        assert!(!is_safe_local_terminal("orb/t1"));
        assert!(!is_safe_local_terminal("../t1"));
        assert!(!is_safe_local_terminal("a..b"));
        assert!(!is_safe_local_terminal(".hidden"));
        assert!(is_safe_local_terminal("spawn-sup_1.a"));

        assert!(parse_bridge_frame(br#"{"kind":"ping","ts_ms":1.5}"#).is_err());
        assert!(parse_bridge_frame(br#"{"kind":"ping","ts_ms":1,"ts_ms":2}"#).is_err());
        assert!(
            parse_bridge_frame(br#"{"kind":"attach_close","stream_id":"s1","reason":"bad\u0000"}"#)
                .is_err()
        );
    }

    #[test]
    fn binary_frame_golden_vector_and_validation() {
        let encoded = encode_binary_frame("s1", WIRE_DATA, b"hi").unwrap();
        // [ver=1][id_len=2]["s1"][type=0]["hi"]
        assert_eq!(encoded, vec![1, 2, b's', b'1', 0, b'h', b'i']);
        let decoded = decode_binary_frame(&encoded).unwrap();
        assert_eq!(decoded.stream_id, "s1");
        assert_eq!(decoded.wire_type, WIRE_DATA);
        assert_eq!(decoded.payload, b"hi");

        let resize = encode_binary_frame("s1", WIRE_RESIZE, &[120, 0, 40, 0]).unwrap();
        assert_eq!(
            decode_binary_frame(&resize).unwrap().payload,
            &[120, 0, 40, 0]
        );
        let input = encode_binary_frame("s1", WIRE_INPUT, b"ls\n").unwrap();
        let dec_input = decode_binary_frame(&input).unwrap();
        assert_eq!(dec_input.wire_type, WIRE_INPUT);
        assert_eq!(dec_input.payload, b"ls\n");
        assert!(encode_binary_frame("s1", WIRE_INPUT, b"").is_err());
        assert!(encode_binary_frame("s1", WIRE_RESIZE, &[120, 0]).is_err());
        assert!(encode_binary_frame("../bad", WIRE_DATA, b"x").is_err());
        assert!(decode_binary_frame(&[2, 2, b's', b'1', 0, b'x']).is_err());
    }

    #[test]
    fn carrier_control_mode_and_interactive_attach_open_wire_contracts() {
        let mut tmux = sample_summary("tmux-abc-p4", false);
        tmux.carrier = AgentCarrier::TmuxPane {
            socket: None,
            pane_id: "%4".to_string(),
            target: Some("hostcc:0.0".to_string()),
        };
        tmux.control_mode = AgentControlMode::ObserveWithTtyd {
            target_kind: "tmux_attach".to_string(),
        };
        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 2,
            terminals: vec![tmux.clone()],
        });
        let raw = encode_bridge_frame(&inv).unwrap();
        assert_eq!(parse_bridge_frame(&raw).unwrap(), inv);

        let mut incompatible = tmux.clone();
        incompatible.control_mode = AgentControlMode::FullPty {};
        assert!(incompatible.validate().is_err());

        let mut bad_link = tmux;
        bad_link.carrier = AgentCarrier::T3Thread {
            thread_id: "th1".to_string(),
            link: Some("javascript:alert(1)".to_string()),
        };
        bad_link.control_mode = AgentControlMode::ObserveOnly { reason: None };
        assert!(bad_link.validate().is_err());

        let open_passive = BridgeFrame::AttachOpen(BridgeAttachOpen {
            stream_id: "att_1".to_string(),
            local: "t1".to_string(),
            scope: BridgeScope::SpawnManagedOnly,
            cols: 80,
            rows: 24,
            interactive: false,
        });
        let passive_json = std::str::from_utf8(&encode_bridge_frame(&open_passive).unwrap())
            .unwrap()
            .to_owned();
        assert!(!passive_json.contains("interactive"));
        assert_eq!(
            parse_bridge_frame(passive_json.as_bytes()).unwrap(),
            open_passive
        );

        let open_ttyd = BridgeFrame::AttachOpen(BridgeAttachOpen {
            stream_id: "att_2".to_string(),
            local: "tmux-abc-p4".to_string(),
            scope: BridgeScope::All,
            cols: 120,
            rows: 40,
            interactive: true,
        });
        let ttyd_raw = encode_bridge_frame(&open_ttyd).unwrap();
        assert_eq!(parse_bridge_frame(&ttyd_raw).unwrap(), open_ttyd);
    }

    #[test]
    fn upgrade_response_signature_verifies_and_rejects_tampering() {
        use crate::SigningKey;
        use crate::response::sign_response;

        let primary = SigningKey::from_seed(&[9u8; 32]).unwrap();
        let node_id = "a".repeat(64);
        let boot_id = "b".repeat(32);
        let req = RequestId {
            node_id: &node_id,
            boot_id: &boot_id,
            seq: 42,
        };
        let sig = sign_response(&primary, 101, req, 1_700_000_000_123, &[]);
        let verified = verify_upgrade_response(
            &primary.public_key(),
            req,
            &sig.primary_key,
            &sig.sig,
            "1700000000123",
        )
        .unwrap();
        assert_eq!(verified, 1_700_000_000_123);
        assert!(
            verify_upgrade_response(
                &primary.public_key(),
                req,
                &sig.primary_key,
                &sig.sig,
                "1700000000124",
            )
            .is_err()
        );
    }

    const GO_UNIVERSAL_WIRE_JSON: &str = r#"{
        "kind": "inventory",
        "seq": 9,
        "terminals": [
            {
                "local": "tmux-default-p4",
                "origin": {"kind": "external"},
                "carrier": {"kind": "tmux_pane", "pane_id": "%4", "target": "hostcc:0.0"},
                "control_mode": {"mode": "observe_with_ttyd", "target_kind": "tmux_attach"},
                "state": {"state": "live", "pid": 80160},
                "cwd": "/Users/flora/repo",
                "title": "claude [hostcc:0.0]",
                "argv": ["claude.exe"],
                "labels": {},
                "cols": 120,
                "rows": 40,
                "agent": "claude",
                "agent_status": "working",
                "session": {
                    "path": "/Users/flora/.claude/projects/-Users-flora-repo/sess.jsonl",
                    "format": "claude_jsonl",
                    "method": "process_env_and_cwd",
                    "confidence": "matched_metadata",
                    "native_session_id": "550e8400-e29b-41d4-a716-446655440000",
                    "cwd": "/Users/flora/repo"
                },
                "telemetry": {
                    "process_count": 2,
                    "child_count": 1,
                    "total_rss_kib": 123456,
                    "active_command": "claude.exe",
                    "discovery_status": {
                        "status": "attached",
                        "method": "process_env_and_cwd",
                        "confidence": "matched_metadata"
                    },
                    "session_bytes": 4096,
                    "session_mtime_ms": 1700000000000
                },
                "turn": 0,
                "keep": false
            },
            {
                "local": "t3-thr-1",
                "origin": {"kind": "external"},
                "carrier": {"kind": "t3_thread", "thread_id": "thr-1", "link": "https://app.t3.codes/threads/1"},
                "control_mode": {"mode": "observe_only", "reason": "T3 Code thread"},
                "state": {"state": "live", "pid": 88223},
                "cwd": "",
                "title": "Review repo",
                "argv": ["t3-thread"],
                "labels": {},
                "cols": 80,
                "rows": 24,
                "agent": "gemini",
                "agent_status": "working",
                "telemetry": {
                    "process_count": 1,
                    "child_count": 0,
                    "total_rss_kib": 0,
                    "discovery_status": {"status": "remote_terminal_unscanned"}
                },
                "turn": 0,
                "keep": false
            },
            {
                "local": "proc-100-abcd",
                "origin": {"kind": "external"},
                "carrier": {"kind": "bare_process", "start_id": "darwin:1", "entrypoint": "cli"},
                "control_mode": {"mode": "observe_only"},
                "state": {"state": "live", "pid": 100},
                "cwd": "/tmp",
                "title": "codex",
                "argv": ["codex"],
                "labels": {},
                "cols": 80,
                "rows": 24,
                "agent": "codex",
                "agent_status": "idle",
                "telemetry": {
                    "process_count": 1,
                    "child_count": 0,
                    "total_rss_kib": 1024,
                    "discovery_status": {"status": "no_matching_session_file", "scanned_roots": 0}
                },
                "turn": 0,
                "keep": false
            },
            {
                "local": "ctr-docker-1234-10",
                "origin": {"kind": "external"},
                "carrier": {"kind": "container_process", "runtime": "docker", "container": "dev"},
                "control_mode": {"mode": "observe_only"},
                "state": {"state": "live", "pid": 10},
                "cwd": "",
                "title": "gemini [docker:dev]",
                "argv": ["gemini"],
                "labels": {},
                "cols": 80,
                "rows": 24,
                "agent": "gemini",
                "agent_status": "unknown",
                "turn": 0,
                "keep": false
            }
        ]
    }"#;

    #[test]
    fn parses_go_universal_discovery_wire_json_with_session_and_telemetry() {
        let frame = parse_bridge_frame(GO_UNIVERSAL_WIRE_JSON.as_bytes())
            .expect("Go wire JSON must decode");
        let BridgeFrame::Inventory(inv) = frame else {
            panic!("expected inventory frame");
        };
        assert_eq!(inv.terminals.len(), 4);
        assert!(inv.validate().is_ok());
    }
}
