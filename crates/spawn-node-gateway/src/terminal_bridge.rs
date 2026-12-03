//! Outbound WebSocket bridge manager (`GET /node/v1/terminal-bridge`) and
//! loopback admin stream relay (`/internal/v1/terminals*`).
//!
//! Each connected `spawn-node` owns one dedicated I/O thread polling the
//! upgraded WebSocket transport, an internal wake pipe, and up to
//! [`MAX_STREAMS_PER_NODE`] active passive-observe relay sockets.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use sha1::{Digest as _, Sha1};
use spawn_core::tui::{DiscoveredTerminal, TerminalOrigin};
use spawn_node_proto::terminal_bridge::{
    BINARY_FRAME_VERSION, BridgeAttachClose, BridgeAttachCredit, BridgeAttachOpen,
    BridgeAttachReady, BridgeFrame, BridgeRpcCommand, BridgeRpcError, BridgeRpcRequest,
    BridgeRpcResult, BridgeScope, BridgeSnapshotRequest, INVENTORY_TTL_SECS, MAX_BRIDGE_WS_PAYLOAD,
    NodeTerminalSummary, RemoteRawSnapshot, WIRE_CLOSE, WIRE_CREDIT, WIRE_DATA, WIRE_RESIZE,
    decode_binary_frame, encode_bridge_frame, is_safe_local_terminal, is_safe_node_name,
    is_safe_stream_id, parse_bridge_frame,
};

use crate::http::BridgeSocket;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const OPCODE_CONT: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

/// Maximum concurrent passive-observe streams allowed on one node connection.
pub const MAX_STREAMS_PER_NODE: usize = 32;

/// Maximum queued bytes buffered for either the node WebSocket or an admin relay stream.
pub const STREAM_OUTBOUND_CAP: usize = 1024 * 1024;

/// Maximum raw HTTP WebSocket read buffer kept before rejecting a stalled peer.
const MAX_WS_RX_BUFFER: usize = 512 * 1024;

/// Maximum herdr 9-byte attach frame payload relayed per message (matches `spawn-host`).
const MAX_HERDR_FRAME_PAYLOAD: usize = 256 * 1024;

const POLL_TICK: Duration = Duration::from_millis(200);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const PING_STALE: Duration = Duration::from_secs(45);

/// Computes the RFC 6455 `Sec-WebSocket-Accept` response value for a valid
/// base64-encoded 16-byte nonce `Sec-WebSocket-Key`.
pub fn ws_accept_key(sec_websocket_key: &str) -> Option<String> {
    let trimmed = sec_websocket_key.trim();
    let decoded = BASE64.decode(trimmed).ok()?;
    if decoded.len() != 16 {
        return None;
    }
    let mut sha = Sha1::new();
    sha.update(trimmed.as_bytes());
    sha.update(WS_GUID.as_bytes());
    Some(BASE64.encode(sha.finalize()))
}

/// Encodes one unmasked RFC 6455 server-to-client frame (`FIN = true`).
fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(len + 10);
    out.push(0x80 | (opcode & 0x0F));
    if len <= 125 {
        out.push(u8::try_from(len).expect("len <= 125 fits u8"));
    } else if u16::try_from(len).is_ok() {
        out.push(126);
        out.extend_from_slice(&(u16::try_from(len).expect("len <= u16::MAX")).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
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

#[derive(Debug)]
struct WsDecoder {
    buf: Vec<u8>,
    frag_opcode: Option<u8>,
    frag_buf: Vec<u8>,
}

impl WsDecoder {
    fn new(leftover: Vec<u8>) -> Self {
        Self {
            buf: leftover,
            frag_opcode: None,
            frag_buf: Vec::new(),
        }
    }

    fn push_bytes(&mut self, data: &[u8]) -> Result<(), &'static str> {
        if self.buf.len().saturating_add(data.len()) > MAX_WS_RX_BUFFER {
            return Err("websocket rx buffer overflow");
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn next_message(&mut self) -> Result<Option<WsClientMessage>, &'static str> {
        loop {
            if self.buf.len() < 2 {
                return Ok(None);
            }
            let b0 = self.buf[0];
            let b1 = self.buf[1];
            if (b0 & 0x70) != 0 {
                return Err("unsupported websocket RSV bits");
            }
            let fin = (b0 & 0x80) != 0;
            let opcode = b0 & 0x0F;
            let masked = (b1 & 0x80) != 0;
            if !masked {
                return Err("client websocket frame must be masked");
            }
            let len_code = b1 & 0x7F;
            let (payload_len, mut pos): (usize, usize) = match len_code {
                0..=125 => (usize::from(len_code), 2),
                126 => {
                    if self.buf.len() < 4 {
                        return Ok(None);
                    }
                    let n = u16::from_be_bytes([self.buf[2], self.buf[3]]);
                    (usize::from(n), 4)
                }
                _ => {
                    if self.buf.len() < 10 {
                        return Ok(None);
                    }
                    let n = u64::from_be_bytes(self.buf[2..10].try_into().expect("8-byte length"));
                    let n_usize = usize::try_from(n).map_err(|_| "frame length overflow")?;
                    (n_usize, 10)
                }
            };
            let is_control = matches!(opcode, OPCODE_CLOSE | OPCODE_PING | OPCODE_PONG);
            if is_control {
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
            if self.buf.len() < needed {
                return Ok(None);
            }
            let mask = [
                self.buf[pos],
                self.buf[pos + 1],
                self.buf[pos + 2],
                self.buf[pos + 3],
            ];
            pos += 4;
            let mut payload = self.buf[pos..pos + payload_len].to_vec();
            for (idx, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[idx % 4];
            }
            self.buf.drain(..needed);

            match opcode {
                OPCODE_CLOSE => return Ok(Some(WsClientMessage::Close)),
                OPCODE_PING => return Ok(Some(WsClientMessage::Ping(payload))),
                OPCODE_PONG => return Ok(Some(WsClientMessage::Pong(payload))),
                OPCODE_TEXT | OPCODE_BINARY => {
                    if self.frag_opcode.is_some() {
                        return Err("interleaved non-control frame during fragmentation");
                    }
                    if fin {
                        return Ok(Some(if opcode == OPCODE_TEXT {
                            WsClientMessage::Text(payload)
                        } else {
                            WsClientMessage::Binary(payload)
                        }));
                    }
                    self.frag_opcode = Some(opcode);
                    self.frag_buf = payload;
                }
                OPCODE_CONT => {
                    let Some(first_op) = self.frag_opcode else {
                        return Err("unexpected continuation frame");
                    };
                    if self.frag_buf.len().saturating_add(payload.len()) > MAX_BRIDGE_WS_PAYLOAD {
                        return Err("fragmented websocket message exceeds cap");
                    }
                    self.frag_buf.extend_from_slice(&payload);
                    if fin {
                        let complete = std::mem::take(&mut self.frag_buf);
                        self.frag_opcode = None;
                        return Ok(Some(if first_op == OPCODE_TEXT {
                            WsClientMessage::Text(complete)
                        } else {
                            WsClientMessage::Binary(complete)
                        }));
                    }
                }
                _ => return Err("unsupported websocket opcode"),
            }
        }
    }
}

/// Encodes one 9-byte `herdr-core` wire frame on channel 1 for loopback admin relay.
fn encode_herdr_wire(wire_type: u8, payload: &[u8]) -> Option<Vec<u8>> {
    let len = u32::try_from(payload.len()).ok()?;
    let mut out = Vec::with_capacity(9 + payload.len());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.push(wire_type);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Some(out)
}

/// Handle returned by [`TerminalBridge::prepare_attach`] before writing HTTP
/// `101 Switching Protocols`.
///
/// Dropping this handle without calling [`TerminalBridge::activate_attach`]
/// automatically cancels the opened remote attach stream on the node.
pub struct PendingAttach {
    inner: Arc<BridgeInner>,
    node_name: String,
    session_id: u64,
    stream_id: String,
    /// Whether `herdr-core` emits `WIRE_RESIZE` frames for this passive observe stream.
    pub resize_notifications: bool,
    armed: bool,
}

impl PendingAttach {
    /// Returns the correlated stream identifier on the node bridge.
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }
}

impl Drop for PendingAttach {
    fn drop(&mut self) {
        if self.armed {
            self.inner.cancel_stream(
                &self.node_name,
                self.session_id,
                self.stream_id.clone(),
                "admin handshake aborted before upgrade",
            );
        }
    }
}

#[derive(Debug)]
enum WaiterAnswer {
    Snapshot(Result<Box<RemoteRawSnapshot>, BridgeRpcError>),
    Rpc(Result<BridgeRpcResult, BridgeRpcError>),
    Attach(Result<BridgeAttachReady, BridgeRpcError>),
}

enum SessionCmd {
    SendFrame(BridgeFrame),
    ActivateStream {
        stream_id: String,
        sock: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
    },
    CancelStream {
        stream_id: String,
        reason: String,
    },
    Shutdown,
}

struct NodeSession {
    session_id: u64,
    node_id: String,
    node_name: String,
    cmd_tx: mpsc::Sender<SessionCmd>,
    wake_tx: Mutex<UnixStream>,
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
}

struct InventoryEntry {
    session_id: u64,
    updated_at: Instant,
    terminals: Vec<NodeTerminalSummary>,
}

struct BridgeInner {
    next_id: AtomicU64,
    draining: AtomicBool,
    sessions_by_name: Mutex<HashMap<String, Arc<NodeSession>>>,
    name_by_node_id: Mutex<HashMap<String, String>>,
    inventories: Mutex<HashMap<String, InventoryEntry>>,
    last_upgrade_seq: Mutex<HashMap<String, (String, u64)>>,
    waiters: Mutex<HashMap<String, mpsc::Sender<WaiterAnswer>>>,
    threads: Mutex<Vec<(u64, JoinHandle<()>)>>,
}

impl BridgeInner {
    fn next_ident(&self, prefix: &str) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}{seq}")
    }

    fn current_session(&self, node_name: &str) -> Option<Arc<NodeSession>> {
        self.sessions_by_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(node_name)
            .cloned()
    }

    fn cancel_stream(&self, node_name: &str, session_id: u64, stream_id: String, reason: &str) {
        if let Some(session) = self.current_session(node_name)
            && session.session_id == session_id
        {
            let _ = session.send_cmd(SessionCmd::CancelStream {
                stream_id,
                reason: reason.to_string(),
            });
        }
    }

    fn fail_waiter(&self, id: &str, err: BridgeRpcError) {
        if let Some(tx) = self
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
        {
            let _ = tx.send(WaiterAnswer::Rpc(Err(err)));
        }
    }

    fn cleanup_session(&self, node_id: &str, node_name: &str, session_id: u64) {
        {
            let mut sessions = self
                .sessions_by_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if sessions
                .get(node_name)
                .is_some_and(|cur| cur.session_id == session_id)
            {
                sessions.remove(node_name);
            }
        }
        {
            let mut by_id = self
                .name_by_node_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if by_id.get(node_id).is_some_and(|n| n == node_name) {
                let still_has_session = self
                    .sessions_by_name
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .contains_key(node_name);
                if !still_has_session {
                    by_id.remove(node_id);
                }
            }
        }
        {
            let mut inv = self
                .inventories
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if inv
                .get(node_name)
                .is_some_and(|entry| entry.session_id == session_id)
            {
                inv.remove(node_name);
            }
        }
    }
}

/// Shared terminal bridge coordinating live outbound `spawn-node` WebSocket
/// sessions with loopback admin HTTP/upgrade handlers.
pub struct TerminalBridge {
    inner: Arc<BridgeInner>,
}

impl std::fmt::Debug for TerminalBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .inner
            .sessions_by_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("TerminalBridge")
            .field("connected_nodes", &count)
            .finish()
    }
}

impl Default for TerminalBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalBridge {
    /// Creates an empty terminal bridge manager.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BridgeInner {
                next_id: AtomicU64::new(1),
                draining: AtomicBool::new(false),
                sessions_by_name: Mutex::new(HashMap::new()),
                name_by_node_id: Mutex::new(HashMap::new()),
                inventories: Mutex::new(HashMap::new()),
                last_upgrade_seq: Mutex::new(HashMap::new()),
                waiters: Mutex::new(HashMap::new()),
                threads: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Checks and advances the highest accepted upgrade `seq` for `(node_id, boot_id)`
    /// to prevent signature replay within the clock skew window.
    pub fn admit_upgrade_seq(&self, node_id: &str, boot_id: &str, seq: u64) -> bool {
        let mut guard = self
            .inner
            .last_upgrade_seq
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((prev_boot, prev_seq)) = guard.get(node_id)
            && prev_boot == boot_id
            && seq <= *prev_seq
        {
            return false;
        }
        guard.insert(node_id.to_string(), (boot_id.to_string(), seq));
        true
    }

    /// Accepts a freshly upgraded `GET /node/v1/terminal-bridge` WebSocket
    /// transport for `(node_id, node_name)` and spawns its dedicated poll thread.
    pub fn attach_node(
        &self,
        node_id: &str,
        node_name: &str,
        socket: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
    ) {
        if self.inner.draining.load(Ordering::Relaxed) || !is_safe_node_name(node_name) {
            let _ = socket.shutdown_both();
            return;
        }
        let session_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let Ok((wake_tx, wake_rx)) = UnixStream::pair() else {
            let _ = socket.shutdown_both();
            return;
        };
        if wake_tx.set_nonblocking(true).is_err()
            || wake_rx.set_nonblocking(true).is_err()
            || socket.set_nonblocking(true).is_err()
        {
            let _ = socket.shutdown_both();
            return;
        }
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let session = Arc::new(NodeSession {
            session_id,
            node_id: node_id.to_string(),
            node_name: node_name.to_string(),
            cmd_tx,
            wake_tx: Mutex::new(wake_tx),
            stop: AtomicBool::new(false),
        });

        let previous = {
            let mut by_id = self
                .inner
                .name_by_node_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let old_name = by_id.insert(node_id.to_string(), node_name.to_string());
            let mut by_name = self
                .inner
                .sessions_by_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut prev = by_name.insert(node_name.to_string(), Arc::clone(&session));
            if prev.is_none()
                && let Some(prev_name) = old_name
                && prev_name != node_name
            {
                prev = by_name.remove(&prev_name);
            }
            prev
        };
        if let Some(old) = previous {
            old.stop.store(true, Ordering::Relaxed);
            old.send_cmd(SessionCmd::Shutdown);
        }

        let inner = Arc::clone(&self.inner);
        let thread_session = Arc::clone(&session);
        match thread::Builder::new()
            .name(format!("bridge-{node_name}"))
            .spawn(move || {
                run_node_session(&inner, &thread_session, socket, leftover, wake_rx, &cmd_rx);
            }) {
            Ok(handle) => {
                let mut threads = self
                    .inner
                    .threads
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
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

    /// Evicts any live bridge session belonging to `node_id` (e.g. on ledger
    /// `unknown_node` or `revoked` refusal).
    pub fn evict_node(&self, node_id: &str) {
        self.inner
            .last_upgrade_seq
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(node_id);
        let evicted = {
            let mut by_id = self
                .inner
                .name_by_node_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(node_name) = by_id.remove(node_id) else {
                return;
            };
            self.inner
                .inventories
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&node_name);
            self.inner
                .sessions_by_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&node_name)
        };
        if let Some(session) = evicted {
            session.stop.store(true, Ordering::Relaxed);
            session.send_cmd(SessionCmd::Shutdown);
        }
    }

    /// Shuts down all active node bridge sessions and joins their threads within `timeout`.
    pub fn drain(&self, timeout: Duration) {
        self.inner.draining.store(true, Ordering::Relaxed);
        let sessions: Vec<Arc<NodeSession>> = {
            let mut map = self
                .inner
                .sessions_by_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let drained: Vec<_> = map.values().cloned().collect();
            map.clear();
            self.inner
                .name_by_node_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            self.inner
                .inventories
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            self.inner
                .last_upgrade_seq
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            drained
        };
        for session in sessions {
            session.stop.store(true, Ordering::Relaxed);
            session.send_cmd(SessionCmd::Shutdown);
        }
        {
            let mut waiters = self
                .inner
                .waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            waiters.clear();
        }
        let deadline = Instant::now() + timeout;
        loop {
            let mut handles = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let still_running = handles.iter().any(|(_, h)| !h.is_finished());
            if !still_running {
                for (_, handle) in handles.drain(..) {
                    let _ = handle.join();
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

    /// Returns currently connected non-stale remote terminals under `scope`,
    /// authoritatively stamped with each node's authenticated `<node>/<local>`.
    pub fn list_terminals(&self, scope: BridgeScope) -> Vec<DiscoveredTerminal> {
        let max_age = Duration::from_secs(INVENTORY_TTL_SECS);
        let connected: HashMap<String, u64> = self
            .inner
            .sessions_by_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(name, sess)| (name.clone(), sess.session_id))
            .collect();
        let inv = self
            .inner
            .inventories
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::new();
        for (node_name, entry) in inv.iter() {
            if connected.get(node_name) != Some(&entry.session_id)
                || entry.updated_at.elapsed() > max_age
            {
                continue;
            }
            for item in &entry.terminals {
                if scope == BridgeScope::SpawnManagedOnly
                    && !matches!(item.origin, TerminalOrigin::SpawnManaged { .. })
                {
                    continue;
                }
                out.push(item.to_discovered(node_name));
            }
        }
        out.sort_by(|a, b| a.address.cmp(&b.address));
        out
    }

    /// Enforces cached `SpawnManagedOnly` inventory guard early if known before RPC.
    fn precheck_scope(
        &self,
        node_name: &str,
        local: &str,
        scope: BridgeScope,
    ) -> Result<(), BridgeRpcError> {
        if scope == BridgeScope::All {
            return Ok(());
        }
        let max_age = Duration::from_secs(INVENTORY_TTL_SECS);
        let inv = self
            .inner
            .inventories
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = inv.get(node_name)
            && entry.updated_at.elapsed() <= max_age
            && let Some(found) = entry.terminals.iter().find(|t| t.local == local)
            && !matches!(found.origin, TerminalOrigin::SpawnManaged { .. })
        {
            return Err(BridgeRpcError {
                status: 403,
                kind: "forbidden_external".to_string(),
                message: format!(
                    "forbidden: read-only viewer cannot access external terminal {node_name}/{local}"
                ),
            });
        }
        Ok(())
    }

    fn dispatch_request(
        &self,
        node_name: &str,
        id: &str,
        frame: BridgeFrame,
        timeout: Duration,
    ) -> Result<WaiterAnswer, BridgeRpcError> {
        if !is_safe_node_name(node_name) {
            return Err(BridgeRpcError {
                status: 400,
                kind: "invalid_params".to_string(),
                message: "invalid node name".to_string(),
            });
        }
        let Some(session) = self.inner.current_session(node_name) else {
            return Err(BridgeRpcError {
                status: 503,
                kind: "unavailable".to_string(),
                message: format!("node {node_name} is not connected to terminal bridge"),
            });
        };
        let (tx, rx) = mpsc::channel();
        {
            let mut waiters = self
                .inner
                .waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if waiters.len() >= 1024 {
                return Err(BridgeRpcError {
                    status: 503,
                    kind: "busy".to_string(),
                    message: "bridge request waiter capacity exceeded".to_string(),
                });
            }
            waiters.insert(id.to_string(), tx);
        }
        if !session.send_cmd(SessionCmd::SendFrame(frame)) {
            self.inner
                .waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(id);
            return Err(BridgeRpcError {
                status: 503,
                kind: "unavailable".to_string(),
                message: format!("node {node_name} bridge session closed"),
            });
        }
        if let Ok(answer) = rx.recv_timeout(timeout) {
            Ok(answer)
        } else {
            self.inner
                .waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(id);
            Err(BridgeRpcError {
                status: 504,
                kind: "timed_out".to_string(),
                message: format!("node {node_name} bridge request timed out"),
            })
        }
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
            return Err(BridgeRpcError {
                status: 400,
                kind: "invalid_params".to_string(),
                message: "invalid local terminal name".to_string(),
            });
        }
        self.precheck_scope(node_name, local, scope)?;
        let id = self.inner.next_ident("snap_");
        let frame = BridgeFrame::SnapshotReq(BridgeSnapshotRequest {
            id: id.clone(),
            local: local.to_string(),
            scope,
        });
        match self.dispatch_request(node_name, &id, frame, timeout)? {
            WaiterAnswer::Snapshot(res) => res.map(|boxed| *boxed),
            WaiterAnswer::Rpc(Err(err)) | WaiterAnswer::Attach(Err(err)) => Err(err),
            _ => Err(BridgeRpcError {
                status: 502,
                kind: "internal".to_string(),
                message: "mismatched snapshot response type".to_string(),
            }),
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
        if !is_safe_local_terminal(local) || command.validate().is_err() {
            return Err(BridgeRpcError {
                status: 400,
                kind: "invalid_params".to_string(),
                message: "invalid remote rpc request".to_string(),
            });
        }
        self.precheck_scope(node_name, local, scope)?;
        let id = self.inner.next_ident("rpc_");
        let frame = BridgeFrame::RpcReq(BridgeRpcRequest {
            id: id.clone(),
            local: local.to_string(),
            scope,
            command,
        });
        match self.dispatch_request(node_name, &id, frame, timeout)? {
            WaiterAnswer::Rpc(res) => res,
            WaiterAnswer::Snapshot(Err(err)) | WaiterAnswer::Attach(Err(err)) => Err(err),
            _ => Err(BridgeRpcError {
                status: 502,
                kind: "internal".to_string(),
                message: "mismatched rpc response type".to_string(),
            }),
        }
    }

    /// Opens and verifies a passive `observe: true` remote attach stream BEFORE
    /// writing HTTP `101 Switching Protocols` to the admin caller.
    pub fn prepare_attach(
        &self,
        node_name: &str,
        local: &str,
        scope: BridgeScope,
        cols: u16,
        rows: u16,
        timeout: Duration,
    ) -> Result<PendingAttach, BridgeRpcError> {
        if !is_safe_node_name(node_name) || !is_safe_local_terminal(local) {
            return Err(BridgeRpcError {
                status: 400,
                kind: "invalid_params".to_string(),
                message: "invalid attach address".to_string(),
            });
        }
        self.precheck_scope(node_name, local, scope)?;
        let Some(session) = self.inner.current_session(node_name) else {
            return Err(BridgeRpcError {
                status: 503,
                kind: "unavailable".to_string(),
                message: format!("node {node_name} is not connected to terminal bridge"),
            });
        };
        let stream_id = self.inner.next_ident("att_");
        let frame = BridgeFrame::AttachOpen(BridgeAttachOpen {
            stream_id: stream_id.clone(),
            local: local.to_string(),
            scope,
            cols,
            rows,
        });
        let answer = self.dispatch_request(node_name, &stream_id, frame, timeout)?;
        let ready = match answer {
            WaiterAnswer::Attach(res) => res?,
            WaiterAnswer::Rpc(Err(err)) | WaiterAnswer::Snapshot(Err(err)) => return Err(err),
            _ => {
                return Err(BridgeRpcError {
                    status: 502,
                    kind: "internal".to_string(),
                    message: "mismatched attach_ready response".to_string(),
                });
            }
        };
        if let Some(err) = ready.error {
            return Err(err);
        }
        Ok(PendingAttach {
            inner: Arc::clone(&self.inner),
            node_name: node_name.to_string(),
            session_id: session.session_id,
            stream_id,
            resize_notifications: ready.resize_notifications,
            armed: true,
        })
    }

    /// Binds an upgraded admin relay socket to an already-prepared remote attach
    /// stream so it enters the node session's poll loop.
    pub fn activate_attach(
        &self,
        mut pending: PendingAttach,
        socket: Box<dyn BridgeSocket>,
        leftover: Vec<u8>,
    ) {
        pending.armed = false;
        let stream_id = pending.stream_id.clone();
        if socket.set_nonblocking(true).is_err() {
            let _ = socket.shutdown_both();
            self.inner.cancel_stream(
                &pending.node_name,
                pending.session_id,
                stream_id,
                "failed to set admin relay non-blocking",
            );
            return;
        }
        if let Some(session) = self.inner.current_session(&pending.node_name)
            && session.session_id == pending.session_id
            && session.send_cmd(SessionCmd::ActivateStream {
                stream_id: stream_id.clone(),
                sock: socket,
                leftover,
            })
        {
            return;
        }
        self.inner.cancel_stream(
            &pending.node_name,
            pending.session_id,
            stream_id,
            "node bridge session unavailable",
        );
    }
}

struct RelayStream {
    sock: Box<dyn BridgeSocket>,
    admin_rx: Vec<u8>,
    admin_tx: VecDeque<u8>,
    close_after_flush: bool,
}

impl RelayStream {
    fn queue_herdr_frame(&mut self, wire_type: u8, payload: &[u8]) -> bool {
        let Some(frame) = encode_herdr_wire(wire_type, payload) else {
            return false;
        };
        if self.admin_tx.len().saturating_add(frame.len()) > STREAM_OUTBOUND_CAP {
            return false;
        }
        self.admin_tx.extend(frame);
        if wire_type == WIRE_CLOSE {
            self.close_after_flush = true;
        }
        true
    }
}

struct NodeLoopState {
    inner: Arc<BridgeInner>,
    session: Arc<NodeSession>,
    ws_sock: Box<dyn BridgeSocket>,
    ws_rx: WsDecoder,
    ws_tx: VecDeque<u8>,
    streams: HashMap<String, RelayStream>,
    /// Frames arriving between `AttachOpen`/`AttachReady` and `ActivateStream`
    /// (such as initial `first_paint` bytes sent right after `AttachReady`).
    pending_streams: HashMap<String, Vec<(u8, Vec<u8>)>>,
    last_rx: Instant,
    last_ping: Instant,
    close_sent: bool,
}

impl NodeLoopState {
    fn enqueue_ws_frame(&mut self, opcode: u8, payload: &[u8]) {
        let encoded = encode_ws_frame(opcode, payload);
        if self.ws_tx.len().saturating_add(encoded.len()) <= STREAM_OUTBOUND_CAP {
            self.ws_tx.extend(encoded);
        } else {
            self.session.stop.store(true, Ordering::Relaxed);
        }
    }

    fn enqueue_bridge_json(&mut self, frame: &BridgeFrame) {
        if let Ok(bytes) = encode_bridge_frame(frame) {
            self.enqueue_ws_frame(OPCODE_TEXT, &bytes);
        }
    }

    fn flush_ws(&mut self) -> bool {
        while !self.ws_tx.is_empty() {
            let (slice, _) = self.ws_tx.as_slices();
            match self.ws_sock.write(slice) {
                Ok(0) => return false,
                Ok(n) => {
                    self.ws_tx.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            }
        }
        true
    }

    fn read_ws(&mut self) -> bool {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match self.ws_sock.read(&mut buf) {
                Ok(0) => return false,
                Ok(n) => {
                    self.last_rx = Instant::now();
                    if self.ws_rx.push_bytes(&buf[..n]).is_err() {
                        return false;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            }
        }
        true
    }

    fn drain_ws_messages(&mut self) -> bool {
        loop {
            match self.ws_rx.next_message() {
                Ok(Some(WsClientMessage::Ping(payload))) => {
                    self.enqueue_ws_frame(OPCODE_PONG, &payload);
                }
                Ok(Some(WsClientMessage::Pong(_))) => {
                    self.last_rx = Instant::now();
                }
                Ok(Some(WsClientMessage::Close)) => {
                    if !self.close_sent {
                        self.close_sent = true;
                        self.enqueue_ws_frame(OPCODE_CLOSE, &1000u16.to_be_bytes());
                        let _ = self.flush_ws();
                    }
                    return false;
                }
                Ok(Some(WsClientMessage::Text(bytes))) => {
                    if !self.handle_text_frame(&bytes) {
                        return false;
                    }
                }
                Ok(Some(WsClientMessage::Binary(bytes))) => {
                    self.handle_binary_frame(&bytes);
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }

    fn send_waiter(&self, id: &str, answer: WaiterAnswer) {
        if let Some(tx) = self
            .inner
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id)
        {
            let _ = tx.send(answer);
        }
    }

    fn handle_attach_ready(&mut self, ready: BridgeAttachReady) {
        let is_ok = ready.error.is_none();
        let stream_id = ready.stream_id.clone();
        if let Some(tx) = self
            .inner
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ready.stream_id)
        {
            if !is_ok {
                self.pending_streams.remove(&stream_id);
            }
            let _ = tx.send(WaiterAnswer::Attach(Ok(ready)));
        } else {
            self.pending_streams.remove(&stream_id);
            if is_ok {
                // Caller already timed out before AttachReady arrived: close stream on node.
                self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                    stream_id,
                    reason: "caller timed out".to_string(),
                }));
            }
        }
    }

    fn handle_text_frame(&mut self, bytes: &[u8]) -> bool {
        let Ok(frame) = parse_bridge_frame(bytes) else {
            return false;
        };
        match frame {
            BridgeFrame::Inventory(push) => {
                let mut inv = self
                    .inner
                    .inventories
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                inv.insert(
                    self.session.node_name.clone(),
                    InventoryEntry {
                        session_id: self.session.session_id,
                        updated_at: Instant::now(),
                        terminals: push.terminals,
                    },
                );
            }
            BridgeFrame::SnapshotResp(resp) => {
                let res = match (resp.snapshot, resp.error) {
                    (Some(s), None) => Ok(Box::new(s)),
                    (None, Some(e)) => Err(e),
                    _ => Err(BridgeRpcError {
                        status: 502,
                        kind: "internal".to_string(),
                        message: "malformed snapshot response".to_string(),
                    }),
                };
                self.send_waiter(&resp.id, WaiterAnswer::Snapshot(res));
            }
            BridgeFrame::RpcResp(resp) => {
                let res = match (resp.result, resp.error) {
                    (Some(r), None) => Ok(r),
                    (None, Some(e)) => Err(e),
                    _ => Err(BridgeRpcError {
                        status: 502,
                        kind: "internal".to_string(),
                        message: "malformed rpc response".to_string(),
                    }),
                };
                self.send_waiter(&resp.id, WaiterAnswer::Rpc(res));
            }
            BridgeFrame::AttachReady(ready) => self.handle_attach_ready(ready),
            BridgeFrame::AttachClose(close) => {
                if let Some(stream) = self.streams.get_mut(&close.stream_id) {
                    if !stream.queue_herdr_frame(WIRE_CLOSE, close.reason.as_bytes()) {
                        self.streams.remove(&close.stream_id);
                    }
                } else if let Some(pending) = self.pending_streams.get_mut(&close.stream_id) {
                    pending.push((WIRE_CLOSE, close.reason.into_bytes()));
                }
            }
            BridgeFrame::Ping { ts_ms } => {
                self.enqueue_bridge_json(&BridgeFrame::Pong { ts_ms });
            }
            BridgeFrame::Pong { .. } => {}
            BridgeFrame::SnapshotReq(_)
            | BridgeFrame::RpcReq(_)
            | BridgeFrame::AttachOpen(_)
            | BridgeFrame::AttachCredit(_) => return false,
        }
        true
    }

    fn handle_binary_frame(&mut self, bytes: &[u8]) {
        let Ok(decoded) = decode_binary_frame(bytes) else {
            return;
        };
        let stream_id = decoded.stream_id.to_string();
        if !matches!(decoded.wire_type, WIRE_DATA | WIRE_RESIZE | WIRE_CLOSE) {
            return;
        }
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            if !stream.queue_herdr_frame(decoded.wire_type, decoded.payload) {
                self.streams.remove(&stream_id);
                self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                    stream_id,
                    reason: "relay backpressure exceeded".to_string(),
                }));
            }
        } else if let Some(pending) = self.pending_streams.get_mut(&stream_id) {
            let queued_bytes: usize = pending.iter().map(|(_, p)| p.len() + 9).sum();
            if queued_bytes.saturating_add(decoded.payload.len() + 9) <= STREAM_OUTBOUND_CAP {
                pending.push((decoded.wire_type, decoded.payload.to_vec()));
            } else {
                self.pending_streams.remove(&stream_id);
                self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                    stream_id,
                    reason: "pending relay buffer exceeded".to_string(),
                }));
            }
        }
    }

    fn drain_cmds(&mut self, cmd_rx: &mpsc::Receiver<SessionCmd>, wake_rx: &mut UnixStream) {
        let mut scratch = [0u8; 64];
        loop {
            match wake_rx.read(&mut scratch) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                SessionCmd::SendFrame(frame) => {
                    if let BridgeFrame::SnapshotReq(ref req) = frame
                        && !is_safe_stream_id(&req.id)
                    {
                        self.inner.fail_waiter(
                            &req.id,
                            BridgeRpcError {
                                status: 400,
                                kind: "invalid_params".to_string(),
                                message: "invalid request id".to_string(),
                            },
                        );
                        continue;
                    }
                    if let BridgeFrame::AttachOpen(ref open) = frame
                        && self
                            .streams
                            .len()
                            .saturating_add(self.pending_streams.len())
                            < MAX_STREAMS_PER_NODE
                    {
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
                } => {
                    let buffered = self.pending_streams.remove(&stream_id).unwrap_or_default();
                    if self.streams.len() >= MAX_STREAMS_PER_NODE {
                        let _ = sock.shutdown_both();
                        self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                            stream_id,
                            reason: "max concurrent streams exceeded".to_string(),
                        }));
                        continue;
                    }
                    let mut stream = RelayStream {
                        sock,
                        admin_rx: leftover,
                        admin_tx: VecDeque::new(),
                        close_after_flush: false,
                    };
                    let mut overflow = false;
                    for (wire_type, payload) in buffered {
                        if !stream.queue_herdr_frame(wire_type, &payload) {
                            overflow = true;
                            break;
                        }
                    }
                    if overflow {
                        let _ = stream.sock.shutdown_both();
                        self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                            stream_id,
                            reason: "pending relay buffer overflow".to_string(),
                        }));
                    } else if let Some(err) = self.process_admin_rx(&stream_id, &mut stream) {
                        let _ = stream.sock.shutdown_both();
                        self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                            stream_id,
                            reason: err,
                        }));
                    } else {
                        self.streams.insert(stream_id, stream);
                    }
                }
                SessionCmd::CancelStream { stream_id, reason } => {
                    self.pending_streams.remove(&stream_id);
                    if let Some(stream) = self.streams.remove(&stream_id) {
                        let _ = stream.sock.shutdown_both();
                    }
                    self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                        stream_id,
                        reason,
                    }));
                }
                SessionCmd::Shutdown => {
                    self.session.stop.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    fn process_admin_rx(&mut self, stream_id: &str, stream: &mut RelayStream) -> Option<String> {
        while stream.admin_rx.len() >= 9 {
            let chan = u32::from_le_bytes(stream.admin_rx[0..4].try_into().expect("4"));
            let wire_type = stream.admin_rx[4];
            let len = usize::try_from(u32::from_le_bytes(
                stream.admin_rx[5..9].try_into().expect("4"),
            ))
            .ok()?;
            if chan != 1 || len > MAX_HERDR_FRAME_PAYLOAD {
                return Some("invalid admin relay frame".to_string());
            }
            if stream.admin_rx.len() < 9 + len {
                break;
            }
            let payload = stream.admin_rx[9..9 + len].to_vec();
            stream.admin_rx.drain(..9 + len);
            match wire_type {
                WIRE_CREDIT => {
                    if payload.len() != 4 {
                        return Some("invalid admin credit frame".to_string());
                    }
                    let credit = u32::from_le_bytes(payload.try_into().expect("4"));
                    if credit > 0 {
                        self.enqueue_bridge_json(&BridgeFrame::AttachCredit(BridgeAttachCredit {
                            stream_id: stream_id.to_string(),
                            bytes: credit,
                        }));
                    }
                }
                WIRE_CLOSE => {
                    let reason = String::from_utf8_lossy(&payload).into_owned();
                    return Some(reason);
                }
                _ => return Some("unsupported upstream frame from admin relay".to_string()),
            }
        }
        None
    }

    fn pump_streams(&mut self, ready_ids: &[String]) {
        for stream_id in ready_ids {
            let mut close_reason: Option<String> = None;
            let mut remove_clean = false;
            let mut read_eof = false;
            if let Some(stream) = self.streams.get_mut(stream_id) {
                while !stream.admin_tx.is_empty() {
                    let (slice, _) = stream.admin_tx.as_slices();
                    match stream.sock.write(slice) {
                        Ok(0) => {
                            close_reason = Some("admin relay closed".to_string());
                            break;
                        }
                        Ok(n) => {
                            stream.admin_tx.drain(..n);
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            close_reason = Some("admin relay write failed".to_string());
                            break;
                        }
                    }
                }
                if close_reason.is_none() && stream.close_after_flush && stream.admin_tx.is_empty()
                {
                    let _ = stream.sock.shutdown_write();
                    remove_clean = true;
                }
                if close_reason.is_none() && !remove_clean {
                    let mut buf = [0u8; 4096];
                    loop {
                        match stream.sock.read(&mut buf) {
                            Ok(0) => {
                                read_eof = true;
                                break;
                            }
                            Ok(n) => {
                                if stream.admin_rx.len().saturating_add(n) > MAX_BRIDGE_WS_PAYLOAD {
                                    close_reason = Some("admin rx cap exceeded".to_string());
                                    break;
                                }
                                stream.admin_rx.extend_from_slice(&buf[..n]);
                            }
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                close_reason = Some("admin relay read error".to_string());
                                break;
                            }
                        }
                    }
                }
            }
            if close_reason.is_none() && !remove_clean {
                let mut temp = self.streams.remove(stream_id);
                if let Some(ref mut s) = temp {
                    close_reason = self.process_admin_rx(stream_id, s);
                    if close_reason.is_none() && read_eof {
                        close_reason = Some("admin observer closed".to_string());
                    }
                    if close_reason.is_none() {
                        self.streams.insert(stream_id.clone(), temp.expect("some"));
                    } else {
                        let _ = s.sock.shutdown_both();
                    }
                }
            } else if remove_clean {
                self.streams.remove(stream_id);
            }
            if let Some(reason) = close_reason {
                if let Some(stream) = self.streams.remove(stream_id) {
                    let _ = stream.sock.shutdown_both();
                }
                self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                    stream_id: stream_id.clone(),
                    reason: reason.chars().take(200).collect(),
                }));
            }
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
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
        ws_tx: VecDeque::new(),
        streams: HashMap::new(),
        pending_streams: HashMap::new(),
        last_rx: Instant::now(),
        last_ping: Instant::now(),
        close_sent: false,
    };

    if state.drain_ws_messages() {
        while !state.session.stop.load(Ordering::Relaxed)
            && !state.inner.draining.load(Ordering::Relaxed)
        {
            state.drain_cmds(cmd_rx, &mut wake_rx);
            if state.session.stop.load(Ordering::Relaxed)
                || state.inner.draining.load(Ordering::Relaxed)
            {
                break;
            }
            if state.last_rx.elapsed() >= PING_STALE {
                break;
            }
            if state.last_ping.elapsed() >= PING_INTERVAL {
                state.last_ping = Instant::now();
                state.enqueue_bridge_json(&BridgeFrame::Ping {
                    ts_ms: now_epoch_ms(),
                });
            }
            if !state.flush_ws() {
                break;
            }

            let stream_ids: Vec<String> = state.streams.keys().cloned().collect();
            let ws_flags = PollFlags::IN
                | if state.ws_tx.is_empty() {
                    PollFlags::empty()
                } else {
                    PollFlags::OUT
                };
            {
                let mut fds = Vec::with_capacity(2 + stream_ids.len());
                fds.push(PollFd::new(&state.ws_sock, ws_flags));
                fds.push(PollFd::new(&wake_rx, PollFlags::IN));
                for id in &stream_ids {
                    if let Some(stream) = state.streams.get(id) {
                        let flags = PollFlags::IN
                            | if stream.admin_tx.is_empty() {
                                PollFlags::empty()
                            } else {
                                PollFlags::OUT
                            };
                        fds.push(PollFd::new(&stream.sock, flags));
                    }
                }
                let _ = poll(
                    &mut fds,
                    Some(&Timespec::try_from(POLL_TICK).expect("200ms")),
                );
            }

            if !state.read_ws() || !state.drain_ws_messages() {
                break;
            }
            if !stream_ids.is_empty() {
                state.pump_streams(&stream_ids);
            }
            if !state.flush_ws() {
                break;
            }
        }
    }

    if !state.close_sent {
        state.enqueue_ws_frame(OPCODE_CLOSE, &1001u16.to_be_bytes());
        let _ = state.flush_ws();
    }
    let _ = state.ws_sock.shutdown_both();
    for (_, stream) in state.streams.drain() {
        let _ = stream.sock.shutdown_both();
    }
    inner.cleanup_session(&session.node_id, &session.node_name, session.session_id);
}

/// Ensures our wire encoder binary frame version constant stays referenced cleanly.
#[allow(dead_code)]
const fn _binary_version_guard() -> u8 {
    BINARY_FRAME_VERSION
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use spawn_core::port::AgentStatus;
    use spawn_core::tui::TerminalLiveState;
    use spawn_node_proto::terminal_bridge::{TerminalInventoryPush, encode_binary_frame};

    use super::*;

    fn mask_client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let len = payload.len();
        let mut out = Vec::with_capacity(len + 14);
        out.push(0x80 | opcode);
        if len <= 125 {
            out.push(0x80 | u8::try_from(len).unwrap());
        } else if u16::try_from(len).is_ok() {
            out.push(0x80 | 0x7e);
            out.extend_from_slice(&(u16::try_from(len).unwrap()).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        out.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            out.push(b ^ mask[i % 4]);
        }
        out
    }

    fn read_server_ws_frame(sock: &mut UnixStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        sock.read_exact(&mut hdr).unwrap();
        let opcode = hdr[0] & 0x0F;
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
        (opcode, payload)
    }

    fn sample_node_terminal(local: &str, managed: bool) -> NodeTerminalSummary {
        let mut labels = BTreeMap::new();
        let origin = if managed {
            labels.insert("spawn_owner".to_string(), "supervisor".to_string());
            labels.insert("spawn_terminal".to_string(), local.to_string());
            TerminalOrigin::SpawnManaged {
                owner_session: "supervisor".to_string(),
                terminal_name: local.to_string(),
                workspace: None,
            }
        } else {
            TerminalOrigin::External
        };
        NodeTerminalSummary {
            local: local.to_string(),
            name: Some(local.to_string()),
            origin,
            state: TerminalLiveState::Live { pid: Some(777) },
            cwd: "/ws".to_string(),
            title: "Claude".to_string(),
            argv: vec!["claude".to_string()],
            labels,
            cols: 80,
            rows: 24,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::Idle,
            session: None,
            telemetry: None,
            turn: 1,
            keep: true,
        }
    }

    #[test]
    fn ws_accept_key_matches_rfc6455_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ==").as_deref(),
            Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
        );
        assert!(ws_accept_key("short").is_none());
    }

    fn spawn_mock_node_responder(mut node_sock: UnixStream) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            for _ in 0..2 {
                let (op, bytes) = read_server_ws_frame(&mut node_sock);
                assert_eq!(op, OPCODE_TEXT);
                match parse_bridge_frame(&bytes).unwrap() {
                    BridgeFrame::SnapshotReq(req) => {
                        let resp = BridgeFrame::SnapshotResp(Box::new(
                            spawn_node_proto::terminal_bridge::BridgeSnapshotResponse {
                                id: req.id,
                                snapshot: Some(RemoteRawSnapshot {
                                    local: req.local,
                                    origin: TerminalOrigin::SpawnManaged {
                                        owner_session: "supervisor".to_string(),
                                        terminal_name: "t1".to_string(),
                                        workspace: None,
                                    },
                                    state: TerminalLiveState::Live { pid: Some(777) },
                                    cols: 80,
                                    rows: 24,
                                    title: Some("Claude".to_string()),
                                    raw_vt: Some("hello\x1b[?9001l".to_string()),
                                    raw_text: None,
                                    how: None,
                                    complete: true,
                                    why: None,
                                    osc_status: None,
                                    agent: Some("claude".to_string()),
                                    agent_status: AgentStatus::Idle,
                                    turn: 2,
                                }),
                                error: None,
                            },
                        ));
                        node_sock
                            .write_all(&mask_client_frame(
                                OPCODE_TEXT,
                                &encode_bridge_frame(&resp).unwrap(),
                            ))
                            .unwrap();
                    }
                    BridgeFrame::AttachOpen(open) => {
                        let ready = BridgeFrame::AttachReady(BridgeAttachReady {
                            stream_id: open.stream_id.clone(),
                            resize_notifications: true,
                            error: None,
                        });
                        node_sock
                            .write_all(&mask_client_frame(
                                OPCODE_TEXT,
                                &encode_bridge_frame(&ready).unwrap(),
                            ))
                            .unwrap();
                        let bin =
                            encode_binary_frame(&open.stream_id, WIRE_DATA, b"vt-chunk").unwrap();
                        node_sock
                            .write_all(&mask_client_frame(OPCODE_BINARY, &bin))
                            .unwrap();
                        // Expect forwarded AttachCredit after admin writes 9-byte WIRE_CREDIT.
                        let (op2, credit_bytes) = read_server_ws_frame(&mut node_sock);
                        assert_eq!(op2, OPCODE_TEXT);
                        match parse_bridge_frame(&credit_bytes).unwrap() {
                            BridgeFrame::AttachCredit(c) => {
                                assert_eq!(c.stream_id, open.stream_id);
                                assert_eq!(c.bytes, 8);
                            }
                            other => panic!("expected AttachCredit, got {other:?}"),
                        }
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        })
    }

    #[test]
    fn bridge_relays_inventory_snapshot_rpc_and_attach_over_unix_sockets() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        bridge.attach_node(&"a".repeat(64), "orb", Box::new(gw_sock), Vec::new());

        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![
                sample_node_terminal("t1", true),
                sample_node_terminal("ext1", false),
            ],
        });
        let inv_ws = mask_client_frame(OPCODE_TEXT, &encode_bridge_frame(&inv).unwrap());
        node_sock.write_all(&inv_ws).unwrap();

        let mut listed = Vec::new();
        for _ in 0..50 {
            listed = bridge.list_terminals(BridgeScope::SpawnManagedOnly);
            if !listed.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].address, "orb/t1");
        assert_eq!(listed[0].machine.as_deref(), Some("orb"));
        assert_eq!(bridge.list_terminals(BridgeScope::All).len(), 2);

        // SpawnManagedOnly must block external terminal access before hitting node.
        let forbidden = bridge
            .snapshot(
                "orb",
                "ext1",
                BridgeScope::SpawnManagedOnly,
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert_eq!(forbidden.status, 403);

        let responder = spawn_mock_node_responder(node_sock);

        let snap = bridge
            .snapshot(
                "orb",
                "t1",
                BridgeScope::SpawnManagedOnly,
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(snap.raw_vt.as_deref(), Some("hello\x1b[?9001l"));

        let pending = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::SpawnManagedOnly,
                80,
                24,
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(pending.resize_notifications);
        let (gw_admin, mut caller_admin) = UnixStream::pair().unwrap();
        caller_admin
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        bridge.activate_attach(pending, Box::new(gw_admin), Vec::new());

        let mut hdr = [0u8; 9];
        caller_admin.read_exact(&mut hdr).unwrap();
        assert_eq!(u32::from_le_bytes(hdr[0..4].try_into().unwrap()), 1);
        assert_eq!(hdr[4], WIRE_DATA);
        assert_eq!(u32::from_le_bytes(hdr[5..9].try_into().unwrap()), 8);
        let mut vt = [0u8; 8];
        caller_admin.read_exact(&mut vt).unwrap();
        assert_eq!(&vt, b"vt-chunk");

        // Send 9-byte WIRE_CREDIT back -> node receives AttachCredit(8).
        caller_admin
            .write_all(&encode_herdr_wire(WIRE_CREDIT, &8u32.to_le_bytes()).unwrap())
            .unwrap();
        responder.join().unwrap();

        bridge.evict_node(&"a".repeat(64));
        bridge.drain(Duration::from_secs(2));
        assert!(bridge.list_terminals(BridgeScope::All).is_empty());
    }
}
