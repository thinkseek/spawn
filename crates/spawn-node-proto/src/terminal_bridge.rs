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
use spawn_core::tui::{DiscoveredTerminal, TerminalLiveState, TerminalOrigin};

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

/// `BridgeAttachOpen.mode` value for a passive observe-only attachment
/// (the default when the field is absent, matching every older client).
pub const ATTACH_MODE_OBSERVE: &str = "observe";

/// `BridgeAttachOpen.mode` value for a bidirectional native interactive
/// attachment: the gateway forwards client `WIRE_DATA` (raw stdin) and
/// `WIRE_RESIZE` frames to the node on the same binary bridge channel.
pub const ATTACH_MODE_INTERACTIVE: &str = "interactive";

/// Maximum raw stdin bytes accepted in one interactive client→node
/// `WIRE_DATA` frame (the browser JSON `input.data` field is bounded to the
/// same 64 KiB UTF-8 limit).
pub const MAX_ATTACH_INPUT_PAYLOAD: usize = 64 * 1024;

/// Typed mode of one attach stream, mirroring the optional string field on
/// [`BridgeAttachOpen`] and the loopback `/internal/v1/terminals/.../attach`
/// `mode` query parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeAttachMode {
    /// Passive `terminal.attach(observe: true)`: output/credit/close only;
    /// upstream `WIRE_DATA`/`WIRE_RESIZE` are refused.
    Observe,
    /// Native bidirectional `terminal.attach(observe: false)`: raw stdin and
    /// grid resizes flow both ways exactly like a `ttyd` session.
    Interactive,
}

impl BridgeAttachMode {
    /// The exact wire/query string for this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observe => ATTACH_MODE_OBSERVE,
            Self::Interactive => ATTACH_MODE_INTERACTIVE,
        }
    }

    /// Parses the strict wire vocabulary; `None` for any other value.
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

impl Default for BridgeAttachMode {
    /// The wire default is observe-only for backward compatibility.
    fn default() -> Self {
        Self::Observe
    }
}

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

/// Control-plane request to open an attach stream.
///
/// In the default [`BridgeAttachMode::Observe`] mode the node opens a passive
/// `terminal.attach(observe: true)` channel and only node→gateway output,
/// credit and close frames flow. In [`BridgeAttachMode::Interactive`] mode the
/// node opens `terminal.attach(observe: false)` and additionally accepts
/// gateway→node binary `WIRE_DATA` (raw stdin, at most
/// [`MAX_ATTACH_INPUT_PAYLOAD`] per frame) and `WIRE_RESIZE`
/// (`u16le cols, rows`) frames on the same stream id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachOpen {
    /// Unique stream identifier binding subsequent binary frames and flow control.
    pub stream_id: String,
    /// Safe node-local terminal name.
    pub local: String,
    /// Caller visibility enforced before attaching.
    pub scope: BridgeScope,
    /// Observer hint column width (alters the remote PTY size only in interactive mode).
    pub cols: u16,
    /// Observer hint row height (alters the remote PTY size only in interactive mode).
    pub rows: u16,
    /// Optional attach mode (`"observe"` | `"interactive"`); absent defaults to
    /// `"observe"` so older gateways/nodes keep working unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl BridgeAttachOpen {
    /// Validates identifiers, terminal name, and the optional mode vocabulary.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_safe_stream_id(&self.stream_id) || !is_safe_local_terminal(&self.local) {
            return Err(Error::Body("invalid attach_open identifier"));
        }
        if let Some(mode) = self.mode.as_deref()
            && BridgeAttachMode::parse(mode).is_none()
        {
            return Err(Error::Body("invalid attach_open mode"));
        }
        Ok(())
    }

    /// Returns the typed attach mode, defaulting to observe when the field is absent.
    #[must_use]
    pub fn attach_mode(&self) -> BridgeAttachMode {
        self.mode
            .as_deref()
            .and_then(BridgeAttachMode::parse)
            .unwrap_or_default()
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
    /// Gateway -> Node: open an attach channel (passive `observe: true` by
    /// default, or bidirectional `observe: false` when `mode` is interactive).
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
/// payload (`WIRE_DATA`, `WIRE_CREDIT`, `WIRE_CLOSE`, or `WIRE_RESIZE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedBinaryFrame<'a> {
    /// Validated ASCII attach stream identifier.
    pub stream_id: &'a str,
    /// `herdr-core` wire frame type (`WIRE_DATA..=WIRE_RESIZE`).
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
    if !is_safe_stream_id(stream_id) || wire_type > WIRE_RESIZE {
        return Err(Error::Body("invalid binary bridge header"));
    }
    if (wire_type == WIRE_CREDIT || wire_type == WIRE_RESIZE) && payload.len() != 4 {
        return Err(Error::Body("invalid binary bridge control length"));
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
    if wire_type > WIRE_RESIZE {
        return Err(Error::Body("unknown binary bridge wire_type"));
    }
    let payload = &bytes[3 + id_len..];
    if (wire_type == WIRE_CREDIT || wire_type == WIRE_RESIZE) && payload.len() != 4 {
        return Err(Error::Body("invalid binary bridge control payload length"));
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
            TerminalOrigin::External {}
        };
        NodeTerminalSummary {
            local: local.to_string(),
            name: Some(local.to_string()),
            origin,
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
        assert!(encode_binary_frame("s1", WIRE_RESIZE, &[120, 0]).is_err());
        assert!(encode_binary_frame("../bad", WIRE_DATA, b"x").is_err());
        assert!(decode_binary_frame(&[2, 2, b's', b'1', 0, b'x']).is_err());
    }

    #[test]
    fn attach_open_mode_defaults_observe_and_roundtrips_interactive() {
        // Old clients / older gateways omit `mode`: strict JSON must still
        // decode and the typed accessor must default to observe.
        let legacy = parse_bridge_frame(
            br#"{"kind":"attach_open","stream_id":"att_1","local":"tmux-p0","scope":"all","cols":120,"rows":40}"#,
        )
        .expect("legacy attach_open without mode decodes");
        let open = match legacy {
            BridgeFrame::AttachOpen(open) => open,
            other => panic!("expected AttachOpen, got {other:?}"),
        };
        assert_eq!(open.mode, None);
        assert_eq!(open.attach_mode(), BridgeAttachMode::Observe);
        assert!(!open.attach_mode().is_interactive());

        let interactive = BridgeFrame::AttachOpen(BridgeAttachOpen {
            stream_id: "att_2".to_string(),
            local: "tmux-p0".to_string(),
            scope: BridgeScope::All,
            cols: 132,
            rows: 43,
            mode: Some(ATTACH_MODE_INTERACTIVE.to_string()),
        });
        let encoded = encode_bridge_frame(&interactive).expect("interactive open encodes");
        let text = std::str::from_utf8(&encoded).unwrap();
        assert!(text.contains("\"mode\":\"interactive\""), "{text}");
        let decoded = parse_bridge_frame(&encoded).expect("interactive open roundtrips");
        match decoded {
            BridgeFrame::AttachOpen(open) => {
                assert_eq!(open.attach_mode(), BridgeAttachMode::Interactive);
                assert!(open.attach_mode().is_interactive());
            }
            other => panic!("expected AttachOpen, got {other:?}"),
        }

        // An unknown mode vocabulary is rejected fail-closed.
        let bad = br#"{"kind":"attach_open","stream_id":"att_3","local":"t1","scope":"all","cols":80,"rows":24,"mode":"rw"}"#;
        assert!(parse_bridge_frame(bad).is_err());

        assert_eq!(
            BridgeAttachMode::parse("observe"),
            Some(BridgeAttachMode::Observe)
        );
        assert_eq!(
            BridgeAttachMode::parse("interactive"),
            Some(BridgeAttachMode::Interactive)
        );
        assert_eq!(BridgeAttachMode::parse("INTERACTIVE"), None);
        assert_eq!(BridgeAttachMode::default(), BridgeAttachMode::Observe);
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
}
