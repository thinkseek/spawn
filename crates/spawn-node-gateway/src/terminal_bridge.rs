//! Outbound WebSocket bridge manager (`GET /node/v1/terminal-bridge`) and
//! loopback admin stream relay (`/internal/v1/terminals*`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use sha1::{Digest as _, Sha1};
use spawn_core::tui::{DiscoveredTerminal, TerminalOrigin};
use spawn_node_proto::terminal_bridge::{
    BridgeAttachClose, BridgeAttachCredit, BridgeAttachMode, BridgeAttachOpen, BridgeAttachReady,
    BridgeFrame, BridgeRpcCommand, BridgeRpcError, BridgeRpcRequest, BridgeRpcResult, BridgeScope,
    BridgeSnapshotRequest, GUARDIAN_RPC_LOCAL, INVENTORY_TTL_SECS, MAX_ATTACH_INPUT_PAYLOAD,
    MAX_BRIDGE_WS_PAYLOAD, NodeTerminalSummary, RemoteRawSnapshot, WIRE_CLOSE, WIRE_CREDIT,
    WIRE_DATA, WIRE_RESIZE, decode_binary_frame, encode_binary_frame, encode_bridge_frame,
    is_safe_local_terminal, is_safe_node_name, is_safe_stream_id, parse_bridge_frame,
};

use crate::http::BridgeSocket;
use crate::lock;

#[cfg(test)]
mod audit44_tests;
mod runtime;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const OPCODE_CONT: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

/// Maximum concurrent passive-observe streams allowed on one node connection.
pub const MAX_STREAMS_PER_NODE: usize = 32;
/// Maximum queued bytes buffered for the node WebSocket or an admin relay stream.
pub const STREAM_OUTBOUND_CAP: usize = 1024 * 1024;

const MAX_WS_RX_BUFFER: usize = 512 * 1024;
const MAX_HERDR_FRAME_PAYLOAD: usize = 256 * 1024;
const POLL_TICK: Duration = Duration::from_millis(200);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const PING_STALE: Duration = Duration::from_secs(45);
const RELAY_EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const UPGRADE_REPLAY_WINDOW: Duration = Duration::from_mins(5);
const MAX_UPGRADE_REPLAY_ENTRIES: usize = 8192;

fn rpc_err(status: u16, kind: &str, message: impl Into<String>) -> BridgeRpcError {
    BridgeRpcError {
        status,
        kind: kind.to_string(),
        message: message.into(),
    }
}

fn session_closed_err(node_name: &str) -> BridgeRpcError {
    rpc_err(
        503,
        "unavailable",
        format!("node {node_name} bridge session closed"),
    )
}

fn draining_err() -> BridgeRpcError {
    rpc_err(503, "unavailable", "node bridge is draining")
}

fn not_connected_err(node_name: &str) -> BridgeRpcError {
    rpc_err(
        503,
        "unavailable",
        format!("node {node_name} is not connected to terminal bridge"),
    )
}

fn waiter_capacity_err() -> BridgeRpcError {
    rpc_err(503, "busy", "bridge request waiter capacity exceeded")
}

fn max_concurrent_streams_err() -> BridgeRpcError {
    rpc_err(503, "busy", "max concurrent streams exceeded")
}

fn forbidden_external_err(node_name: &str, local: &str) -> BridgeRpcError {
    rpc_err(
        403,
        "forbidden_external",
        format!("forbidden: read-only viewer cannot access external terminal {node_name}/{local}"),
    )
}

fn remove_if<V>(
    map: &mut HashMap<String, V>,
    key: &str,
    pred: impl FnOnce(&V) -> bool,
) -> Option<V> {
    map.get(key)
        .is_some_and(pred)
        .then(|| map.remove(key))
        .flatten()
}

/// Callback validating whether `(node_id, boot_id)` holds fresh authorization.
pub type SessionAuthorizer = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// Admission token bound to one validated WebSocket upgrade sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmittedUpgrade {
    /// Admitted request sequence number.
    pub seq: u64,
    admission_id: u64,
}

/// Parameters for [`TerminalBridge::prepare_attach`].
#[derive(Debug, Clone, Copy)]
pub struct AttachRequest<'a> {
    /// Target node name.
    pub node_name: &'a str,
    /// Local terminal identifier on the node.
    pub local: &'a str,
    /// Caller visibility scope.
    pub scope: BridgeScope,
    /// Initial terminal width in columns.
    pub cols: u16,
    /// Initial terminal height in rows.
    pub rows: u16,
    /// Requested attach mode (`Observe` or `Interactive`).
    pub mode: BridgeAttachMode,
    /// Handshake timeout waiting for `AttachReady`.
    pub timeout: Duration,
}

/// Outcome of admitting a `GET /node/v1/terminal-bridge` upgrade sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeAdmission {
    /// Authorized and strictly fresher than any prior upgrade for `(node_id, boot_id)`.
    Admitted(AdmittedUpgrade),
    /// Authorization missing, expired, or from a different boot.
    BeatFirst,
    /// `(node_id, boot_id, seq)` did not strictly advance.
    Replay,
    /// Replay protection table is full of unexpired watermarks.
    Busy,
}

/// Computes the RFC 6455 `Sec-WebSocket-Accept` value for a valid 16-byte nonce key.
pub fn ws_accept_key(sec_websocket_key: &str) -> Option<String> {
    let trimmed = sec_websocket_key.trim();
    if BASE64.decode(trimmed).ok()?.len() != 16 {
        return None;
    }
    let mut sha = Sha1::new();
    sha.update(trimmed.as_bytes());
    sha.update(WS_GUID.as_bytes());
    Some(BASE64.encode(sha.finalize()))
}

fn normalize_terminal_origin(
    origin: &mut TerminalOrigin,
    labels: &std::collections::BTreeMap<String, String>,
) {
    if matches!(origin, TerminalOrigin::External {}) {
        let derived = TerminalOrigin::from_labels(labels);
        if matches!(derived, TerminalOrigin::SpawnManaged { .. }) {
            *origin = derived;
        }
    }
}

fn encode_ws_header(opcode: u8, len: usize, mask_bit: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 14);
    out.push(0x80 | (opcode & 0x0F));
    if let Some(n) = u8::try_from(len).ok().filter(|&n| n <= 125) {
        out.push(mask_bit | n);
    } else if let Ok(n) = u16::try_from(len) {
        out.push(mask_bit | 0x7e);
        out.extend_from_slice(&n.to_be_bytes());
    } else {
        out.push(mask_bit | 0x7f);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out
}

fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = encode_ws_header(opcode, payload.len(), 0);
    out.extend_from_slice(payload);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WsClientMessage {
    Text(Vec<u8>),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

#[derive(Debug, Default)]
struct RxBuf {
    buf: Vec<u8>,
    head: usize,
}

impl RxBuf {
    fn new(buf: Vec<u8>) -> Self {
        Self { buf, head: 0 }
    }

    fn len(&self) -> usize {
        self.buf.len() - self.head
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf[self.head..]
    }

    fn extend_within_cap(&mut self, data: &[u8], cap: usize) -> bool {
        if self.len().saturating_add(data.len()) > cap {
            return false;
        }
        if self.head > 0 && self.buf.len().saturating_add(data.len()) > cap {
            self.buf.drain(..self.head);
            self.head = 0;
        }
        self.buf.extend_from_slice(data);
        true
    }

    fn consume(&mut self, n: usize) {
        self.head += n;
        if self.head >= self.buf.len() {
            self.buf.clear();
            self.head = 0;
        } else if self.head >= 4096 && self.head * 2 >= self.buf.len() {
            self.buf.drain(..self.head);
            self.head = 0;
        }
    }
}

#[derive(Debug)]
struct WsDecoder {
    rx: RxBuf,
    frag_opcode: Option<u8>,
    frag_buf: Vec<u8>,
}

impl WsDecoder {
    fn new(leftover: Vec<u8>) -> Self {
        Self {
            rx: RxBuf::new(leftover),
            frag_opcode: None,
            frag_buf: Vec::new(),
        }
    }

    fn push_bytes(&mut self, data: &[u8]) -> Result<(), &'static str> {
        if !self.rx.extend_within_cap(data, MAX_WS_RX_BUFFER) {
            return Err("websocket rx buffer overflow");
        }
        Ok(())
    }

    fn next_message(&mut self) -> Result<Option<WsClientMessage>, &'static str> {
        loop {
            let slice = self.rx.as_slice();
            if slice.len() < 2 {
                return Ok(None);
            }
            let (b0, b1) = (slice[0], slice[1]);
            if (b0 & 0x70) != 0 {
                return Err("unsupported websocket RSV bits");
            }
            let (fin, opcode) = ((b0 & 0x80) != 0, b0 & 0x0F);
            if (b1 & 0x80) == 0 {
                return Err("client websocket frame must be masked");
            }
            let (payload_len, mut pos): (usize, usize) = match b1 & 0x7F {
                n @ 0..=125 => (usize::from(n), 2),
                126 => {
                    if slice.len() < 4 {
                        return Ok(None);
                    }
                    (usize::from(u16::from_be_bytes([slice[2], slice[3]])), 4)
                }
                _ => {
                    if slice.len() < 10 {
                        return Ok(None);
                    }
                    let n = u64::from_be_bytes(slice[2..10].try_into().expect("8-byte length"));
                    (usize::try_from(n).map_err(|_| "frame length overflow")?, 10)
                }
            };
            if matches!(opcode, OPCODE_CLOSE | OPCODE_PING | OPCODE_PONG) {
                if !fin || payload_len > 125 {
                    return Err("invalid websocket control frame");
                }
            } else if payload_len > MAX_BRIDGE_WS_PAYLOAD {
                return Err("websocket payload exceeds cap");
            }
            let needed = pos
                .checked_add(4)
                .and_then(|n| n.checked_add(payload_len))
                .ok_or("websocket frame overflow")?;
            if slice.len() < needed {
                return Ok(None);
            }
            let mask: [u8; 4] = slice[pos..pos + 4].try_into().expect("4-byte mask");
            pos += 4;
            let mut payload = slice[pos..pos + payload_len].to_vec();
            for (idx, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[idx % 4];
            }
            self.rx.consume(needed);
            let data_msg = |op, bytes| {
                if op == OPCODE_TEXT {
                    WsClientMessage::Text(bytes)
                } else {
                    WsClientMessage::Binary(bytes)
                }
            };
            match opcode {
                OPCODE_CLOSE => return Ok(Some(WsClientMessage::Close)),
                OPCODE_PING => return Ok(Some(WsClientMessage::Ping(payload))),
                OPCODE_PONG => return Ok(Some(WsClientMessage::Pong(payload))),
                OPCODE_TEXT | OPCODE_BINARY => {
                    if self.frag_opcode.is_some() {
                        return Err("interleaved non-control frame during fragmentation");
                    }
                    if fin {
                        return Ok(Some(data_msg(opcode, payload)));
                    }
                    self.frag_opcode = Some(opcode);
                    self.frag_buf = payload;
                }
                OPCODE_CONT => {
                    let first_op = self.frag_opcode.ok_or("unexpected continuation frame")?;
                    if self.frag_buf.len().saturating_add(payload.len()) > MAX_BRIDGE_WS_PAYLOAD {
                        return Err("fragmented websocket message exceeds cap");
                    }
                    self.frag_buf.extend_from_slice(&payload);
                    if fin {
                        self.frag_opcode = None;
                        return Ok(Some(data_msg(first_op, std::mem::take(&mut self.frag_buf))));
                    }
                }
                _ => return Err("unsupported websocket opcode"),
            }
        }
    }
}

#[cfg(test)]
fn encode_herdr_wire(wire_type: u8, payload: &[u8]) -> Option<Vec<u8>> {
    let len = u32::try_from(payload.len()).ok()?;
    let mut out = Vec::with_capacity(9 + payload.len());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.push(wire_type);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Prepared attach stream handle before writing HTTP `101`; cancels on drop if unused.
pub struct PendingAttach {
    session: Arc<NodeSession>,
    stream_id: String,
    /// Whether `herdr-core` emits `WIRE_RESIZE` frames for this stream.
    pub resize_notifications: bool,
    /// Negotiated attach mode.
    pub mode: BridgeAttachMode,
    armed: bool,
}

impl PendingAttach {
    /// Correlated stream identifier on the node bridge.
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }
}

impl Drop for PendingAttach {
    fn drop(&mut self) {
        if self.armed {
            self.session.cancel_stream(
                self.stream_id.clone(),
                "admin handshake aborted before upgrade",
            );
        }
    }
}

#[derive(Debug)]
enum WaiterAnswer {
    Snapshot(Box<RemoteRawSnapshot>),
    Rpc(BridgeRpcResult),
    Turn(
        spawn_node_proto::terminal_bridge::TurnDisposition,
        Option<String>,
    ),
    Attach(BridgeAttachReady),
    Err(BridgeRpcError),
}

enum SessionCmd {
    SendFrame(BridgeFrame),
    ActivateStream {
        stream_id: String,
        sock: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
        interactive: bool,
    },
    CancelStream {
        stream_id: String,
        reason: String,
    },
    Shutdown,
    Revoke,
}

struct NodeSession {
    session_id: u64,
    node_id: String,
    boot_id: String,
    node_name: String,
    cmd_tx: mpsc::Sender<SessionCmd>,
    wake_tx: Mutex<UnixStream>,
    write_mu: Mutex<()>,
    stop: AtomicBool,
}

impl NodeSession {
    fn send_cmd(&self, cmd: SessionCmd) -> bool {
        if self.cmd_tx.send(cmd).is_err() {
            return false;
        }
        if let Ok(mut tx) = self.wake_tx.lock() {
            let _ = tx.write(&[1]);
        }
        true
    }

    fn cancel_stream(&self, stream_id: String, reason: &str) {
        let _ = self.send_cmd(SessionCmd::CancelStream {
            stream_id,
            reason: reason.to_string(),
        });
    }

    fn terminate(&self, cmd: SessionCmd) {
        self.stop.store(true, Ordering::Release);
        drop(lock(&self.write_mu));
        self.send_cmd(cmd);
    }
}

struct InventoryEntry {
    session_id: u64,
    updated_at: Instant,
    terminals: Vec<NodeTerminalSummary>,
}

#[derive(Default)]
struct BridgeRegistry {
    sessions_by_name: HashMap<String, Arc<NodeSession>>,
    name_by_node_id: HashMap<String, String>,
    inventories: HashMap<String, InventoryEntry>,
    /// Canonical node names admitted by this gateway (authenticated bridge
    /// upgrades or heartbeat-published names). Retained after sessions end so
    /// a known-but-disconnected node still yields 503 while a never-seen name
    /// yields 404.
    known_names: HashSet<String>,
}

impl BridgeRegistry {
    fn fresh_terminal(&self, node_name: &str, local: &str) -> Option<&NodeTerminalSummary> {
        let sess = self.sessions_by_name.get(node_name)?;
        let entry = self.inventories.get(node_name)?;
        (entry.session_id == sess.session_id
            && entry.updated_at.elapsed() <= Duration::from_secs(INVENTORY_TTL_SECS))
        .then(|| entry.terminals.iter().find(|t| t.local == local))
        .flatten()
    }
}

type UpgradeReplayMap = HashMap<(String, String), (u64, u64, Instant)>;

enum BridgeAuth {
    None,
    KeyCache(Arc<crate::cache::KeyCache>),
    Callback(SessionAuthorizer),
}

impl BridgeAuth {
    fn is_authorized(&self, node_id: &str, boot_id: &str) -> bool {
        match self {
            Self::None => true,
            Self::KeyCache(keys) => keys.is_authorized(node_id, boot_id),
            Self::Callback(check) => check(node_id, boot_id),
        }
    }

    fn run_authorized<T>(&self, node_id: &str, boot_id: &str, op: impl FnOnce() -> T) -> Option<T> {
        match self {
            Self::None => Some(op()),
            Self::Callback(check) => check(node_id, boot_id).then(op),
            Self::KeyCache(keys) => {
                let mut out = None;
                keys.while_authorized(node_id, boot_id, || out = Some(op()))
                    .then_some(out)
                    .flatten()
            }
        }
    }

    /// Whether the admission backend currently knows `node_name` (e.g. a
    /// recent authenticated heartbeat in the shared key cache). Callback and
    /// no-auth modes rely on the bridge's own retained name set.
    fn knows_node_name(&self, node_name: &str) -> bool {
        match self {
            Self::None | Self::Callback(_) => false,
            Self::KeyCache(keys) => keys.has_node_name(node_name),
        }
    }
}

#[derive(Default)]
enum ListenerState {
    #[default]
    None,
    Starting,
    Running(JoinHandle<()>),
}

struct BridgeInner {
    next_id: AtomicU64,
    draining: AtomicBool,
    registry: Mutex<BridgeRegistry>,
    last_upgrade_seq: Mutex<UpgradeReplayMap>,
    max_replay_entries: usize,
    waiters: Mutex<HashMap<(u64, String), mpsc::Sender<WaiterAnswer>>>,
    threads: Mutex<Vec<(u64, JoinHandle<()>)>>,
    auth: BridgeAuth,
    runtime: Option<Arc<crate::dbpool::PgPool>>,
    runtime_pool: Mutex<Option<runtime::RuntimePool>>,
    listener: Mutex<ListenerState>,
}

impl BridgeInner {
    fn next_ident(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn is_session_authorized(&self, node_id: &str, boot_id: &str) -> bool {
        self.auth.is_authorized(node_id, boot_id)
    }

    fn current_session(&self, node_name: &str) -> Option<Arc<NodeSession>> {
        let sess = lock(&self.registry)
            .sessions_by_name
            .get(node_name)
            .cloned()?;
        if !self.is_session_authorized(&sess.node_id, &sess.boot_id) {
            sess.terminate(SessionCmd::Revoke);
            return None;
        }
        Some(sess)
    }

    /// Whether `node_name` is a node this gateway has admitted (an active or
    /// previously attached bridge session, a heartbeat-published canonical
    /// name, or an unexpired entry in the admission key cache).
    fn is_known_node_name(&self, node_name: &str) -> bool {
        if lock(&self.registry).known_names.contains(node_name) {
            return true;
        }
        self.auth.knows_node_name(node_name)
    }

    fn fail_waiter(&self, session_id: u64, id: &str, err: BridgeRpcError) {
        if let Some(tx) = lock(&self.waiters).remove(&(session_id, id.to_string())) {
            let _ = tx.send(WaiterAnswer::Err(err));
        }
    }

    fn fail_session_waiters(&self, session_id: u64, node_name: &str) {
        lock(&self.waiters).retain(|(sid, _), tx| {
            if *sid == session_id {
                let _ = tx.send(WaiterAnswer::Err(session_closed_err(node_name)));
                false
            } else {
                true
            }
        });
    }

    fn cleanup_session(&self, node_id: &str, node_name: &str, session_id: u64) {
        {
            let mut reg = lock(&self.registry);
            remove_if(&mut reg.sessions_by_name, node_name, |c| {
                c.session_id == session_id
            });
            if reg
                .sessions_by_name
                .get(node_name)
                .is_none_or(|c| c.node_id != node_id)
            {
                remove_if(&mut reg.name_by_node_id, node_id, |n| n == node_name);
            }
            remove_if(&mut reg.inventories, node_name, |e| {
                e.session_id == session_id
            });
        }
        self.fail_session_waiters(session_id, node_name);
    }
}

/// Shared terminal bridge coordinating live outbound `spawn-node` WebSocket
/// sessions with loopback admin HTTP/upgrade handlers.
pub struct TerminalBridge {
    inner: Arc<BridgeInner>,
}

impl std::fmt::Debug for TerminalBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalBridge")
            .field(
                "connected_nodes",
                &lock(&self.inner.registry).sessions_by_name.len(),
            )
            .finish()
    }
}

impl Default for TerminalBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalBridge {
    /// Creates an empty terminal bridge manager without external authorization.
    pub fn new() -> Self {
        Self::build(BridgeAuth::None, MAX_UPGRADE_REPLAY_ENTRIES)
    }

    /// Creates a terminal bridge manager enforcing authorization via `authorizer`.
    pub fn with_authorizer(authorizer: SessionAuthorizer) -> Self {
        Self::build(BridgeAuth::Callback(authorizer), MAX_UPGRADE_REPLAY_ENTRIES)
    }

    /// Creates a terminal bridge manager backed directly by the gateway's [`crate::cache::KeyCache`].
    pub fn with_key_cache(keys: Arc<crate::cache::KeyCache>) -> Self {
        Self::build(BridgeAuth::KeyCache(keys), MAX_UPGRADE_REPLAY_ENTRIES)
    }

    #[cfg(test)]
    pub(crate) fn with_replay_cap(
        authorizer: Option<SessionAuthorizer>,
        max_replay_entries: usize,
    ) -> Self {
        Self::build(
            authorizer.map_or(BridgeAuth::None, BridgeAuth::Callback),
            max_replay_entries.max(1),
        )
    }

    fn build(auth: BridgeAuth, max_replay_entries: usize) -> Self {
        Self {
            inner: Arc::new(BridgeInner {
                next_id: AtomicU64::new(1),
                draining: AtomicBool::new(false),
                registry: Mutex::new(BridgeRegistry::default()),
                last_upgrade_seq: Mutex::new(HashMap::new()),
                max_replay_entries: max_replay_entries.max(1),
                waiters: Mutex::new(HashMap::new()),
                threads: Mutex::new(Vec::new()),
                auth,
                runtime: None,
                runtime_pool: Mutex::default(),
                listener: Mutex::default(),
            }),
        }
    }

    /// Atomically checks authorization and advances the highest accepted upgrade `seq`.
    pub fn admit_upgrade_seq(&self, node_id: &str, boot_id: &str, seq: u64) -> UpgradeAdmission {
        let mut guard = lock(&self.inner.last_upgrade_seq);
        if !self.inner.is_session_authorized(node_id, boot_id) {
            return UpgradeAdmission::BeatFirst;
        }
        let now = Instant::now();
        let key = (node_id.to_string(), boot_id.to_string());
        if let Some(&(prev_seq, _, recorded_at)) = guard.get(&key)
            && now.saturating_duration_since(recorded_at) <= UPGRADE_REPLAY_WINDOW
            && seq <= prev_seq
        {
            return UpgradeAdmission::Replay;
        }
        if !guard.contains_key(&key) && guard.len() >= self.inner.max_replay_entries {
            guard.retain(|_, (_, _, at)| {
                now.saturating_duration_since(*at) <= UPGRADE_REPLAY_WINDOW
            });
            if guard.len() >= self.inner.max_replay_entries {
                return UpgradeAdmission::Busy;
            }
        }
        let admission_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        guard.insert(key, (seq, admission_id, now));
        UpgradeAdmission::Admitted(AdmittedUpgrade { seq, admission_id })
    }

    /// Accepts a freshly upgraded node WebSocket transport and spawns its poll thread.
    pub fn attach_node(
        &self,
        node_id: &str,
        boot_id: &str,
        node_name: &str,
        socket: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
    ) {
        self.attach_node_inner(node_id, boot_id, node_name, None, socket, leftover);
    }

    /// Accepts an admitted upgrade only if `admission` is still the latest for `(node_id, boot_id)`.
    pub fn attach_admitted_node(
        &self,
        node_id: &str,
        boot_id: &str,
        node_name: &str,
        admission: AdmittedUpgrade,
        socket: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
    ) {
        self.attach_node_inner(
            node_id,
            boot_id,
            node_name,
            Some(admission),
            socket,
            leftover,
        );
    }

    fn install_session(
        &self,
        node_id: &str,
        boot_id: &str,
        node_name: &str,
        admission: Option<AdmittedUpgrade>,
        session: &Arc<NodeSession>,
    ) -> Option<Vec<Arc<NodeSession>>> {
        let upgrade_guard = lock(&self.inner.last_upgrade_seq);
        if let Some(adm) = admission
            && !upgrade_guard
                .get(&(node_id.to_string(), boot_id.to_string()))
                .is_some_and(|&(cur_seq, cur_id, _)| {
                    cur_seq == adm.seq && cur_id == adm.admission_id
                })
        {
            return None;
        }
        let installed = self
            .inner
            .auth
            .run_authorized(node_id, boot_id, || {
                let mut reg = lock(&self.inner.registry);
                if self.inner.draining.load(Ordering::Acquire) {
                    return None;
                }
                reg.known_names.insert(node_name.to_string());
                let old_name = reg
                    .name_by_node_id
                    .insert(node_id.to_string(), node_name.to_string());
                let mut prev = Vec::new();
                let displace = |reg: &mut BridgeRegistry, old: Arc<NodeSession>, expected: &str| {
                    if old.node_id != node_id
                        && reg
                            .name_by_node_id
                            .get(&old.node_id)
                            .is_some_and(|n| n == expected)
                    {
                        reg.name_by_node_id.remove(&old.node_id);
                    }
                    old
                };
                if let Some(old) = reg
                    .sessions_by_name
                    .insert(node_name.to_string(), Arc::clone(session))
                {
                    prev.push(displace(&mut reg, old, node_name));
                }
                reg.inventories.remove(node_name);
                if let Some(prev_name) = old_name
                    && prev_name != node_name
                {
                    reg.inventories.remove(&prev_name);
                    if let Some(old) = reg.sessions_by_name.remove(&prev_name) {
                        prev.push(displace(&mut reg, old, &prev_name));
                    }
                }
                Some(prev)
            })
            .flatten();
        drop(upgrade_guard);
        installed
    }

    fn attach_node_inner(
        &self,
        node_id: &str,
        boot_id: &str,
        node_name: &str,
        admission: Option<AdmittedUpgrade>,
        socket: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
    ) {
        let ready_pair = (!self.inner.draining.load(Ordering::Acquire)
            && is_safe_node_name(node_name)
            && socket.set_nonblocking(true).is_ok())
        .then(|| {
            let (tx, rx) = UnixStream::pair().ok()?;
            (tx.set_nonblocking(true).is_ok() && rx.set_nonblocking(true).is_ok())
                .then_some((tx, rx))
        })
        .flatten();
        let Some((wake_tx, wake_rx)) = ready_pair else {
            let _ = socket.shutdown_both();
            return;
        };
        let session_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let session = Arc::new(NodeSession {
            session_id,
            node_id: node_id.to_string(),
            boot_id: boot_id.to_string(),
            node_name: node_name.to_string(),
            cmd_tx,
            wake_tx: Mutex::new(wake_tx),
            write_mu: Mutex::new(()),
            stop: AtomicBool::new(false),
        });
        let Some(displaced) =
            self.install_session(node_id, boot_id, node_name, admission, &session)
        else {
            let _ = socket.shutdown_both();
            return;
        };
        for old in displaced {
            old.terminate(SessionCmd::Shutdown);
        }
        let (inner, thread_session) = (Arc::clone(&self.inner), Arc::clone(&session));
        match thread::Builder::new()
            .name(format!("bridge-{node_name}"))
            .spawn(move || {
                run_node_session(&inner, &thread_session, socket, leftover, wake_rx, &cmd_rx);
            }) {
            Ok(handle) => {
                let mut threads = lock(&self.inner.threads);
                threads.retain(|(_, h)| !h.is_finished());
                threads.push((session_id, handle));
            }
            Err(err) => {
                eprintln!(
                    "spawn-node-gateway: failed to spawn bridge thread for {node_name}: {err}"
                );
                self.inner.cleanup_session(node_id, node_name, session_id);
            }
        }
    }

    /// Records a canonical node name learned from an authenticated heartbeat
    /// or enrollment answer, even before the node opens a terminal bridge.
    ///
    /// Names are retained for the gateway process lifetime so an enrolled
    /// node that is temporarily disconnected from the bridge keeps receiving
    /// 503 (retryable) while names never admitted by this gateway receive 404.
    pub fn remember_node_name(&self, node_name: &str) {
        if is_safe_node_name(node_name) {
            lock(&self.inner.registry)
                .known_names
                .insert(node_name.to_string());
        }
    }

    /// Evicts any live bridge session belonging to `node_id`.
    pub fn evict_node(&self, node_id: &str) {
        let evicted = {
            let mut reg = lock(&self.inner.registry);
            let Some(node_name) = reg.name_by_node_id.remove(node_id) else {
                return;
            };
            remove_if(&mut reg.sessions_by_name, &node_name, |c| {
                c.node_id == node_id
            })
            .inspect(|_| {
                reg.inventories.remove(&node_name);
            })
        };
        if let Some(session) = evicted {
            session.terminate(SessionCmd::Revoke);
        }
    }

    /// Evicts any active bridge session registered under `node_name`.
    pub fn evict_node_name(&self, node_name: &str) {
        self.evict_node_name_inner(node_name, None);
    }

    /// Evicts any active session under `node_name` whose `node_id != keep_node_id`.
    pub fn evict_node_name_if_other(&self, node_name: &str, keep_node_id: &str) {
        self.evict_node_name_inner(node_name, Some(keep_node_id));
    }

    fn evict_node_name_inner(&self, node_name: &str, keep_node_id: Option<&str>) {
        let evicted = {
            let mut reg = lock(&self.inner.registry);
            let removed = remove_if(&mut reg.sessions_by_name, node_name, |cur| {
                keep_node_id.is_none_or(|keep| cur.node_id != keep)
            });
            if let Some(ref s) = removed {
                reg.inventories.remove(node_name);
                remove_if(&mut reg.name_by_node_id, &s.node_id, |n| n == node_name);
            }
            removed
        };
        if let Some(session) = evicted {
            session.terminate(SessionCmd::Revoke);
        }
    }

    /// Shuts down all active node bridge sessions and joins their threads within `timeout`.
    pub fn drain(&self, timeout: Duration) {
        self.inner.draining.store(true, Ordering::Release);
        let sessions: Vec<_> = {
            let mut reg = lock(&self.inner.registry);
            let drained: Vec<_> = reg.sessions_by_name.drain().map(|(_, s)| s).collect();
            reg.name_by_node_id.clear();
            reg.inventories.clear();
            drained
        };
        lock(&self.inner.last_upgrade_seq).clear();
        for session in sessions {
            session.terminate(SessionCmd::Shutdown);
        }
        let dropped: Vec<_> = lock(&self.inner.waiters)
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in dropped {
            let _ = tx.send(WaiterAnswer::Err(draining_err()));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let mut handles = lock(&self.inner.threads);
            if !handles.iter().any(|(_, h)| !h.is_finished()) {
                let finished: Vec<_> = handles.drain(..).collect();
                drop(handles);
                for (_, h) in finished {
                    let _ = h.join();
                }
                return;
            }
            drop(handles);
            if Instant::now() >= deadline {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Returns currently connected non-stale remote terminals under `scope`.
    pub fn list_terminals(&self, scope: BridgeScope) -> Vec<DiscoveredTerminal> {
        let max_age = Duration::from_secs(INVENTORY_TTL_SECS);
        let candidates: Vec<_> = {
            let reg = lock(&self.inner.registry);
            reg.inventories
                .iter()
                .filter_map(|(node_name, entry)| {
                    let sess = reg.sessions_by_name.get(node_name)?;
                    (sess.session_id == entry.session_id && entry.updated_at.elapsed() <= max_age)
                        .then(|| {
                            (
                                node_name.clone(),
                                sess.node_id.clone(),
                                sess.boot_id.clone(),
                                entry.terminals.clone(),
                            )
                        })
                })
                .collect()
        };
        let mut out = Vec::new();
        for (node_name, node_id, boot_id, terminals) in candidates {
            if !self.inner.is_session_authorized(&node_id, &boot_id) {
                continue;
            }
            for item in &terminals {
                if scope == BridgeScope::SpawnManagedOnly
                    && !matches!(item.origin, TerminalOrigin::SpawnManaged { .. })
                {
                    continue;
                }
                out.push(item.to_discovered(&node_name));
            }
        }
        out.sort_by(|a, b| a.address.cmp(&b.address));
        out
    }

    fn precheck_scope(
        &self,
        node_name: &str,
        local: &str,
        scope: BridgeScope,
    ) -> Result<(), BridgeRpcError> {
        if scope != BridgeScope::All
            && lock(&self.inner.registry)
                .fresh_terminal(node_name, local)
                .is_some_and(|t| !matches!(t.origin, TerminalOrigin::SpawnManaged { .. }))
        {
            return Err(forbidden_external_err(node_name, local));
        }
        Ok(())
    }

    fn require_session(&self, node_name: &str) -> Result<Arc<NodeSession>, BridgeRpcError> {
        if let Some(session) = self.inner.current_session(node_name) {
            return Ok(session);
        }
        // A name the gateway has admitted but whose bridge session is gone is
        // a transient node-side outage: keep 503 so callers retry. A name the
        // gateway has never admitted (including literal unset segments such
        // as `None`/`null` rendered by a client) is a client error: 404 so it
        // is not counted as a server_error.
        if self.inner.is_known_node_name(node_name) {
            return Err(not_connected_err(node_name));
        }
        Err(rpc_err(
            404,
            "not_found",
            format!("node {node_name} is not a known node"),
        ))
    }

    fn dispatch_request(
        &self,
        node_name: &str,
        id: &str,
        frame: BridgeFrame,
        timeout: Duration,
    ) -> Result<WaiterAnswer, BridgeRpcError> {
        if !is_safe_node_name(node_name) {
            return Err(rpc_err(400, "invalid_params", "invalid node name"));
        }
        let session = self.require_session(node_name)?;
        self.dispatch_to_session(&session, id, frame, timeout)
    }

    fn dispatch_to_session(
        &self,
        session: &Arc<NodeSession>,
        id: &str,
        frame: BridgeFrame,
        timeout: Duration,
    ) -> Result<WaiterAnswer, BridgeRpcError> {
        let waiter_key = (session.session_id, id.to_string());
        let (tx, rx) = mpsc::channel();
        {
            let mut waiters = lock(&self.inner.waiters);
            if waiters.len() >= 1024 {
                return Err(waiter_capacity_err());
            }
            if waiters.contains_key(&waiter_key) {
                return Err(rpc_err(409, "busy", "request already pending"));
            }
            waiters.insert(waiter_key.clone(), tx);
        }
        if !session.send_cmd(SessionCmd::SendFrame(frame)) {
            lock(&self.inner.waiters).remove(&waiter_key);
            return Err(session_closed_err(&session.node_name));
        }
        rx.recv_timeout(timeout).map_err(|err| {
            lock(&self.inner.waiters).remove(&waiter_key);
            match err {
                mpsc::RecvTimeoutError::Disconnected => session_closed_err(&session.node_name),
                mpsc::RecvTimeoutError::Timeout => rpc_err(
                    504,
                    "timed_out",
                    format!("node {} bridge request timed out", session.node_name),
                ),
            }
        })
    }

    /// Captures one raw snapshot from `node_name`/`local` under `scope`.
    pub fn snapshot(
        &self,
        node_name: &str,
        local: &str,
        scope: BridgeScope,
        timeout: Duration,
    ) -> Result<RemoteRawSnapshot, BridgeRpcError> {
        if !is_safe_local_terminal(local) {
            return Err(rpc_err(
                400,
                "invalid_params",
                "invalid local terminal name",
            ));
        }
        self.precheck_scope(node_name, local, scope)?;
        let id = self.inner.next_ident("snap_");
        let frame = BridgeFrame::SnapshotReq(BridgeSnapshotRequest {
            id: id.clone(),
            local: local.to_string(),
            scope,
        });
        match self.dispatch_request(node_name, &id, frame, timeout)? {
            WaiterAnswer::Snapshot(mut snap) => {
                if matches!(snap.origin, TerminalOrigin::External {})
                    && let Some(found) = lock(&self.inner.registry).fresh_terminal(node_name, local)
                    && matches!(found.origin, TerminalOrigin::SpawnManaged { .. })
                {
                    snap.origin = found.origin.clone();
                }
                if scope == BridgeScope::SpawnManagedOnly
                    && !matches!(snap.origin, TerminalOrigin::SpawnManaged { .. })
                {
                    return Err(forbidden_external_err(node_name, local));
                }
                Ok(*snap)
            }
            WaiterAnswer::Err(err) => Err(err),
            _ => Err(rpc_err(
                502,
                "internal",
                "mismatched snapshot response type",
            )),
        }
    }

    /// Executes an allowlisted `herdr-core` action command on `node_name`/`local`.
    pub fn rpc(
        &self,
        node_name: &str,
        local: &str,
        scope: BridgeScope,
        command: BridgeRpcCommand,
        timeout: Duration,
    ) -> Result<BridgeRpcResult, BridgeRpcError> {
        let local_ok = match &command {
            BridgeRpcCommand::EnsureGuardian {} => {
                local == GUARDIAN_RPC_LOCAL || is_safe_local_terminal(local)
            }
            _ => is_safe_local_terminal(local),
        };
        if !local_ok || command.validate().is_err() {
            return Err(rpc_err(400, "invalid_params", "invalid remote rpc request"));
        }
        self.precheck_scope(node_name, local, scope)?;
        if let Some(result) = self.structured_rpc(node_name, local, &command, timeout) {
            return result;
        }
        let id = self.inner.next_ident("rpc_");
        let frame = BridgeFrame::RpcReq(BridgeRpcRequest {
            id: id.clone(),
            local: local.to_string(),
            scope,
            command,
        });
        match self.dispatch_request(node_name, &id, frame, timeout)? {
            WaiterAnswer::Rpc(res) => Ok(res),
            WaiterAnswer::Err(err) => Err(err),
            _ => Err(rpc_err(502, "internal", "mismatched rpc response type")),
        }
    }

    /// Opens an attach stream before writing HTTP `101 Switching Protocols`.
    pub fn prepare_attach(&self, req: &AttachRequest<'_>) -> Result<PendingAttach, BridgeRpcError> {
        if !is_safe_node_name(req.node_name) || !is_safe_local_terminal(req.local) {
            return Err(rpc_err(400, "invalid_params", "invalid attach address"));
        }
        if req.mode.is_interactive() && req.scope == BridgeScope::SpawnManagedOnly {
            return Err(rpc_err(
                403,
                "forbidden_interactive_scope",
                "interactive attach requires scope=all; spawn_managed_only is observe-only",
            ));
        }
        self.precheck_scope(req.node_name, req.local, req.scope)?;
        let session = self.require_session(req.node_name)?;
        let stream_id = self.inner.next_ident("att_");
        let frame = BridgeFrame::AttachOpen(BridgeAttachOpen {
            stream_id: stream_id.clone(),
            local: req.local.to_string(),
            scope: req.scope,
            cols: req.cols,
            rows: req.rows,
            mode: Some(req.mode.as_str().to_string()),
        });
        let answer = self
            .dispatch_to_session(&session, &stream_id, frame, req.timeout)
            .inspect_err(|err| {
                if err.status == 504 {
                    session.cancel_stream(stream_id.clone(), "prepare_attach timed out");
                }
            })?;
        let ready = match answer {
            WaiterAnswer::Attach(ready) => ready,
            WaiterAnswer::Err(err) => {
                session.cancel_stream(stream_id, "attach_open failed");
                return Err(err);
            }
            _ => {
                session.cancel_stream(stream_id, "mismatched attach_ready response");
                return Err(rpc_err(502, "internal", "mismatched attach_ready response"));
            }
        };
        if let Some(err) = ready.error {
            return Err(err);
        }
        Ok(PendingAttach {
            session,
            stream_id,
            resize_notifications: ready.resize_notifications,
            mode: req.mode,
            armed: true,
        })
    }

    /// Binds an upgraded admin relay socket to a prepared remote attach stream.
    pub fn activate_attach(
        &self,
        mut pending: PendingAttach,
        socket: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
    ) {
        pending.armed = false;
        let (stream_id, interactive) = (pending.stream_id.clone(), pending.mode.is_interactive());
        let still_current = || {
            self.inner
                .is_session_authorized(&pending.session.node_id, &pending.session.boot_id)
                && self
                    .inner
                    .current_session(&pending.session.node_name)
                    .is_some_and(|c| c.session_id == pending.session.session_id)
        };
        let reject_reason = if socket.set_nonblocking(true).is_err() {
            Some("failed to set admin relay non-blocking")
        } else if !still_current() {
            Some("node bridge session unavailable")
        } else {
            None
        };
        if let Some(reason) = reject_reason {
            let _ = socket.shutdown_both();
            pending.session.cancel_stream(stream_id, reason);
        } else if !pending.session.send_cmd(SessionCmd::ActivateStream {
            stream_id: stream_id.clone(),
            sock: socket,
            leftover,
            interactive,
        }) {
            pending
                .session
                .cancel_stream(stream_id, "node bridge session unavailable");
        }
    }
}

struct RelayStream {
    sock: Box<dyn BridgeSocket>,
    admin_rx: RxBuf,
    admin_tx: VecDeque<u8>,
    close_after_flush: bool,
    interactive: bool,
}

enum RelayFlush {
    Ok,
    DoneClean,
    Error(&'static str),
}

impl RelayStream {
    fn queue_herdr_frame(&mut self, wire_type: u8, payload: &[u8]) -> bool {
        let Ok(len) = u32::try_from(payload.len()) else {
            return false;
        };
        let Some(total) = payload.len().checked_add(9) else {
            return false;
        };
        if self.admin_tx.len().saturating_add(total) > STREAM_OUTBOUND_CAP {
            return false;
        }
        self.admin_tx.reserve(total);
        self.admin_tx.extend(1u32.to_le_bytes());
        self.admin_tx.push_back(wire_type);
        self.admin_tx.extend(len.to_le_bytes());
        self.admin_tx.extend(payload.iter().copied());
        if wire_type == WIRE_CLOSE {
            self.close_after_flush = true;
        }
        true
    }

    fn flush_tx(&mut self) -> RelayFlush {
        while !self.admin_tx.is_empty() {
            let (slice, _) = self.admin_tx.as_slices();
            match self.sock.write(slice) {
                Ok(0) => return RelayFlush::Error("admin relay closed"),
                Ok(n) => {
                    self.admin_tx.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return RelayFlush::Error("admin relay write failed"),
            }
        }
        if self.close_after_flush && self.admin_tx.is_empty() {
            let _ = self.sock.shutdown_write();
            RelayFlush::DoneClean
        } else {
            RelayFlush::Ok
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WsWriteOutcome {
    Wrote(usize),
    WouldBlock,
    Displaced,
    Unauthorized,
    IoError,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WsReadStatus {
    Open,
    Eof,
    Error,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WsTxState {
    Open,
    MidFrame,
    CloseSent,
    Aborted,
}

struct WsOutbox {
    frames: VecDeque<Vec<u8>>,
    front_offset: usize,
    bytes: usize,
    state: WsTxState,
}

impl WsOutbox {
    fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            front_offset: 0,
            bytes: 0,
            state: WsTxState::Open,
        }
    }

    fn drop_ws_tx(&mut self) {
        if self.front_offset > 0 && self.state == WsTxState::Open {
            self.state = WsTxState::MidFrame;
        }
        self.frames.clear();
        self.front_offset = 0;
        self.bytes = 0;
    }

    fn enqueue_ws_frame(&mut self, session: &NodeSession, opcode: u8, payload: &[u8]) {
        let encoded = encode_ws_frame(opcode, payload);
        if self.bytes.saturating_add(encoded.len()) <= STREAM_OUTBOUND_CAP {
            self.bytes += encoded.len();
            self.frames.push_back(encoded);
        } else {
            session.stop.store(true, Ordering::Relaxed);
        }
    }

    fn enqueue_bridge_json(&mut self, session: &NodeSession, frame: &BridgeFrame) {
        if let Ok(bytes) = encode_bridge_frame(frame) {
            self.enqueue_ws_frame(session, OPCODE_TEXT, &bytes);
        }
    }
}

struct NodeLoopState {
    inner: Arc<BridgeInner>,
    session: Arc<NodeSession>,
    ws_sock: Box<dyn BridgeSocket>,
    ws_rx: WsDecoder,
    ws_out: WsOutbox,
    streams: HashMap<String, RelayStream>,
    pending_streams: HashMap<String, Vec<(u8, Vec<u8>)>>,
    dirty_tx_streams: Vec<String>,
    last_rx: Instant,
    last_ping: Instant,
}

impl NodeLoopState {
    fn drop_ws_tx(&mut self) {
        self.ws_out.drop_ws_tx();
    }

    fn enqueue_ws_frame(&mut self, opcode: u8, payload: &[u8]) {
        self.ws_out.enqueue_ws_frame(&self.session, opcode, payload);
    }

    fn enqueue_bridge_json(&mut self, frame: &BridgeFrame) {
        self.ws_out.enqueue_bridge_json(&self.session, frame);
    }

    fn send_attach_close(&mut self, stream_id: String, reason: impl Into<String>) {
        self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
            stream_id,
            reason: reason.into(),
        }));
    }

    fn write_ws_slice_authorized(
        inner: &Arc<BridgeInner>,
        session: &Arc<NodeSession>,
        ws_sock: &mut dyn BridgeSocket,
        abort_tx: bool,
        slice: &[u8],
        require_current: bool,
    ) -> WsWriteOutcome {
        let _write_guard = lock(&session.write_mu);
        if abort_tx {
            return WsWriteOutcome::Unauthorized;
        }
        inner
            .auth
            .run_authorized(&session.node_id, &session.boot_id, || {
                if require_current
                    && (session.stop.load(Ordering::Acquire)
                        || lock(&inner.registry)
                            .sessions_by_name
                            .get(&session.node_name)
                            .is_none_or(|c| c.session_id != session.session_id))
                {
                    return WsWriteOutcome::Displaced;
                }
                match ws_sock.write(slice) {
                    Ok(0) => WsWriteOutcome::IoError,
                    Ok(n) => WsWriteOutcome::Wrote(n),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        WsWriteOutcome::WouldBlock
                    }
                    Err(_) => WsWriteOutcome::IoError,
                }
            })
            .unwrap_or(WsWriteOutcome::Unauthorized)
    }

    fn flush_ws(&mut self) -> bool {
        while let Some(front) = self.ws_out.frames.front() {
            let front_len = front.len();
            match Self::write_ws_slice_authorized(
                &self.inner,
                &self.session,
                &mut *self.ws_sock,
                self.ws_out.state == WsTxState::Aborted,
                &front[self.ws_out.front_offset..],
                true,
            ) {
                WsWriteOutcome::Wrote(n) => {
                    self.ws_out.front_offset += n;
                    self.ws_out.bytes = self.ws_out.bytes.saturating_sub(n);
                    if self.ws_out.front_offset >= front_len {
                        self.ws_out.frames.pop_front();
                        self.ws_out.front_offset = 0;
                    }
                }
                WsWriteOutcome::WouldBlock => break,
                WsWriteOutcome::Unauthorized => {
                    self.ws_out.state = WsTxState::Aborted;
                    self.drop_ws_tx();
                    return false;
                }
                WsWriteOutcome::Displaced => {
                    self.drop_ws_tx();
                    return false;
                }
                WsWriteOutcome::IoError => return false,
            }
        }
        true
    }

    fn write_close_frame_only(&mut self, code: u16) {
        let frame = encode_ws_frame(OPCODE_CLOSE, &code.to_be_bytes());
        let mut written = 0usize;
        while written < frame.len() {
            match Self::write_ws_slice_authorized(
                &self.inner,
                &self.session,
                &mut *self.ws_sock,
                self.ws_out.state == WsTxState::Aborted,
                &frame[written..],
                false,
            ) {
                WsWriteOutcome::Wrote(n) => written += n,
                WsWriteOutcome::Unauthorized => {
                    self.ws_out.state = WsTxState::Aborted;
                    self.drop_ws_tx();
                    return;
                }
                WsWriteOutcome::WouldBlock
                | WsWriteOutcome::Displaced
                | WsWriteOutcome::IoError => {
                    if written > 0 && written < frame.len() && self.ws_out.state == WsTxState::Open
                    {
                        self.ws_out.state = WsTxState::MidFrame;
                    }
                    return;
                }
            }
        }
    }

    fn read_ws(&mut self) -> WsReadStatus {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match self.ws_sock.read(&mut buf) {
                Ok(0) => return WsReadStatus::Eof,
                Ok(n) => {
                    self.last_rx = Instant::now();
                    if self.ws_rx.push_bytes(&buf[..n]).is_err() {
                        return WsReadStatus::Error;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return WsReadStatus::Open,
                Err(_) => return WsReadStatus::Error,
            }
        }
    }

    fn drain_ws_messages(&mut self) -> bool {
        loop {
            match self.ws_rx.next_message() {
                Ok(Some(WsClientMessage::Ping(p))) => self.enqueue_ws_frame(OPCODE_PONG, &p),
                Ok(Some(WsClientMessage::Pong(_))) => self.last_rx = Instant::now(),
                Ok(Some(WsClientMessage::Close)) => {
                    self.drop_ws_tx();
                    if self.check_authorized() && self.ws_out.state == WsTxState::Open {
                        self.ws_out.state = WsTxState::CloseSent;
                        self.write_close_frame_only(1000);
                    }
                    return false;
                }
                Ok(Some(WsClientMessage::Text(bytes))) => {
                    if !self.handle_text_frame(&bytes) {
                        return false;
                    }
                }
                Ok(Some(WsClientMessage::Binary(bytes))) => self.handle_binary_frame(&bytes),
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }

    fn send_waiter(&self, id: &str, answer: WaiterAnswer) {
        if let Some(tx) =
            lock(&self.inner.waiters).remove(&(self.session.session_id, id.to_string()))
        {
            let _ = tx.send(answer);
        }
    }

    fn handle_attach_ready(&mut self, ready: BridgeAttachReady) {
        let (is_ok, stream_id) = (ready.error.is_none(), ready.stream_id.clone());
        let waiter =
            lock(&self.inner.waiters).remove(&(self.session.session_id, stream_id.clone()));
        let delivered = waiter.is_some_and(|tx| {
            if !is_ok {
                self.pending_streams.remove(&stream_id);
            }
            tx.send(WaiterAnswer::Attach(ready)).is_ok()
        });
        if !delivered {
            self.pending_streams.remove(&stream_id);
            if is_ok {
                self.send_attach_close(stream_id, "caller timed out");
            }
        }
    }

    fn handle_text_frame(&mut self, bytes: &[u8]) -> bool {
        let frame = match parse_bridge_frame(bytes) {
            Ok(frame) => frame,
            Err(err) => {
                eprintln!(
                    "spawn-node-gateway: bridge {} rejected text frame: {err}",
                    self.session.node_name
                );
                return false;
            }
        };
        match frame {
            BridgeFrame::Runtime(frame) => return self.runtime_frame(frame),
            BridgeFrame::Inventory(mut push) => {
                for item in &mut push.terminals {
                    normalize_terminal_origin(&mut item.origin, &item.labels);
                }
                let to_bind = self.prepare_runtime_bindings(&mut push.terminals);
                let mut reg = lock(&self.inner.registry);
                if reg
                    .sessions_by_name
                    .get(&self.session.node_name)
                    .is_some_and(|c| c.session_id == self.session.session_id)
                {
                    reg.inventories.insert(
                        self.session.node_name.clone(),
                        InventoryEntry {
                            session_id: self.session.session_id,
                            updated_at: Instant::now(),
                            terminals: push.terminals,
                        },
                    );
                    drop(reg);
                    self.enqueue_runtime_bindings(to_bind);
                }
            }
            BridgeFrame::SnapshotResp(resp) => {
                let ans = match (resp.snapshot, resp.error) {
                    (Some(s), None) => WaiterAnswer::Snapshot(Box::new(s)),
                    (None, Some(e)) => WaiterAnswer::Err(e),
                    _ => WaiterAnswer::Err(rpc_err(502, "internal", "malformed snapshot response")),
                };
                self.send_waiter(&resp.id, ans);
            }
            BridgeFrame::RpcResp(resp) => {
                let ans = match (resp.result, resp.error) {
                    (Some(r), None) => WaiterAnswer::Rpc(r),
                    (None, Some(e)) => WaiterAnswer::Err(e),
                    _ => WaiterAnswer::Err(rpc_err(502, "internal", "malformed rpc response")),
                };
                self.send_waiter(&resp.id, ans);
            }
            BridgeFrame::AttachReady(ready) => self.handle_attach_ready(ready),
            BridgeFrame::AttachClose(close) => {
                if let Some(stream) = self.streams.get_mut(&close.stream_id) {
                    if stream.queue_herdr_frame(WIRE_CLOSE, close.reason.as_bytes()) {
                        self.dirty_tx_streams.push(close.stream_id);
                    } else {
                        self.streams.remove(&close.stream_id);
                    }
                } else {
                    self.queue_pending_frame(&close.stream_id, WIRE_CLOSE, close.reason.as_bytes());
                }
            }
            BridgeFrame::Ping { ts_ms } => self.enqueue_bridge_json(&BridgeFrame::Pong { ts_ms }),
            BridgeFrame::Pong { .. } => {}
            BridgeFrame::SnapshotReq(_)
            | BridgeFrame::RpcReq(_)
            | BridgeFrame::AttachOpen(_)
            | BridgeFrame::AttachCredit(_) => return false,
        }
        true
    }

    fn queue_pending_frame(&mut self, stream_id: &str, wire_type: u8, payload: &[u8]) {
        let Some(pending) = self.pending_streams.get_mut(stream_id) else {
            return;
        };
        let queued: usize = pending.iter().map(|(_, p)| p.len().saturating_add(9)).sum();
        if payload
            .len()
            .checked_add(9)
            .is_some_and(|n| queued.saturating_add(n) <= STREAM_OUTBOUND_CAP)
        {
            pending.push((wire_type, payload.to_vec()));
        } else {
            self.pending_streams.remove(stream_id);
            self.send_attach_close(stream_id.to_string(), "pending relay buffer exceeded");
        }
    }

    fn handle_binary_frame(&mut self, bytes: &[u8]) {
        let Ok(decoded) = decode_binary_frame(bytes) else {
            return;
        };
        if !matches!(decoded.wire_type, WIRE_DATA | WIRE_RESIZE | WIRE_CLOSE) {
            return;
        }
        if let Some(stream) = self.streams.get_mut(decoded.stream_id) {
            if stream.queue_herdr_frame(decoded.wire_type, decoded.payload) {
                self.dirty_tx_streams.push(decoded.stream_id.to_string());
            } else {
                self.streams.remove(decoded.stream_id);
                self.send_attach_close(
                    decoded.stream_id.to_string(),
                    "relay backpressure exceeded",
                );
            }
        } else {
            self.queue_pending_frame(decoded.stream_id, decoded.wire_type, decoded.payload);
        }
    }

    fn activate_stream(
        &mut self,
        stream_id: String,
        sock: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
        interactive: bool,
    ) {
        let Some(buffered) = self.pending_streams.remove(&stream_id) else {
            let _ = sock.shutdown_both();
            return;
        };
        if self.streams.len() >= MAX_STREAMS_PER_NODE {
            let _ = sock.shutdown_both();
            self.send_attach_close(stream_id, "max concurrent streams exceeded");
            return;
        }
        let mut stream = RelayStream {
            sock,
            admin_rx: RxBuf::new(leftover),
            admin_tx: VecDeque::new(),
            close_after_flush: false,
            interactive,
        };
        for (wire_type, payload) in buffered {
            if !stream.queue_herdr_frame(wire_type, &payload) {
                let _ = stream.sock.shutdown_both();
                self.send_attach_close(stream_id, "pending relay buffer overflow");
                return;
            }
        }
        if let Some(err) =
            Self::process_admin_rx_into(&mut self.ws_out, &self.session, &stream_id, &mut stream)
        {
            let _ = stream.sock.shutdown_both();
            self.send_attach_close(stream_id, err);
            return;
        }
        if !stream.admin_tx.is_empty() || stream.close_after_flush {
            self.dirty_tx_streams.push(stream_id.clone());
        }
        self.streams.insert(stream_id, stream);
    }

    fn drain_cmds(&mut self, cmd_rx: &mpsc::Receiver<SessionCmd>, wake_rx: &mut UnixStream) {
        let mut scratch = [0u8; 64];
        while matches!(wake_rx.read(&mut scratch), Ok(n) if n > 0) {}
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                SessionCmd::SendFrame(frame) => {
                    if let BridgeFrame::SnapshotReq(ref req) = frame
                        && !is_safe_stream_id(&req.id)
                    {
                        self.inner.fail_waiter(
                            self.session.session_id,
                            &req.id,
                            rpc_err(400, "invalid_params", "invalid request id"),
                        );
                        continue;
                    }
                    if let BridgeFrame::AttachOpen(ref open) = frame {
                        if self
                            .streams
                            .len()
                            .saturating_add(self.pending_streams.len())
                            >= MAX_STREAMS_PER_NODE
                        {
                            self.inner.fail_waiter(
                                self.session.session_id,
                                &open.stream_id,
                                max_concurrent_streams_err(),
                            );
                            continue;
                        }
                        self.pending_streams
                            .entry(open.stream_id.clone())
                            .or_default();
                    }
                    self.enqueue_bridge_json(&frame);
                }
                SessionCmd::ActivateStream {
                    stream_id,
                    sock,
                    leftover,
                    interactive,
                } => {
                    self.activate_stream(stream_id, sock, leftover, interactive);
                }
                SessionCmd::CancelStream { stream_id, reason } => {
                    self.pending_streams.remove(&stream_id);
                    if let Some(stream) = self.streams.remove(&stream_id) {
                        let _ = stream.sock.shutdown_both();
                    }
                    self.send_attach_close(stream_id, reason);
                }
                SessionCmd::Shutdown => self.session.stop.store(true, Ordering::Relaxed),
                SessionCmd::Revoke => {
                    self.ws_out.state = WsTxState::Aborted;
                    self.session.stop.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    fn process_admin_rx_into(
        ws_out: &mut WsOutbox,
        session: &NodeSession,
        stream_id: &str,
        stream: &mut RelayStream,
    ) -> Option<String> {
        while stream.admin_rx.len() >= 9 {
            let slice = stream.admin_rx.as_slice();
            let chan = u32::from_le_bytes(slice[0..4].try_into().expect("4"));
            let wire_type = slice[4];
            let len =
                usize::try_from(u32::from_le_bytes(slice[5..9].try_into().expect("4"))).ok()?;
            if chan != 1 || len > MAX_HERDR_FRAME_PAYLOAD {
                return Some("invalid admin relay frame".to_string());
            }
            if slice.len() < 9 + len {
                break;
            }
            let payload = &slice[9..9 + len];
            match wire_type {
                WIRE_CREDIT => {
                    if payload.len() != 4 {
                        return Some("invalid admin credit frame".to_string());
                    }
                    let credit = u32::from_le_bytes(payload.try_into().expect("4"));
                    if credit > 0 {
                        ws_out.enqueue_bridge_json(
                            session,
                            &BridgeFrame::AttachCredit(BridgeAttachCredit {
                                stream_id: stream_id.to_string(),
                                bytes: credit,
                            }),
                        );
                    }
                }
                WIRE_CLOSE => {
                    let msg = String::from_utf8_lossy(payload).into_owned();
                    stream.admin_rx.consume(9 + len);
                    return Some(msg);
                }
                WIRE_DATA | WIRE_RESIZE if stream.interactive => {
                    if wire_type == WIRE_DATA && payload.len() > MAX_ATTACH_INPUT_PAYLOAD {
                        return Some("interactive input frame exceeds 64 KiB".to_string());
                    }
                    if wire_type == WIRE_RESIZE && payload.len() != 4 {
                        return Some("invalid admin resize frame".to_string());
                    }
                    match encode_binary_frame(stream_id, wire_type, payload) {
                        Ok(encoded) => ws_out.enqueue_ws_frame(session, OPCODE_BINARY, &encoded),
                        Err(_) => return Some("invalid upstream binary bridge frame".to_string()),
                    }
                }
                WIRE_DATA | WIRE_RESIZE => {
                    return Some(
                        "upstream input/resize rejected on observe-only attach".to_string(),
                    );
                }
                _ => return Some("unsupported upstream frame from admin relay".to_string()),
            }
            stream.admin_rx.consume(9 + len);
        }
        None
    }

    fn pump_stream(&mut self, stream_id: &str, can_read: bool, can_write: bool) {
        let mut close_reason: Option<String> = None;
        let mut done_clean = false;
        if let Some(stream) = self.streams.get_mut(stream_id) {
            if can_write || !stream.admin_tx.is_empty() || stream.close_after_flush {
                match stream.flush_tx() {
                    RelayFlush::Ok => {}
                    RelayFlush::DoneClean => done_clean = true,
                    RelayFlush::Error(msg) => close_reason = Some(msg.to_string()),
                }
            }
            let mut read_eof = false;
            if !done_clean && close_reason.is_none() && can_read {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.sock.read(&mut buf) {
                        Ok(0) => {
                            read_eof = true;
                            break;
                        }
                        Ok(n) => {
                            if !stream
                                .admin_rx
                                .extend_within_cap(&buf[..n], MAX_BRIDGE_WS_PAYLOAD)
                            {
                                close_reason = Some("admin rx cap exceeded".to_string());
                                break;
                            }
                            if let Some(reason) = Self::process_admin_rx_into(
                                &mut self.ws_out,
                                &self.session,
                                stream_id,
                                stream,
                            ) {
                                close_reason = Some(reason);
                                break;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            close_reason = Some("admin relay read error".to_string());
                            break;
                        }
                    }
                }
            }
            if !done_clean && close_reason.is_none() && stream.admin_rx.len() >= 9 {
                close_reason =
                    Self::process_admin_rx_into(&mut self.ws_out, &self.session, stream_id, stream);
            }
            if !done_clean && close_reason.is_none() && read_eof {
                close_reason = Some("admin observer closed".to_string());
            }
        } else {
            return;
        }
        if done_clean {
            self.streams.remove(stream_id);
        } else if let Some(reason) = close_reason {
            if let Some(stream) = self.streams.remove(stream_id) {
                let _ = stream.sock.shutdown_both();
            }
            self.send_attach_close(
                stream_id.to_string(),
                reason.chars().take(200).collect::<String>(),
            );
        }
    }

    fn drain_relay_outputs(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let pending_ids: Vec<String> = self
                .streams
                .iter()
                .filter(|(_, s)| !s.admin_tx.is_empty() || s.close_after_flush)
                .map(|(id, _)| id.clone())
                .collect();
            if pending_ids.is_empty() {
                break;
            }
            for stream_id in &pending_ids {
                if let Some(mut stream) = self.streams.remove(stream_id) {
                    match stream.flush_tx() {
                        RelayFlush::Ok => {
                            self.streams.insert(stream_id.clone(), stream);
                        }
                        RelayFlush::DoneClean => {}
                        RelayFlush::Error(_) => {
                            let _ = stream.sock.shutdown_both();
                        }
                    }
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut fds: Vec<_> = self
                .streams
                .values()
                .filter(|s| !s.admin_tx.is_empty())
                .map(|s| PollFd::new(&s.sock, PollFlags::OUT))
                .collect();
            if remaining.is_zero() || fds.is_empty() {
                break;
            }
            if let Ok(ts) = Timespec::try_from(remaining.min(Duration::from_millis(50))) {
                let _ = poll(&mut fds, Some(&ts));
            }
        }
    }

    fn check_authorized(&mut self) -> bool {
        if self
            .inner
            .is_session_authorized(&self.session.node_id, &self.session.boot_id)
        {
            true
        } else {
            self.ws_out.state = WsTxState::Aborted;
            false
        }
    }

    fn is_alive(&mut self) -> bool {
        !self.session.stop.load(Ordering::Relaxed)
            && !self.inner.draining.load(Ordering::Relaxed)
            && self.check_authorized()
    }

    fn run_event_loop(&mut self, wake_rx: &mut UnixStream, cmd_rx: &mpsc::Receiver<SessionCmd>) {
        let mut stream_ids: Vec<String> = Vec::new();
        let mut ready_streams: Vec<(usize, bool, bool)> = Vec::new();
        let mut dirty_ids: Vec<String> = Vec::new();
        let poll_tick = Timespec::try_from(POLL_TICK).expect("200ms");
        let poll_flags = |has_out: bool| {
            PollFlags::IN
                | if has_out {
                    PollFlags::OUT
                } else {
                    PollFlags::empty()
                }
        };
        while self.is_alive() {
            self.drain_cmds(cmd_rx, wake_rx);
            if !self.dirty_tx_streams.is_empty() {
                std::mem::swap(&mut dirty_ids, &mut self.dirty_tx_streams);
                for id in dirty_ids.drain(..) {
                    self.pump_stream(&id, false, true);
                }
            }
            if !self.is_alive() || self.last_rx.elapsed() >= PING_STALE {
                break;
            }
            if self.last_ping.elapsed() >= PING_INTERVAL {
                self.last_ping = Instant::now();
                let ts_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                self.enqueue_bridge_json(&BridgeFrame::Ping { ts_ms });
            }
            if !self.ws_out.frames.is_empty() && !self.flush_ws() {
                break;
            }
            stream_ids.clear();
            stream_ids.extend(self.streams.keys().cloned());
            ready_streams.clear();
            let ws_revents = {
                let mut fds = Vec::with_capacity(2 + stream_ids.len());
                fds.push(PollFd::new(
                    &self.ws_sock,
                    poll_flags(!self.ws_out.frames.is_empty()),
                ));
                fds.push(PollFd::new(&wake_rx, PollFlags::IN));
                for id in &stream_ids {
                    if let Some(stream) = self.streams.get(id) {
                        fds.push(PollFd::new(
                            &stream.sock,
                            poll_flags(!stream.admin_tx.is_empty()),
                        ));
                    }
                }
                let _ = poll(&mut fds, Some(&poll_tick));
                for (idx, fd) in fds[2..].iter().enumerate() {
                    let rev = fd.revents();
                    if !rev.is_empty() {
                        let can_read =
                            rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR);
                        let can_write =
                            rev.intersects(PollFlags::OUT | PollFlags::HUP | PollFlags::ERR);
                        ready_streams.push((idx, can_read, can_write));
                    }
                }
                fds[0].revents()
            };
            if !self.check_authorized() {
                break;
            }
            let ws_read = if ws_revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
            {
                let status = self.read_ws();
                if matches!(status, WsReadStatus::Error) || !self.drain_ws_messages() {
                    break;
                }
                status
            } else {
                WsReadStatus::Open
            };
            for &(idx, can_read, can_write) in &ready_streams {
                self.pump_stream(&stream_ids[idx], can_read, can_write);
            }
            if !self.dirty_tx_streams.is_empty() {
                std::mem::swap(&mut dirty_ids, &mut self.dirty_tx_streams);
                for id in dirty_ids.drain(..) {
                    self.pump_stream(&id, false, true);
                }
            }
            if matches!(ws_read, WsReadStatus::Eof)
                || (!self.ws_out.frames.is_empty() && !self.flush_ws())
            {
                break;
            }
        }
    }

    fn finish_session(&mut self) {
        self.drop_ws_tx();
        if !self.check_authorized() || self.ws_out.state == WsTxState::Aborted {
            let _ = self.ws_sock.shutdown_both();
            for (_, stream) in self.streams.drain() {
                let _ = stream.sock.shutdown_both();
            }
            return;
        }
        if self.ws_out.state == WsTxState::Open {
            self.ws_out.state = WsTxState::CloseSent;
            self.write_close_frame_only(1001);
        }
        let _ = self.ws_sock.shutdown_both();
        self.drain_relay_outputs(RELAY_EOF_DRAIN_TIMEOUT);
        for (_, stream) in self.streams.drain() {
            let _ = stream.sock.shutdown_write();
        }
    }
}

fn run_node_session(
    inner: &Arc<BridgeInner>,
    session: &Arc<NodeSession>,
    ws_sock: Box<dyn BridgeSocket>,
    leftover: Vec<u8>,
    mut wake_rx: UnixStream,
    cmd_rx: &mpsc::Receiver<SessionCmd>,
) {
    let mut state = NodeLoopState {
        inner: Arc::clone(inner),
        session: Arc::clone(session),
        ws_sock,
        ws_rx: WsDecoder::new(leftover),
        ws_out: WsOutbox::new(),
        streams: HashMap::new(),
        pending_streams: HashMap::new(),
        dirty_tx_streams: Vec::new(),
        last_rx: Instant::now(),
        last_ping: Instant::now(),
    };
    if state.check_authorized() && state.drain_ws_messages() {
        state.run_event_loop(&mut wake_rx, cmd_rx);
    }
    state.finish_session();
    inner.cleanup_session(&session.node_id, &session.node_name, session.session_id);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use spawn_core::port::AgentStatus;
    use spawn_core::tui::TerminalLiveState;
    use spawn_node_proto::terminal_bridge::{
        BridgeRpcResponse, BridgeSnapshotResponse, TerminalInventoryPush, encode_binary_frame,
    };

    use super::*;

    fn mask_client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut out = encode_ws_header(opcode, payload.len(), 0x80);
        out.extend_from_slice(&mask);
        out.extend(payload.iter().enumerate().map(|(i, &b)| b ^ mask[i % 4]));
        out
    }

    fn read_server_ws_frame(sock: &mut UnixStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).unwrap();
        assert_eq!(hdr[1] & 0x80, 0, "server frame must be unmasked");
        let len = match hdr[1] & 0x7F {
            126 => {
                let mut ext = [0u8; 2];
                sock.read_exact(&mut ext).unwrap();
                usize::from(u16::from_be_bytes(ext))
            }
            n => usize::from(n),
        };
        let mut payload = vec![0u8; len];
        sock.read_exact(&mut payload).unwrap();
        (hdr[0] & 0x0F, payload)
    }

    fn attach_timed(bridge: &TerminalBridge, id_ch: &str, boot_ch: &str, name: &str) -> UnixStream {
        let (gw_sock, node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        bridge.attach_node(
            &id_ch.repeat(64),
            &boot_ch.repeat(32),
            name,
            Box::new(gw_sock),
            Vec::new(),
        );
        node_sock
    }

    fn rpc_keys_resp(id: String, status: &str, turn: u64) -> BridgeFrame {
        BridgeFrame::RpcResp(BridgeRpcResponse {
            id,
            result: Some(BridgeRpcResult::Keys {
                status: Some(status.into()),
                turn,
            }),
            error: None,
        })
    }

    fn sample_terminal(local: &str, managed: bool) -> NodeTerminalSummary {
        let mut labels = BTreeMap::new();
        let origin = if managed {
            labels.insert("spawn_owner".into(), "supervisor".into());
            labels.insert("spawn_terminal".into(), local.into());
            TerminalOrigin::SpawnManaged {
                owner_session: "supervisor".into(),
                terminal_name: local.into(),
                workspace: None,
            }
        } else {
            TerminalOrigin::External {}
        };
        NodeTerminalSummary {
            structured_driver: false,
            driver_kind: None,
            local: local.into(),
            name: Some(local.into()),
            origin,
            state: TerminalLiveState::Live { pid: Some(777) },
            cwd: "/ws".into(),
            title: "Claude".into(),
            argv: vec!["claude".into()],
            labels,
            cols: 80,
            rows: 24,
            agent: Some("claude".into()),
            agent_status: AgentStatus::Idle,
            agent_phase: None,
            current_activity: None,
            screen_preview: None,
            session: None,
            telemetry: None,
            turn: 1,
            keep: true,
        }
    }

    fn sample_snapshot(
        local: &str,
        origin: TerminalOrigin,
        vt: &str,
        turn: u64,
    ) -> RemoteRawSnapshot {
        RemoteRawSnapshot {
            local: local.into(),
            origin,
            state: TerminalLiveState::Live { pid: Some(777) },
            cols: 80,
            rows: 24,
            title: Some("Claude".into()),
            raw_vt: Some(vt.into()),
            raw_text: None,
            how: None,
            complete: true,
            why: None,
            osc_status: None,
            agent: Some("claude".into()),
            agent_status: AgentStatus::Idle,
            agent_phase: None,
            turn,
            t3_json: None,
        }
    }

    fn wait_for_term(bridge: &TerminalBridge, scope: BridgeScope, addr: &str) {
        for _ in 0..80 {
            if bridge
                .list_terminals(scope)
                .iter()
                .any(|t| t.address == addr)
            {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("terminal {addr} never appeared");
    }

    fn send_bridge_text(sock: &mut UnixStream, frame: &BridgeFrame) {
        sock.write_all(&mask_client_frame(
            OPCODE_TEXT,
            &encode_bridge_frame(frame).unwrap(),
        ))
        .unwrap();
    }

    #[test]
    fn documented_gateway_synthesized_bridge_error_triples_are_pinned() {
        // (status, kind, message) triples from docs/node-protocol-v1.md §2.4.
        let expected = [
            (
                session_closed_err("node-a"),
                503,
                "unavailable",
                "node node-a bridge session closed",
            ),
            (
                draining_err(),
                503,
                "unavailable",
                "node bridge is draining",
            ),
            (
                not_connected_err("node-a"),
                503,
                "unavailable",
                "node node-a is not connected to terminal bridge",
            ),
            (
                waiter_capacity_err(),
                503,
                "busy",
                "bridge request waiter capacity exceeded",
            ),
            (
                max_concurrent_streams_err(),
                503,
                "busy",
                "max concurrent streams exceeded",
            ),
        ];
        for (err, status, kind, message) in expected {
            assert_eq!(err.status, status, "status for {message}");
            assert_eq!(err.kind, kind, "kind for {message}");
            assert_eq!(err.message, message, "message for {message}");
        }
    }

    mod structured {
        use super::*;
        use serde_json::{Value, json};
        use spawn_postgres::testing::common::{Schema, admin, as_login, login_store, store};
        fn setup() -> (Schema, TerminalBridge, UnixStream) {
            let (owner, schema) = store("runtime_bridge");
            owner.migrate().unwrap();
            let mut db = admin(&schema);
            db.batch_execute(r#"
            insert into spawn_node_state(name,node_id,pubkey,status,boot_id)
              values('node',repeat('a',64),decode(repeat('ab',32),'hex'),'active',repeat('b',32));
            insert into mission_missions(text,origin,sources,created_at_ms,updated_at_ms)
              values('mission','human','["repo"]',1,1);
            insert into mission_tasks(mission_id,kind,agent_id,session_id,brief,state,created_by,created_at_ms,updated_at_ms)
              values(1,'ephemeral','agent_worker_p','session_worker_p','parent','delivered','human',1,1);
            insert into spawn_remote_jobs(job_id,kind,state,mission_id,task_id,spec,node_id,boot_id,lease_epoch,lease_expires_ms,enqueued_at_ms,runtime_phase)
              values('agent-123','agent','leased',1,1,'{"inputs":{"engine":"codex"}}',repeat('a',64),repeat('b',32),1,spawn_now_ms()+90000,1,'starting');
        "#).unwrap();
            owner.migrate().unwrap(); // import the seeded mission into the control stream
            let schema_name = schema.to_string();
            let pool = Arc::new(crate::dbpool::PgPool::with_acquire_timeout(
                Arc::new(move || Ok(login_store(&schema_name, "spawn_node_gateway"))),
                3,
                std::time::Duration::from_millis(crate::dbpool::DEFAULT_DB_ACQUIRE_MS),
            ));
            let bridge = TerminalBridge::new().with_runtime(pool);
            let mut socket = attach_timed(&bridge, "a", "b", "node");
            let mut terminal = sample_terminal("agent-123", true);
            terminal.labels.insert("spawn_job_epoch".into(), "1".into());
            terminal
                .labels
                .insert("spawn_job_id".into(), "agent-123".into());
            terminal.structured_driver = true;
            terminal.driver_kind = Some("codex_appserver".into());
            send_bridge_text(
                &mut socket,
                &BridgeFrame::Inventory(TerminalInventoryPush {
                    seq: 1,
                    terminals: vec![terminal],
                }),
            );
            wait_for_term(&bridge, BridgeScope::All, "node/agent-123");
            (schema, bridge, socket)
        }
        const SID: &str = "session_worker_p";
        fn send(socket: &mut UnixStream, v: &Value) {
            send_bridge_text(
                socket,
                &parse_bridge_frame(&serde_json::to_vec(v).unwrap()).unwrap(),
            );
        }
        fn read(socket: &mut UnixStream) -> Value {
            serde_json::from_slice::<Value>(&read_server_ws_frame(socket).1).unwrap()
        }
        fn call(socket: &mut UnixStream, tool: &str, args: &Value) -> Value {
            send(
                socket,
                &json!({"type":"mcp.request","session_id":SID,"call_id":tool,"tool":tool,"arguments":args}),
            );
            let r = read(socket);
            assert_eq!(r["call_id"], tool);
            r
        }
        fn ack(socket: &mut UnixStream, msg: &Value, disposition: &str) {
            send(
                socket,
                &json!({"type":"turn.ack","session_id":SID,"msg_id":msg,"disposition":disposition,"reason":null}),
            );
        }
        fn verify_timeline(socket: &mut UnixStream) {
            for seq in [1, 1, 2] {
                send(
                    socket,
                    &json!({"type":"turn.item","session_id":SID,"turn_id":"turn","seq":seq,"ts_ms":0,"item":{"kind":"assistant_delta","text":"hi"}}),
                );
            }
            let page = call(socket, "spawn_read_thread", &json!({"limit":1}));
            let cur = &page["result"]["next_cursor"];
            assert_eq!(page["result"]["items"][0]["seq"], 1);
            let next = call(socket, "spawn_read_thread", &json!({"cursor":cur}));
            assert_eq!(next["result"]["items"].as_array().unwrap().len(), 1);
            assert_eq!(next["result"]["items"][0]["seq"], 2);
            assert_eq!(
                call(
                    socket,
                    "spawn_read_thread",
                    &json!({"session_id":"session_control"})
                )["ok"],
                false
            );
        }
        #[test]
        fn structured_rpc_correlates_rejection_without_pty_retry() {
            let (_schema, bridge, mut socket) = setup();
            thread::scope(|scope| {
                let rpc = scope.spawn(|| {
                    bridge.rpc(
                        "node",
                        "agent-123",
                        BridgeScope::All,
                        BridgeRpcCommand::Send {
                            text: "resume".into(),
                            force: false,
                            only_if: None,
                            wait_timeout_ms: None,
                        },
                        Duration::from_secs(3),
                    )
                });
                let msg = read(&mut socket);
                assert_eq!(msg["type"], "turn.followup");
                send(
                    &mut socket,
                    &json!({"type":"turn.ack","session_id":"other","msg_id":msg["msg_id"],"disposition":"queued","reason":null}),
                );
                ack(&mut socket, &msg["msg_id"], "rejected");
                assert_eq!(rpc.join().unwrap().unwrap_err().status, 409);
            });
        }
        fn verify_commands(schema: &Schema, socket: &mut UnixStream) {
            let mut db = admin(schema);
            let mut human = as_login(schema, "spawn_human");
            human
                .batch_execute(
                    "select spawn_human_input('session_worker_p','first','fix');
            select spawn_human_key('session_worker_p','second','escape')",
                )
                .unwrap();
            assert!(
                db.query("select * from spawn_claim('pty',1000)", &[])
                    .unwrap()
                    .is_empty()
            );
            let steer = read(socket);
            assert_eq!(steer["type"], "turn.steer");
            assert_eq!(steer["turn_id"], "turn");
            ack(socket, &steer["msg_id"], "steered");
            let interrupt = read(socket);
            assert_eq!(interrupt["type"], "turn.interrupt");
            ack(socket, &interrupt["turn_id"], "interrupted");
        }
        #[test]
        fn structured_queue_mailbox_and_timeline_pg16() {
            let (schema, _bridge, mut socket) = setup();
            let owner = schema.store();
            let mut db = admin(&schema);
            let sid = SID;
            verify_timeline(&mut socket);

            verify_commands(&schema, &mut socket);
            let report = call(
                &mut socket,
                "spawn_report",
                &json!({"status":"blocked","question":"which?"}),
            );
            assert_eq!(report["result"]["released"], true);
            assert_eq!(
                db.query_one(
                    "select state from spawn_agent_runtime where session_id=$1",
                    &[&sid]
                )
                .unwrap()
                .get::<_, String>(0),
                "BLOCKED"
            );
            assert_eq!(
                call(
                    &mut socket,
                    "spawn_report",
                    &json!({"status":"progress","summary":"ok"})
                )["ok"],
                true
            );
            let child = call(&mut socket, "spawn_delegate_task", &json!({"task":"child"}));
            assert_eq!(child["result"]["task_id"], 2, "{child}");
            assert_eq!(
                child,
                call(&mut socket, "spawn_delegate_task", &json!({"task":"child"}))
            );
            assert_eq!(owner.remote_placement_assigned_waiting().unwrap().len(), 1);
            assert_eq!(
                call(&mut socket, "spawn_wait", &json!({"task_id":2}))["result"]["released"],
                true
            );
            send(
                &mut socket,
                &json!({"type":"turn.item","session_id":SID,"turn_id":"turn","seq":3,"ts_ms":1,"item":{"kind":"blocked"}}),
            );
            assert_eq!(
                call(&mut socket, "spawn_read_thread", &json!({}))["ok"],
                true
            );
            assert_eq!(
                db.query_one(
                    "select state from spawn_agent_runtime where session_id=$1",
                    &[&sid]
                )
                .unwrap()
                .get::<_, String>(0),
                "WAITING"
            );
            db.batch_execute("select spawn_control_refold()").unwrap();
            db.batch_execute("update mission_tasks set state='cancelled' where id=2")
                .unwrap();
            let wake = read(&mut socket);
            assert_eq!(wake["type"], "turn.followup");
            assert!(wake["text"].as_str().unwrap().contains("cancelled"));
            let mut events = owner.listen().unwrap();
            ack(&mut socket, &wake["msg_id"], "queued");
            // `LISTEN spawn_events` is database-wide, and check-tests shares one
            // database across isolated schemas. A notification from another shard
            // can therefore wake this listener before this command's asynchronous
            // finish commits. Wait for the authoritative command state instead.
            let deadline = Instant::now() + Duration::from_secs(15);
            let succeeded = loop {
                let count = db
                    .query_one("select count(*) from spawn_commands where succeeded", &[])
                    .unwrap()
                    .get::<_, i64>(0);
                if count == 3 {
                    break count;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for the final queued command to finish: {count} succeeded"
                );
                let _ = events.wait(Duration::from_millis(50)).unwrap();
            };
            assert_eq!(succeeded, 3);
            assert_eq!(
                call(&mut socket, "spawn_wait", &json!({"task_id":2}))["result"]["status"],
                "notified"
            );
            assert_eq!(
                call(&mut socket, "spawn_report", &json!({"status":"done"}))["result"]["released"],
                false
            );
            assert!(
                owner
                    .node_gw_runtime(
                        &"a".repeat(64),
                        &"c".repeat(32),
                        &json!({"type":"claim","session_id":sid})
                    )
                    .is_err()
            );
        }
    }
    fn req_attach(
        scope: BridgeScope,
        mode: BridgeAttachMode,
        timeout: Duration,
    ) -> AttachRequest<'static> {
        AttachRequest {
            node_name: "orb",
            local: "t1",
            scope,
            cols: 80,
            rows: 24,
            mode,
            timeout,
        }
    }

    #[test]
    fn bridge_ws_key_upgrade_replay_cap_and_scope_gating_contract() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ==").as_deref(),
            Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
        );
        assert!(ws_accept_key("short").is_none());

        let bare = TerminalBridge::new();
        let err = bare
            .prepare_attach(&req_attach(
                BridgeScope::SpawnManagedOnly,
                BridgeAttachMode::Interactive,
                Duration::from_secs(1),
            ))
            .err()
            .expect("interactive under SpawnManagedOnly must be refused");
        assert_eq!(
            (err.status, err.kind.as_str()),
            (403, "forbidden_interactive_scope")
        );
        let err = bare
            .prepare_attach(&req_attach(
                BridgeScope::SpawnManagedOnly,
                BridgeAttachMode::Observe,
                Duration::from_secs(1),
            ))
            .err()
            .expect("observe without a known node must be refused");
        assert_eq!(err.status, 404);
        assert_eq!(err.kind, "not_found");
        assert!(err.message.contains("orb"));

        let keys = Arc::new(crate::cache::KeyCache::default());
        let auth_keys = Arc::clone(&keys);
        let auth_bridge = TerminalBridge::with_authorizer(Arc::new(move |nid, bid| {
            auth_keys.get(nid).is_some_and(|c| c.boot_id == bid)
        }));
        let nid = "a".repeat(64);
        let pk = spawn_node_proto::SigningKey::from_seed(&[1u8; 32])
            .unwrap()
            .public_key();
        let (new_boot, old_boot) = ("b".repeat(32), "c".repeat(32));
        keys.insert_with_name(&nid, pk, &new_boot, Some("orb".into()));
        let check =
            |b: &TerminalBridge, id: &str, boot: &str, seq: u64, want: Option<UpgradeAdmission>| {
                let got = b.admit_upgrade_seq(id, boot, seq);
                match want {
                    None => assert!(matches!(got, UpgradeAdmission::Admitted(_)), "{got:?}"),
                    Some(exp) => assert_eq!(got, exp),
                }
            };
        for (boot, seq, want) in [
            (&new_boot, 1, None),
            (&old_boot, 50, Some(UpgradeAdmission::BeatFirst)),
            (&new_boot, 1, Some(UpgradeAdmission::Replay)),
            (&new_boot, 2, None),
        ] {
            check(&auth_bridge, &nid, boot, seq, want);
        }

        let capped = TerminalBridge::with_replay_cap(None, 2);
        let (n1, n2, n3) = ("1".repeat(64), "2".repeat(64), "3".repeat(64));
        for (id, seq, want) in [
            (&n1, 5, None),
            (&n2, 1, None),
            (&n3, 1, Some(UpgradeAdmission::Busy)),
            (&n1, 5, Some(UpgradeAdmission::Replay)),
        ] {
            check(&capped, id, &new_boot, seq, want);
        }
    }

    #[test]
    fn unknown_node_maps_to_404_known_disconnected_to_503() {
        let bridge = TerminalBridge::new();

        // Literal unset node/terminal segments rendered by a client (the
        // 2026-12-24 09:46 UTC /api/agents/None/None/snapshot incident) and
        // any name the gateway has never admitted are client errors, not 5xx.
        for name in ["None", "null", "undefined", "n999-not-enrolled"] {
            let err = bridge
                .snapshot(
                    name,
                    "t1",
                    BridgeScope::SpawnManagedOnly,
                    Duration::from_secs(1),
                )
                .unwrap_err();
            assert_eq!(err.status, 404, "name {name} should map to 404");
            assert_eq!(err.kind, "not_found");
            assert_eq!(err.message, format!("node {name} is not a known node"));
        }

        // Malformed node segments stay 400 (before the known-node lookup).
        let err = bridge
            .snapshot(
                "bad name",
                "t1",
                BridgeScope::SpawnManagedOnly,
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(err.status, 400);

        // A name learned from an authenticated heartbeat (publish_verified_key)
        // is known even without a live bridge session: keep 503 retry semantics.
        bridge.remember_node_name("beat-node");
        let err = bridge
            .snapshot(
                "beat-node",
                "t1",
                BridgeScope::SpawnManagedOnly,
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.kind, "unavailable");
        assert_eq!(
            err.message,
            "node beat-node is not connected to terminal bridge"
        );

        // The shared admission key cache is an independent known-name source.
        let keys = Arc::new(crate::cache::KeyCache::default());
        let pk = spawn_node_proto::SigningKey::from_seed(&[7u8; 32])
            .unwrap()
            .public_key();
        keys.insert_with_name(
            &"d".repeat(64),
            pk,
            &"e".repeat(32),
            Some("cached-node".into()),
        );
        let keyed = TerminalBridge::with_key_cache(keys);
        let err = keyed
            .snapshot(
                "cached-node",
                "t1",
                BridgeScope::All,
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.kind, "unavailable");
        let err = keyed
            .snapshot("stranger", "t1", BridgeScope::All, Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(err.status, 404);

        // A node that attached and then disconnected remains known: 503.
        let attached = TerminalBridge::new();
        let node_sock = attach_timed(&attached, "f", "g", "orb");
        drop(node_sock);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if !lock(&attached.inner.registry)
                .sessions_by_name
                .contains_key("orb")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "orb bridge session did not clean up after disconnect"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let err = attached
            .snapshot(
                "orb",
                "t1",
                BridgeScope::SpawnManagedOnly,
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.kind, "unavailable");
        assert_eq!(err.message, "node orb is not connected to terminal bridge");
    }

    fn spawn_snapshot_and_observe_responder(
        mut node_sock: UnixStream,
    ) -> thread::JoinHandle<UnixStream> {
        thread::spawn(move || {
            for _ in 0..2 {
                let (op, bytes) = read_server_ws_frame(&mut node_sock);
                assert_eq!(op, OPCODE_TEXT);
                match parse_bridge_frame(&bytes).unwrap() {
                    BridgeFrame::SnapshotReq(req) => {
                        let resp = BridgeFrame::SnapshotResp(Box::new(BridgeSnapshotResponse {
                            id: req.id,
                            snapshot: Some(sample_snapshot(
                                &req.local,
                                TerminalOrigin::SpawnManaged {
                                    owner_session: "supervisor".into(),
                                    terminal_name: req.local.clone(),
                                    workspace: None,
                                },
                                "hello\x1b[?9001l",
                                2,
                            )),
                            error: None,
                        }));
                        send_bridge_text(&mut node_sock, &resp);
                    }
                    BridgeFrame::AttachOpen(open) => {
                        send_bridge_text(
                            &mut node_sock,
                            &BridgeFrame::AttachReady(BridgeAttachReady {
                                stream_id: open.stream_id.clone(),
                                resize_notifications: true,
                                error: None,
                            }),
                        );
                        let bin =
                            encode_binary_frame(&open.stream_id, WIRE_DATA, b"vt-chunk").unwrap();
                        node_sock
                            .write_all(&mask_client_frame(OPCODE_BINARY, &bin))
                            .unwrap();
                        let (op2, credit_bytes) = read_server_ws_frame(&mut node_sock);
                        assert_eq!(op2, OPCODE_TEXT);
                        assert!(
                            matches!(parse_bridge_frame(&credit_bytes).unwrap(), BridgeFrame::AttachCredit(c) if c.bytes == 8)
                        );
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
            node_sock
        })
    }

    fn push_sample_inventory(node_sock: &mut UnixStream) {
        let mut job_term = sample_terminal("t60", false);
        job_term.labels.extend([
            ("spawn_terminal".into(), "t60".into()),
            ("spawn_job_id".into(), "agent-job42".into()),
        ]);
        send_bridge_text(
            node_sock,
            &BridgeFrame::Inventory(TerminalInventoryPush {
                seq: 1,
                terminals: vec![
                    sample_terminal("t1", true),
                    job_term,
                    sample_terminal("ext1", false),
                ],
            }),
        );
    }

    #[test]
    fn bridge_inventory_promotion_snapshot_observe_attach_and_auth_expiry_contract() {
        let authorized = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&authorized);
        let bridge = Arc::new(TerminalBridge::with_authorizer(Arc::new(move |_, _| {
            flag.load(Ordering::Acquire)
        })));
        let mut node_sock = attach_timed(&bridge, "a", "b", "orb");
        push_sample_inventory(&mut node_sock);
        wait_for_term(&bridge, BridgeScope::SpawnManagedOnly, "orb/t1");
        assert_eq!(
            bridge.list_terminals(BridgeScope::SpawnManagedOnly).len(),
            2
        );
        assert_eq!(bridge.list_terminals(BridgeScope::All).len(), 3);
        let two_s = Duration::from_secs(2);
        assert_eq!(
            bridge
                .snapshot("orb", "ext1", BridgeScope::SpawnManagedOnly, two_s)
                .unwrap_err()
                .status,
            403
        );

        let responder = spawn_snapshot_and_observe_responder(node_sock);
        let snap = bridge
            .snapshot("orb", "t1", BridgeScope::SpawnManagedOnly, two_s)
            .unwrap();
        assert_eq!(snap.raw_vt.as_deref(), Some("hello\x1b[?9001l"));

        let pending = bridge
            .prepare_attach(&req_attach(
                BridgeScope::SpawnManagedOnly,
                BridgeAttachMode::Observe,
                two_s,
            ))
            .unwrap();
        let (gw_admin, mut caller_admin) = UnixStream::pair().unwrap();
        caller_admin.set_read_timeout(Some(two_s)).unwrap();
        bridge.activate_attach(pending, Box::new(gw_admin), Vec::new());

        let (mut hdr, mut vt) = ([0u8; 9], [0u8; 8]);
        caller_admin.read_exact(&mut hdr).unwrap();
        assert_eq!(
            (hdr[4], u32::from_le_bytes(hdr[5..9].try_into().unwrap())),
            (WIRE_DATA, 8)
        );
        caller_admin.read_exact(&mut vt).unwrap();
        assert_eq!(&vt, b"vt-chunk");
        for wire in [
            encode_herdr_wire(WIRE_CREDIT, &8u32.to_le_bytes()).unwrap(),
            encode_herdr_wire(WIRE_DATA, b"injected").unwrap(),
        ] {
            caller_admin.write_all(&wire).unwrap();
        }
        assert!(matches!(caller_admin.read(&mut [0u8; 1]), Ok(0) | Err(_)));
        let mut node_sock = responder.join().unwrap();

        authorized.store(false, Ordering::Release);
        assert!(bridge.list_terminals(BridgeScope::All).is_empty());
        assert_eq!(
            bridge
                .snapshot("orb", "t1", BridgeScope::All, Duration::from_secs(1))
                .unwrap_err()
                .status,
            503
        );
        let _ = node_sock.read(&mut [0u8; 16]);
        bridge.drain(two_s);
    }

    fn assert_concurrent_attach_evict_drain(bridge: &TerminalBridge) {
        let mut keep = Vec::new();
        for idx in 0..8u8 {
            let (gw_s, node_s) = UnixStream::pair().unwrap();
            bridge.attach_node(
                &format!("{:064x}", u64::from(idx / 2) + 10),
                &format!("{:032x}", u64::from(idx) + 1),
                "orb",
                Box::new(gw_s),
                Vec::new(),
            );
            if idx % 2 == 1 {
                keep.push(node_s);
            }
        }
        bridge.evict_node(&format!("{:064x}", 10));
        bridge.drain(Duration::from_secs(2));
        assert!(bridge.list_terminals(BridgeScope::All).is_empty());
    }

    #[test]
    fn bridge_cross_node_spoofing_reconnect_and_concurrent_drain_contract() {
        let bridge = Arc::new(TerminalBridge::new());
        let mut node_orb = attach_timed(&bridge, "a", "b", "orb");
        let mut node_mac = attach_timed(&bridge, "c", "d", "mac24");

        let (id_tx, id_rx) = mpsc::channel::<String>();
        let bridge_mac = Arc::clone(&bridge);
        let mac_t = thread::spawn(move || {
            let req_id = id_rx.recv().unwrap();
            send_bridge_text(&mut node_mac, &rpc_keys_resp(req_id, "forged", 99));
            send_bridge_text(
                &mut node_mac,
                &BridgeFrame::Inventory(TerminalInventoryPush {
                    seq: 1,
                    terminals: vec![sample_terminal("m1", true)],
                }),
            );
            wait_for_term(&bridge_mac, BridgeScope::All, "mac24/m1");
        });
        let bridge_orb = Arc::clone(&bridge);
        let orb_t = thread::spawn(move || {
            let (_, bytes) = read_server_ws_frame(&mut node_orb);
            let BridgeFrame::RpcReq(req) = parse_bridge_frame(&bytes).unwrap() else {
                panic!("expected RpcReq")
            };
            id_tx.send(req.id.clone()).unwrap();
            wait_for_term(&bridge_orb, BridgeScope::All, "mac24/m1");
            send_bridge_text(&mut node_orb, &rpc_keys_resp(req.id, "idle", 7));
        });
        let rpc = bridge
            .rpc(
                "orb",
                "t1",
                BridgeScope::All,
                BridgeRpcCommand::Keys {
                    keys: vec!["Enter".into()],
                },
                Duration::from_secs(3),
            )
            .unwrap();
        assert!(matches!(rpc, BridgeRpcResult::Keys { turn: 7, .. }));
        orb_t.join().unwrap();
        mac_t.join().unwrap();
        assert_guardian_ensure_rpc_contract(&bridge);
        assert_concurrent_attach_evict_drain(&bridge);
    }

    fn assert_guardian_ensure_rpc_contract(bridge: &TerminalBridge) {
        let bad_local = bridge
            .rpc(
                "orb",
                GUARDIAN_RPC_LOCAL,
                BridgeScope::All,
                BridgeRpcCommand::Keys {
                    keys: vec!["Enter".into()],
                },
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(bad_local.status, 400);

        let mut node_n252 = attach_timed(bridge, "e", "f", "n252");
        let n252_t = thread::spawn(move || {
            let (_, bytes) = read_server_ws_frame(&mut node_n252);
            let BridgeFrame::RpcReq(req) = parse_bridge_frame(&bytes).unwrap() else {
                panic!("expected RpcReq");
            };
            assert_eq!(req.local, GUARDIAN_RPC_LOCAL);
            assert!(matches!(req.command, BridgeRpcCommand::EnsureGuardian {}));
            send_bridge_text(
                &mut node_n252,
                &BridgeFrame::RpcResp(BridgeRpcResponse {
                    id: req.id,
                    result: Some(BridgeRpcResult::EnsureGuardian {
                        terminal: "guardian-n252".into(),
                        status: "running".into(),
                        engine: None,
                        model: None,
                        fallback: false,
                        fallback_reason: None,
                    }),
                    error: None,
                }),
            );
        });
        let ensured = bridge
            .rpc(
                "n252",
                GUARDIAN_RPC_LOCAL,
                BridgeScope::All,
                BridgeRpcCommand::EnsureGuardian {},
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(
            ensured,
            BridgeRpcResult::EnsureGuardian {
                terminal: "guardian-n252".into(),
                status: "running".into(),
                engine: None,
                model: None,
                fallback: false,
                fallback_reason: None,
            }
        );
        n252_t.join().unwrap();
    }
}
