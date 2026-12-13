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
    BridgeAttachClose, BridgeAttachCredit, BridgeAttachMode, BridgeAttachOpen, BridgeAttachReady,
    BridgeFrame, BridgeRpcCommand, BridgeRpcError, BridgeRpcRequest, BridgeRpcResult, BridgeScope,
    BridgeSnapshotRequest, INVENTORY_TTL_SECS, MAX_ATTACH_INPUT_PAYLOAD, MAX_BRIDGE_WS_PAYLOAD,
    NodeTerminalSummary, RemoteRawSnapshot, WIRE_CLOSE, WIRE_CREDIT, WIRE_DATA, WIRE_RESIZE,
    decode_binary_frame, encode_binary_frame, encode_bridge_frame, is_safe_local_terminal,
    is_safe_node_name, is_safe_stream_id, parse_bridge_frame,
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
const RELAY_EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const UPGRADE_REPLAY_WINDOW: Duration = Duration::from_mins(5);
const MAX_UPGRADE_REPLAY_ENTRIES: usize = 8192;

/// Callback validating whether `(node_id, boot_id)` currently holds a fresh
/// ledger-backed authorization in the gateway's key cache.
pub type SessionAuthorizer = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// Admission token bound to one validated WebSocket upgrade sequence for
/// `(node_id, boot_id)` so delayed HTTP callbacks cannot displace newer upgrades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmittedUpgrade {
    /// Admitted request sequence number.
    pub seq: u64,
    admission_id: u64,
}

/// Outcome of admitting a `GET /node/v1/terminal-bridge` upgrade sequence for
/// `(node_id, boot_id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeAdmission {
    /// Authorized and strictly fresher than any prior admitted upgrade for `(node_id, boot_id)`.
    Admitted(AdmittedUpgrade),
    /// Authorization is missing, expired, or belongs to a different boot.
    BeatFirst,
    /// `(node_id, boot_id, seq)` does not strictly advance past a previously admitted upgrade.
    Replay,
    /// Replay protection table is full of unexpired watermarks.
    Busy,
}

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

/// Promotes a remote terminal's `External` origin to `SpawnManaged` when its
/// labels carry `spawn_terminal` + (`spawn_owner` or `spawn_job_id`).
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
    session: Arc<NodeSession>,
    stream_id: String,
    /// Whether `herdr-core` emits `WIRE_RESIZE` frames for this passive observe stream.
    pub resize_notifications: bool,
    /// The negotiated attach mode; interactive relays forward admin
    /// `WIRE_DATA`/`WIRE_RESIZE` upstream, observe relays refuse them.
    pub mode: BridgeAttachMode,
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
            let _ = self.session.send_cmd(SessionCmd::CancelStream {
                stream_id: self.stream_id.clone(),
                reason: "admin handshake aborted before upgrade".to_string(),
            });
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
        /// Whether this relay may forward admin `WIRE_DATA`/`WIRE_RESIZE`.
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

    fn terminate(&self, cmd: SessionCmd) {
        self.stop.store(true, Ordering::Release);
        let guard = self.write_mu.lock().unwrap_or_else(PoisonError::into_inner);
        drop(guard);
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
}

type UpgradeReplayMap = HashMap<(String, String), (u64, u64, Instant)>;

enum BridgeAuth {
    None,
    KeyCache(Arc<crate::cache::KeyCache>),
    Callback(SessionAuthorizer),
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
}

impl BridgeInner {
    fn next_ident(&self, prefix: &str) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}{seq}")
    }

    fn is_session_authorized(&self, node_id: &str, boot_id: &str) -> bool {
        match &self.auth {
            BridgeAuth::None => true,
            BridgeAuth::KeyCache(keys) => keys
                .get(node_id)
                .is_some_and(|cached| cached.boot_id == boot_id),
            BridgeAuth::Callback(check) => check(node_id, boot_id),
        }
    }

    fn current_session(&self, node_name: &str) -> Option<Arc<NodeSession>> {
        let sess = self
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions_by_name
            .get(node_name)
            .cloned()?;
        if !self.is_session_authorized(&sess.node_id, &sess.boot_id) {
            sess.terminate(SessionCmd::Revoke);
            return None;
        }
        Some(sess)
    }

    fn fail_waiter(&self, session_id: u64, id: &str, err: BridgeRpcError) {
        if let Some(tx) = self
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(session_id, id.to_string()))
        {
            let _ = tx.send(WaiterAnswer::Rpc(Err(err)));
        }
    }

    fn fail_session_waiters(&self, session_id: u64, node_name: &str) {
        let dropped: Vec<mpsc::Sender<WaiterAnswer>> = {
            let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
            let keys: Vec<(u64, String)> = waiters
                .keys()
                .filter(|(sid, _)| *sid == session_id)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| waiters.remove(&key))
                .collect()
        };
        for tx in dropped {
            let _ = tx.send(WaiterAnswer::Rpc(Err(BridgeRpcError {
                status: 503,
                kind: "unavailable".to_string(),
                message: format!("node {node_name} bridge session closed"),
            })));
        }
    }

    fn cleanup_session(&self, node_id: &str, node_name: &str, session_id: u64) {
        {
            let mut reg = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
            if reg
                .sessions_by_name
                .get(node_name)
                .is_some_and(|cur| cur.session_id == session_id)
            {
                reg.sessions_by_name.remove(node_name);
            }
            if reg
                .name_by_node_id
                .get(node_id)
                .is_some_and(|n| n == node_name)
                && reg
                    .sessions_by_name
                    .get(node_name)
                    .is_none_or(|cur| cur.node_id != node_id)
            {
                reg.name_by_node_id.remove(node_id);
            }
            if reg
                .inventories
                .get(node_name)
                .is_some_and(|entry| entry.session_id == session_id)
            {
                reg.inventories.remove(node_name);
            }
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
        let count = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions_by_name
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
    /// Creates an empty terminal bridge manager without external key-cache authorization.
    pub fn new() -> Self {
        Self::build(BridgeAuth::None, MAX_UPGRADE_REPLAY_ENTRIES)
    }

    /// Creates a terminal bridge manager whose live sessions and upgrade
    /// admissions enforce continuous authorization via `authorizer`.
    pub fn with_authorizer(authorizer: SessionAuthorizer) -> Self {
        Self::build(BridgeAuth::Callback(authorizer), MAX_UPGRADE_REPLAY_ENTRIES)
    }

    /// Creates a terminal bridge manager backed directly by the gateway's
    /// [`crate::cache::KeyCache`] so authorization checks and socket writes
    /// serialize cleanly with key eviction and re-enrollment.
    pub fn with_key_cache(keys: Arc<crate::cache::KeyCache>) -> Self {
        Self::build(BridgeAuth::KeyCache(keys), MAX_UPGRADE_REPLAY_ENTRIES)
    }

    #[cfg(test)]
    pub(crate) fn with_replay_cap(
        authorizer: Option<SessionAuthorizer>,
        max_replay_entries: usize,
    ) -> Self {
        let auth = authorizer.map_or(BridgeAuth::None, BridgeAuth::Callback);
        Self::build(auth, max_replay_entries.max(1))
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
            }),
        }
    }

    /// Atomically checks authorization and advances the highest accepted upgrade
    /// `seq` for `(node_id, boot_id)` to prevent cross-boot clobbering or replay
    /// within the clock skew window.
    pub fn admit_upgrade_seq(&self, node_id: &str, boot_id: &str, seq: u64) -> UpgradeAdmission {
        let mut guard = self
            .inner
            .last_upgrade_seq
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
            guard.retain(|_, (_, _, recorded_at)| {
                now.saturating_duration_since(*recorded_at) <= UPGRADE_REPLAY_WINDOW
            });
            if guard.len() >= self.inner.max_replay_entries {
                return UpgradeAdmission::Busy;
            }
        }
        let admission_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        guard.insert(key, (seq, admission_id, now));
        UpgradeAdmission::Admitted(AdmittedUpgrade { seq, admission_id })
    }

    /// Accepts a freshly upgraded `GET /node/v1/terminal-bridge` WebSocket
    /// transport for `(node_id, boot_id, node_name)` and spawns its dedicated poll thread.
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

    /// Accepts an admitted `GET /node/v1/terminal-bridge` WebSocket transport only
    /// if `admission` is still the latest admitted upgrade for `(node_id, boot_id)`.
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
        let upgrade_guard = self
            .inner
            .last_upgrade_seq
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(adm) = admission {
            let key = (node_id.to_string(), boot_id.to_string());
            let is_latest = upgrade_guard
                .get(&key)
                .is_some_and(|&(cur_seq, cur_id, _)| {
                    cur_seq == adm.seq && cur_id == adm.admission_id
                });
            if !is_latest {
                return None;
            }
        }
        let install_into_registry = || -> Option<Vec<Arc<NodeSession>>> {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.inner.draining.load(Ordering::Acquire) {
                return None;
            }
            let old_name = reg
                .name_by_node_id
                .insert(node_id.to_string(), node_name.to_string());
            let mut prev = Vec::new();
            let displace =
                |reg: &mut BridgeRegistry, old: Arc<NodeSession>, expected_name: &str| {
                    if old.node_id != node_id
                        && reg
                            .name_by_node_id
                            .get(&old.node_id)
                            .is_some_and(|n| n == expected_name)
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
        };
        let installed = match &self.inner.auth {
            BridgeAuth::KeyCache(keys) => {
                let mut res = None;
                let authorized = keys.while_authorized(node_id, boot_id, || {
                    res = install_into_registry();
                });
                if authorized { res } else { None }
            }
            BridgeAuth::Callback(check) => {
                if !check(node_id, boot_id) {
                    return None;
                }
                install_into_registry()
            }
            BridgeAuth::None => install_into_registry(),
        };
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
        if self.inner.draining.load(Ordering::Acquire) || !is_safe_node_name(node_name) {
            let _ = socket.shutdown_both();
            return;
        }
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
    /// `unknown_node` or `revoked` refusal). Replay high-water marks remain
    /// retained across eviction until the replay window expires.
    pub fn evict_node(&self, node_id: &str) {
        let evicted = {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(node_name) = reg.name_by_node_id.remove(node_id) else {
                return;
            };
            if reg
                .sessions_by_name
                .get(&node_name)
                .is_some_and(|cur| cur.node_id == node_id)
            {
                reg.inventories.remove(&node_name);
                reg.sessions_by_name.remove(&node_name)
            } else {
                None
            }
        };
        if let Some(session) = evicted {
            session.terminate(SessionCmd::Revoke);
        }
    }

    /// Evicts any active bridge session currently registered under `node_name`,
    /// preserving replay high-water marks.
    pub fn evict_node_name(&self, node_name: &str) {
        self.evict_node_name_inner(node_name, None);
    }

    /// Evicts any active bridge session currently registered under `node_name`
    /// if its `node_id` differs from `keep_node_id`.
    pub fn evict_node_name_if_other(&self, node_name: &str, keep_node_id: &str) {
        self.evict_node_name_inner(node_name, Some(keep_node_id));
    }

    fn evict_node_name_inner(&self, node_name: &str, keep_node_id: Option<&str>) {
        let evicted = {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(cur) = reg.sessions_by_name.get(node_name) else {
                return;
            };
            if keep_node_id.is_some_and(|keep| cur.node_id == keep) {
                return;
            }
            reg.inventories.remove(node_name);
            let removed = reg.sessions_by_name.remove(node_name);
            if let Some(ref s) = removed
                && reg
                    .name_by_node_id
                    .get(&s.node_id)
                    .is_some_and(|n| n == node_name)
            {
                reg.name_by_node_id.remove(&s.node_id);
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
        let sessions: Vec<Arc<NodeSession>> = {
            let mut reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let drained: Vec<_> = reg.sessions_by_name.drain().map(|(_, s)| s).collect();
            reg.name_by_node_id.clear();
            reg.inventories.clear();
            drained
        };
        self.inner
            .last_upgrade_seq
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        for session in sessions {
            session.terminate(SessionCmd::Shutdown);
        }
        let dropped_waiters: Vec<mpsc::Sender<WaiterAnswer>> = self
            .inner
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in dropped_waiters {
            let _ = tx.send(WaiterAnswer::Rpc(Err(BridgeRpcError {
                status: 503,
                kind: "unavailable".to_string(),
                message: "node bridge is draining".to_string(),
            })));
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
                let finished: Vec<_> = handles.drain(..).collect();
                drop(handles);
                for (_, handle) in finished {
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
        let candidates: Vec<(String, String, String, Vec<NodeTerminalSummary>)> = {
            let reg = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            reg.inventories
                .iter()
                .filter_map(|(node_name, entry)| {
                    let sess = reg.sessions_by_name.get(node_name)?;
                    if sess.session_id != entry.session_id || entry.updated_at.elapsed() > max_age {
                        return None;
                    }
                    Some((
                        node_name.clone(),
                        sess.node_id.clone(),
                        sess.boot_id.clone(),
                        entry.terminals.clone(),
                    ))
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
        let reg = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(sess) = reg.sessions_by_name.get(node_name)
            && let Some(entry) = reg.inventories.get(node_name)
            && entry.session_id == sess.session_id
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
            waiters.insert(waiter_key.clone(), tx);
        }
        if !session.send_cmd(SessionCmd::SendFrame(frame)) {
            self.inner
                .waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&waiter_key);
            return Err(BridgeRpcError {
                status: 503,
                kind: "unavailable".to_string(),
                message: format!("node {} bridge session closed", session.node_name),
            });
        }
        match rx.recv_timeout(timeout) {
            Ok(answer) => Ok(answer),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.inner
                    .waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&waiter_key);
                Err(BridgeRpcError {
                    status: 503,
                    kind: "unavailable".to_string(),
                    message: format!("node {} bridge session closed", session.node_name),
                })
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.inner
                    .waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&waiter_key);
                Err(BridgeRpcError {
                    status: 504,
                    kind: "timed_out".to_string(),
                    message: format!("node {} bridge request timed out", session.node_name),
                })
            }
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
            WaiterAnswer::Snapshot(res) => {
                let mut snap = res.map(|boxed| *boxed)?;
                if matches!(snap.origin, TerminalOrigin::External {}) {
                    let max_age = Duration::from_secs(INVENTORY_TTL_SECS);
                    let reg = self
                        .inner
                        .registry
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(sess) = reg.sessions_by_name.get(node_name)
                        && let Some(entry) = reg.inventories.get(node_name)
                        && entry.session_id == sess.session_id
                        && entry.updated_at.elapsed() <= max_age
                        && let Some(found) = entry.terminals.iter().find(|t| t.local == local)
                        && matches!(found.origin, TerminalOrigin::SpawnManaged { .. })
                    {
                        snap.origin = found.origin.clone();
                    }
                }
                if scope == BridgeScope::SpawnManagedOnly
                    && !matches!(snap.origin, TerminalOrigin::SpawnManaged { .. })
                {
                    return Err(BridgeRpcError {
                        status: 403,
                        kind: "forbidden_external".to_string(),
                        message: format!(
                            "forbidden: read-only viewer cannot access external terminal {node_name}/{local}"
                        ),
                    });
                }
                Ok(snap)
            }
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

    /// Opens an attach stream BEFORE writing HTTP `101 Switching Protocols`
    /// to the admin caller.
    ///
    /// In [`BridgeAttachMode::Observe`] (the default) the node opens a passive
    /// `observe: true` channel. In [`BridgeAttachMode::Interactive`] the node
    /// opens a bidirectional channel and the relay forwards upstream stdin and
    /// resize frames. Defense in depth: an interactive attach is only permitted
    /// under [`BridgeScope::All`] — the narrow `spawn_managed_only` scope is
    /// the read-only-viewer visibility and must never carry mutation traffic.
    #[allow(clippy::too_many_arguments)] // node/local/scope/grid/mode/timeout are one attach request
    pub fn prepare_attach(
        &self,
        node_name: &str,
        local: &str,
        scope: BridgeScope,
        cols: u16,
        rows: u16,
        mode: BridgeAttachMode,
        timeout: Duration,
    ) -> Result<PendingAttach, BridgeRpcError> {
        if !is_safe_node_name(node_name) || !is_safe_local_terminal(local) {
            return Err(BridgeRpcError {
                status: 400,
                kind: "invalid_params".to_string(),
                message: "invalid attach address".to_string(),
            });
        }
        if mode.is_interactive() && scope == BridgeScope::SpawnManagedOnly {
            return Err(BridgeRpcError {
                status: 403,
                kind: "forbidden_interactive_scope".to_string(),
                message:
                    "interactive attach requires scope=all; spawn_managed_only is observe-only"
                        .to_string(),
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
            mode: Some(mode.as_str().to_string()),
        });
        let cancel_on_session = |reason: &str| {
            let _ = session.send_cmd(SessionCmd::CancelStream {
                stream_id: stream_id.clone(),
                reason: reason.to_string(),
            });
        };
        let answer = match self.dispatch_to_session(&session, &stream_id, frame, timeout) {
            Ok(answer) => answer,
            Err(err) => {
                if err.status == 504 {
                    cancel_on_session("prepare_attach timed out");
                }
                return Err(err);
            }
        };
        let ready = match answer {
            WaiterAnswer::Attach(res) => res?,
            WaiterAnswer::Rpc(Err(err)) | WaiterAnswer::Snapshot(Err(err)) => {
                cancel_on_session("attach_open failed");
                return Err(err);
            }
            _ => {
                cancel_on_session("mismatched attach_ready response");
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
            session,
            stream_id,
            resize_notifications: ready.resize_notifications,
            mode,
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
        let interactive = pending.mode.is_interactive();
        if socket.set_nonblocking(true).is_err() {
            let _ = socket.shutdown_both();
            let _ = pending.session.send_cmd(SessionCmd::CancelStream {
                stream_id,
                reason: "failed to set admin relay non-blocking".to_string(),
            });
            return;
        }
        let still_current = self
            .inner
            .is_session_authorized(&pending.session.node_id, &pending.session.boot_id)
            && self
                .inner
                .current_session(&pending.session.node_name)
                .is_some_and(|cur| cur.session_id == pending.session.session_id);
        if !still_current {
            let _ = socket.shutdown_both();
            let _ = pending.session.send_cmd(SessionCmd::CancelStream {
                stream_id,
                reason: "node bridge session unavailable".to_string(),
            });
            return;
        }
        if !pending.session.send_cmd(SessionCmd::ActivateStream {
            stream_id: stream_id.clone(),
            sock: socket,
            leftover,
            interactive,
        }) {
            let _ = pending.session.send_cmd(SessionCmd::CancelStream {
                stream_id,
                reason: "node bridge session unavailable".to_string(),
            });
        }
    }
}

struct RelayStream {
    sock: Box<dyn BridgeSocket>,
    admin_rx: Vec<u8>,
    admin_tx: VecDeque<u8>,
    close_after_flush: bool,
    /// Interactive relays forward admin `WIRE_DATA`/`WIRE_RESIZE` to the node;
    /// observe relays reject them (the loopback admin protocol is the only
    /// place the mode is known for this bound socket).
    interactive: bool,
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
    /// Normal outbound framing; a WS close frame may still be sent on shutdown.
    Open,
    /// A partial frame was interrupted mid-write; never inject a close frame.
    MidFrame,
    /// A WS close frame has been initiated; never send a second close frame.
    CloseSent,
    /// Authorization failed; all outbound writes are permanently halted.
    Aborted,
}

struct NodeLoopState {
    inner: Arc<BridgeInner>,
    session: Arc<NodeSession>,
    ws_sock: Box<dyn BridgeSocket>,
    ws_rx: WsDecoder,
    ws_tx: VecDeque<Vec<u8>>,
    ws_tx_front_offset: usize,
    ws_tx_bytes: usize,
    ws_tx_state: WsTxState,
    streams: HashMap<String, RelayStream>,
    /// Frames arriving between `AttachOpen`/`AttachReady` and `ActivateStream`
    /// (such as initial `first_paint` bytes sent right after `AttachReady`).
    pending_streams: HashMap<String, Vec<(u8, Vec<u8>)>>,
    last_rx: Instant,
    last_ping: Instant,
}

impl NodeLoopState {
    fn drop_ws_tx(&mut self) {
        if self.ws_tx_front_offset > 0 && self.ws_tx_state == WsTxState::Open {
            self.ws_tx_state = WsTxState::MidFrame;
        }
        self.ws_tx.clear();
        self.ws_tx_front_offset = 0;
        self.ws_tx_bytes = 0;
    }

    fn enqueue_ws_frame(&mut self, opcode: u8, payload: &[u8]) {
        let encoded = encode_ws_frame(opcode, payload);
        let encoded_len = encoded.len();
        if self.ws_tx_bytes.saturating_add(encoded_len) <= STREAM_OUTBOUND_CAP {
            self.ws_tx_bytes += encoded_len;
            self.ws_tx.push_back(encoded);
        } else {
            self.session.stop.store(true, Ordering::Relaxed);
        }
    }

    fn enqueue_bridge_json(&mut self, frame: &BridgeFrame) {
        if let Ok(bytes) = encode_bridge_frame(frame) {
            self.enqueue_ws_frame(OPCODE_TEXT, &bytes);
        }
    }

    fn write_raw_socket(ws_sock: &mut dyn BridgeSocket, slice: &[u8]) -> WsWriteOutcome {
        match ws_sock.write(slice) {
            Ok(0) => WsWriteOutcome::IoError,
            Ok(n) => WsWriteOutcome::Wrote(n),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => WsWriteOutcome::WouldBlock,
            Err(_) => WsWriteOutcome::IoError,
        }
    }

    fn write_ws_slice_authorized(
        inner: &Arc<BridgeInner>,
        session: &Arc<NodeSession>,
        ws_sock: &mut dyn BridgeSocket,
        abort_tx: bool,
        slice: &[u8],
        require_current: bool,
    ) -> WsWriteOutcome {
        let _write_guard = session
            .write_mu
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if abort_tx {
            return WsWriteOutcome::Unauthorized;
        }
        let mut check_current_and_write = || {
            if require_current {
                let is_stopped = session.stop.load(Ordering::Acquire);
                let is_current = !is_stopped
                    && inner
                        .registry
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .sessions_by_name
                        .get(&session.node_name)
                        .is_some_and(|cur| cur.session_id == session.session_id);
                if !is_current {
                    return WsWriteOutcome::Displaced;
                }
            }
            Self::write_raw_socket(ws_sock, slice)
        };
        match &inner.auth {
            BridgeAuth::KeyCache(keys) => {
                let mut outcome = WsWriteOutcome::Unauthorized;
                let ok = keys.while_authorized(&session.node_id, &session.boot_id, || {
                    outcome = check_current_and_write();
                });
                if ok {
                    outcome
                } else {
                    WsWriteOutcome::Unauthorized
                }
            }
            BridgeAuth::None => check_current_and_write(),
            BridgeAuth::Callback(check) => {
                if !check(&session.node_id, &session.boot_id) {
                    return WsWriteOutcome::Unauthorized;
                }
                check_current_and_write()
            }
        }
    }

    fn flush_ws(&mut self) -> bool {
        while let Some(front) = self.ws_tx.front() {
            let front_len = front.len();
            let outcome = Self::write_ws_slice_authorized(
                &self.inner,
                &self.session,
                &mut *self.ws_sock,
                self.ws_tx_state == WsTxState::Aborted,
                &front[self.ws_tx_front_offset..],
                true,
            );
            match outcome {
                WsWriteOutcome::Wrote(n) => {
                    self.ws_tx_front_offset += n;
                    self.ws_tx_bytes = self.ws_tx_bytes.saturating_sub(n);
                    if self.ws_tx_front_offset >= front_len {
                        self.ws_tx.pop_front();
                        self.ws_tx_front_offset = 0;
                    }
                }
                WsWriteOutcome::WouldBlock => break,
                WsWriteOutcome::Unauthorized => {
                    self.ws_tx_state = WsTxState::Aborted;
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
                self.ws_tx_state == WsTxState::Aborted,
                &frame[written..],
                false,
            ) {
                WsWriteOutcome::Wrote(n) => written += n,
                WsWriteOutcome::Unauthorized => {
                    self.ws_tx_state = WsTxState::Aborted;
                    self.drop_ws_tx();
                    return;
                }
                WsWriteOutcome::WouldBlock
                | WsWriteOutcome::Displaced
                | WsWriteOutcome::IoError => {
                    if written > 0 && written < frame.len() && self.ws_tx_state == WsTxState::Open {
                        self.ws_tx_state = WsTxState::MidFrame;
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
                Ok(Some(WsClientMessage::Ping(payload))) => {
                    self.enqueue_ws_frame(OPCODE_PONG, &payload);
                }
                Ok(Some(WsClientMessage::Pong(_))) => {
                    self.last_rx = Instant::now();
                }
                Ok(Some(WsClientMessage::Close)) => {
                    self.drop_ws_tx();
                    if !self.check_authorized() || self.ws_tx_state == WsTxState::Aborted {
                        return false;
                    }
                    if self.ws_tx_state == WsTxState::Open {
                        self.ws_tx_state = WsTxState::CloseSent;
                        self.write_close_frame_only(1000);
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
            .remove(&(self.session.session_id, id.to_string()))
        {
            let _ = tx.send(answer);
        }
    }

    fn handle_attach_ready(&mut self, ready: BridgeAttachReady) {
        let is_ok = ready.error.is_none();
        let stream_id = ready.stream_id.clone();
        let waiter = self
            .inner
            .waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(self.session.session_id, stream_id.clone()));
        if let Some(tx) = waiter {
            if !is_ok {
                self.pending_streams.remove(&stream_id);
            }
            if tx.send(WaiterAnswer::Attach(Ok(ready))).is_err() && is_ok {
                self.pending_streams.remove(&stream_id);
                self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                    stream_id,
                    reason: "caller timed out".to_string(),
                }));
            }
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
            BridgeFrame::Inventory(mut push) => {
                for item in &mut push.terminals {
                    normalize_terminal_origin(&mut item.origin, &item.labels);
                }
                let mut reg = self
                    .inner
                    .registry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if reg
                    .sessions_by_name
                    .get(&self.session.node_name)
                    .is_some_and(|cur| cur.session_id == self.session.session_id)
                {
                    reg.inventories.insert(
                        self.session.node_name.clone(),
                        InventoryEntry {
                            session_id: self.session.session_id,
                            updated_at: Instant::now(),
                            terminals: push.terminals,
                        },
                    );
                }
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
                } else {
                    self.queue_pending_frame(&close.stream_id, WIRE_CLOSE, close.reason.as_bytes());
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

    fn queue_pending_frame(&mut self, stream_id: &str, wire_type: u8, payload: &[u8]) {
        let Some(pending) = self.pending_streams.get_mut(stream_id) else {
            return;
        };
        let encoded_len = payload.len().checked_add(9);
        let queued_bytes = pending.iter().fold(0usize, |acc, (_, p)| {
            acc.saturating_add(p.len().saturating_add(9))
        });
        if encoded_len.is_some_and(|n| queued_bytes.saturating_add(n) <= STREAM_OUTBOUND_CAP) {
            pending.push((wire_type, payload.to_vec()));
        } else {
            self.pending_streams.remove(stream_id);
            self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                stream_id: stream_id.to_string(),
                reason: "pending relay buffer exceeded".to_string(),
            }));
        }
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
        } else {
            self.queue_pending_frame(&stream_id, decoded.wire_type, decoded.payload);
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
            self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                stream_id,
                reason: "max concurrent streams exceeded".to_string(),
            }));
            return;
        }
        let mut stream = RelayStream {
            sock,
            admin_rx: leftover,
            admin_tx: VecDeque::new(),
            close_after_flush: false,
            interactive,
        };
        for (wire_type, payload) in buffered {
            if !stream.queue_herdr_frame(wire_type, &payload) {
                let _ = stream.sock.shutdown_both();
                self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                    stream_id,
                    reason: "pending relay buffer overflow".to_string(),
                }));
                return;
            }
        }
        if let Some(err) = self.process_admin_rx(&stream_id, &mut stream) {
            let _ = stream.sock.shutdown_both();
            self.enqueue_bridge_json(&BridgeFrame::AttachClose(BridgeAttachClose {
                stream_id,
                reason: err,
            }));
            return;
        }
        self.streams.insert(stream_id, stream);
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
                            self.session.session_id,
                            &req.id,
                            BridgeRpcError {
                                status: 400,
                                kind: "invalid_params".to_string(),
                                message: "invalid request id".to_string(),
                            },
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
                                BridgeRpcError {
                                    status: 503,
                                    kind: "busy".to_string(),
                                    message: "max concurrent streams exceeded".to_string(),
                                },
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
                } => self.activate_stream(stream_id, sock, leftover, interactive),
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
                SessionCmd::Revoke => {
                    self.ws_tx_state = WsTxState::Aborted;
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
                WIRE_DATA | WIRE_RESIZE if stream.interactive => {
                    // Native interactive uplink: the loopback admin relay speaks
                    // the 9-byte herdr wire (channel 1); re-frame the raw
                    // payload as the multiplexed binary bridge frame the node
                    // decodes and writes onto its negotiated herdr channel.
                    if wire_type == WIRE_DATA && payload.len() > MAX_ATTACH_INPUT_PAYLOAD {
                        return Some("interactive input frame exceeds 64 KiB".to_string());
                    }
                    if wire_type == WIRE_RESIZE && payload.len() != 4 {
                        return Some("invalid admin resize frame".to_string());
                    }
                    match encode_binary_frame(stream_id, wire_type, &payload) {
                        Ok(encoded) => self.enqueue_ws_frame(OPCODE_BINARY, &encoded),
                        Err(_) => return Some("invalid upstream binary bridge frame".to_string()),
                    }
                }
                WIRE_DATA | WIRE_RESIZE => {
                    // Observe-only relays are never allowed to mutate the PTY:
                    // refuse and tear the relay down (the pump emits AttachClose).
                    return Some(
                        "upstream input/resize rejected on observe-only attach".to_string(),
                    );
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
                let mut remove_clean = false;
                let mut remove_err = false;
                if let Some(stream) = self.streams.get_mut(stream_id) {
                    while !stream.admin_tx.is_empty() {
                        let (slice, _) = stream.admin_tx.as_slices();
                        match stream.sock.write(slice) {
                            Ok(0) => {
                                remove_err = true;
                                break;
                            }
                            Ok(n) => {
                                stream.admin_tx.drain(..n);
                            }
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                remove_err = true;
                                break;
                            }
                        }
                    }
                    if !remove_err && stream.close_after_flush && stream.admin_tx.is_empty() {
                        let _ = stream.sock.shutdown_write();
                        remove_clean = true;
                    }
                }
                if (remove_clean || remove_err)
                    && let Some(stream) = self.streams.remove(stream_id)
                    && remove_err
                {
                    let _ = stream.sock.shutdown_both();
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait_ids: Vec<String> = self
                .streams
                .iter()
                .filter(|(_, s)| !s.admin_tx.is_empty())
                .map(|(id, _)| id.clone())
                .collect();
            if wait_ids.is_empty() {
                break;
            }
            let mut fds = Vec::with_capacity(wait_ids.len());
            for id in &wait_ids {
                if let Some(stream) = self.streams.get(id) {
                    fds.push(PollFd::new(&stream.sock, PollFlags::OUT));
                }
            }
            let step = remaining.min(Duration::from_millis(50));
            if let Ok(ts) = Timespec::try_from(step) {
                let _ = poll(&mut fds, Some(&ts));
            }
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl NodeLoopState {
    fn check_authorized(&mut self) -> bool {
        if self
            .inner
            .is_session_authorized(&self.session.node_id, &self.session.boot_id)
        {
            true
        } else {
            self.ws_tx_state = WsTxState::Aborted;
            false
        }
    }

    fn run_event_loop(&mut self, wake_rx: &mut UnixStream, cmd_rx: &mpsc::Receiver<SessionCmd>) {
        while !self.session.stop.load(Ordering::Relaxed)
            && !self.inner.draining.load(Ordering::Relaxed)
            && self.check_authorized()
        {
            self.drain_cmds(cmd_rx, wake_rx);
            if self.session.stop.load(Ordering::Relaxed)
                || self.inner.draining.load(Ordering::Relaxed)
                || !self.check_authorized()
                || self.last_rx.elapsed() >= PING_STALE
            {
                break;
            }
            if self.last_ping.elapsed() >= PING_INTERVAL {
                self.last_ping = Instant::now();
                self.enqueue_bridge_json(&BridgeFrame::Ping {
                    ts_ms: now_epoch_ms(),
                });
            }
            if !self.flush_ws() {
                break;
            }

            let stream_ids: Vec<String> = self.streams.keys().cloned().collect();
            let ws_flags = PollFlags::IN
                | if self.ws_tx.is_empty() {
                    PollFlags::empty()
                } else {
                    PollFlags::OUT
                };
            {
                let mut fds = Vec::with_capacity(2 + stream_ids.len());
                fds.push(PollFd::new(&self.ws_sock, ws_flags));
                fds.push(PollFd::new(&wake_rx, PollFlags::IN));
                for id in &stream_ids {
                    if let Some(stream) = self.streams.get(id) {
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

            if !self.check_authorized() {
                break;
            }
            let ws_read = self.read_ws();
            if matches!(ws_read, WsReadStatus::Error) || !self.drain_ws_messages() {
                break;
            }
            if !stream_ids.is_empty() {
                self.pump_streams(&stream_ids);
            }
            if matches!(ws_read, WsReadStatus::Eof) || !self.flush_ws() {
                break;
            }
        }
    }

    fn finish_session(&mut self) {
        self.drop_ws_tx();
        if !self.check_authorized() || self.ws_tx_state == WsTxState::Aborted {
            let _ = self.ws_sock.shutdown_both();
            for (_, stream) in self.streams.drain() {
                let _ = stream.sock.shutdown_both();
            }
            return;
        }
        if self.ws_tx_state == WsTxState::Open {
            self.ws_tx_state = WsTxState::CloseSent;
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
        ws_tx: VecDeque::new(),
        ws_tx_front_offset: 0,
        ws_tx_bytes: 0,
        ws_tx_state: WsTxState::Open,
        streams: HashMap::new(),
        pending_streams: HashMap::new(),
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
            TerminalOrigin::External {}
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

        bridge.attach_node(
            &"a".repeat(64),
            &"b".repeat(32),
            "orb",
            Box::new(gw_sock),
            Vec::new(),
        );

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
                BridgeAttachMode::Observe,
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

    #[test]
    fn prepare_attach_rejects_interactive_under_spawn_managed_only_scope() {
        let bridge = TerminalBridge::new();
        // The fail-closed scope rule fires before any node session lookup.
        match bridge.prepare_attach(
            "orb",
            "t1",
            BridgeScope::SpawnManagedOnly,
            80,
            24,
            BridgeAttachMode::Interactive,
            Duration::from_secs(1),
        ) {
            Err(err) => {
                assert_eq!(err.status, 403);
                assert_eq!(err.kind, "forbidden_interactive_scope");
            }
            Ok(_pending) => panic!("interactive under spawn_managed_only must be refused"),
        }

        // Observe under the narrow scope passes this rule and only fails at
        // the missing node session (503), proving the rule is mode-specific.
        match bridge.prepare_attach(
            "orb",
            "t1",
            BridgeScope::SpawnManagedOnly,
            80,
            24,
            BridgeAttachMode::Observe,
            Duration::from_secs(1),
        ) {
            Err(err) => assert_eq!(err.status, 503),
            Ok(_pending) => panic!("observe attach without a node must be 503"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // full relay handshake + frame assertions
    fn interactive_attach_relay_forwards_admin_input_resize_as_binary_bridge_frames() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        bridge.attach_node(
            &"a".repeat(64),
            &"b".repeat(32),
            "orb",
            Box::new(gw_sock),
            Vec::new(),
        );

        let uplink = Arc::new(Mutex::new(Vec::<(String, u8, Vec<u8>)>::new()));
        let uplink_srv = Arc::clone(&uplink);
        let responder = thread::spawn(move || {
            // AttachOpen must carry the interactive mode and the All scope.
            let (op, bytes) = read_server_ws_frame(&mut node_sock);
            assert_eq!(op, OPCODE_TEXT);
            let open = match parse_bridge_frame(&bytes).unwrap() {
                BridgeFrame::AttachOpen(open) => open,
                other => panic!("expected AttachOpen, got {other:?}"),
            };
            assert_eq!(open.mode.as_deref(), Some("interactive"));
            assert_eq!(open.scope, BridgeScope::All);
            let ready = BridgeFrame::AttachReady(BridgeAttachReady {
                stream_id: open.stream_id.clone(),
                resize_notifications: false,
                error: None,
            });
            node_sock
                .write_all(&mask_client_frame(
                    OPCODE_TEXT,
                    &encode_bridge_frame(&ready).unwrap(),
                ))
                .unwrap();
            // One node→admin output frame translated to the 9-byte admin wire.
            let out_bin = encode_binary_frame(&open.stream_id, WIRE_DATA, b"prompt").unwrap();
            node_sock
                .write_all(&mask_client_frame(OPCODE_BINARY, &out_bin))
                .unwrap();
            // The gateway forwards the admin DATA/RESIZE as binary bridge
            // frames, then an AttachClose TEXT after the admin closes.
            for expected in 0..3 {
                let (frame_op, frame_bytes) = read_server_ws_frame(&mut node_sock);
                if frame_op == OPCODE_BINARY {
                    let decoded = decode_binary_frame(&frame_bytes).unwrap();
                    uplink_srv.lock().unwrap().push((
                        decoded.stream_id.to_string(),
                        decoded.wire_type,
                        decoded.payload.to_vec(),
                    ));
                } else {
                    assert_eq!(frame_op, OPCODE_TEXT);
                    if expected == 2 {
                        assert!(matches!(
                            parse_bridge_frame(&frame_bytes).unwrap(),
                            BridgeFrame::AttachClose(_)
                        ));
                    }
                }
            }
        });

        let pending = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                100,
                30,
                BridgeAttachMode::Interactive,
                Duration::from_secs(2),
            )
            .unwrap();
        let stream_id = pending.stream_id().to_string();
        let (gw_admin, mut caller_admin) = UnixStream::pair().unwrap();
        caller_admin
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        bridge.activate_attach(pending, Box::new(gw_admin), Vec::new());

        // Node output arrives as a channel-1 9-byte WIRE_DATA frame.
        let mut hdr = [0u8; 9];
        caller_admin.read_exact(&mut hdr).unwrap();
        assert_eq!(u32::from_le_bytes(hdr[0..4].try_into().unwrap()), 1);
        assert_eq!(hdr[4], WIRE_DATA);
        let len = u32::from_le_bytes(hdr[5..9].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; len];
        caller_admin.read_exact(&mut payload).unwrap();
        assert_eq!(payload, b"prompt");

        // Browser/admin uplink: raw stdin and a u16le resize.
        caller_admin
            .write_all(&encode_herdr_wire(WIRE_DATA, b"ls\n").unwrap())
            .unwrap();
        caller_admin
            .write_all(&encode_herdr_wire(WIRE_RESIZE, &[120u8, 0, 40, 0]).unwrap())
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let log = uplink.lock().unwrap();
            if log.iter().any(|(_, kind, _)| *kind == WIRE_RESIZE) {
                break;
            }
            drop(log);
            thread::sleep(Duration::from_millis(10));
        }
        let log = uplink.lock().unwrap().clone();
        assert!(
            log.iter().any(|(sid, kind, data)| sid == &stream_id
                && *kind == WIRE_DATA
                && data == b"ls\n"),
            "interactive DATA must be re-framed to the node bridge: {log:?}"
        );
        assert!(
            log.iter().any(|(sid, kind, data)| sid == &stream_id
                && *kind == WIRE_RESIZE
                && data.as_slice() == [120u8, 0, 40, 0]),
            "interactive RESIZE must be re-framed to the node bridge: {log:?}"
        );

        // Orderly admin close -> gateway AttachClose to the mock node.
        caller_admin
            .write_all(&encode_herdr_wire(WIRE_CLOSE, &[]).unwrap())
            .unwrap();
        drop(caller_admin);
        responder.join().unwrap();

        bridge.evict_node(&"a".repeat(64));
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn observe_attach_relay_refuses_upstream_data_and_closes_admin() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        bridge.attach_node(
            &"a".repeat(64),
            &"b".repeat(32),
            "orb",
            Box::new(gw_sock),
            Vec::new(),
        );

        let responder = thread::spawn(move || {
            let (op, bytes) = read_server_ws_frame(&mut node_sock);
            assert_eq!(op, OPCODE_TEXT);
            let open = match parse_bridge_frame(&bytes).unwrap() {
                BridgeFrame::AttachOpen(open) => open,
                other => panic!("expected AttachOpen, got {other:?}"),
            };
            assert_eq!(open.mode.as_deref(), Some("observe"));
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
            // The gateway tears the relay down and sends AttachClose after the
            // rejected upstream DATA; no binary uplink must ever reach the node.
            let (close_op, close_bytes) = read_server_ws_frame(&mut node_sock);
            assert_eq!(close_op, OPCODE_TEXT);
            assert!(matches!(
                parse_bridge_frame(&close_bytes).unwrap(),
                BridgeFrame::AttachClose(_)
            ));
        });

        let pending = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                80,
                24,
                BridgeAttachMode::Observe,
                Duration::from_secs(2),
            )
            .unwrap();
        let (gw_admin, mut caller_admin) = UnixStream::pair().unwrap();
        caller_admin
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        bridge.activate_attach(pending, Box::new(gw_admin), Vec::new());

        // An upstream WIRE_DATA on an observe relay is rejected: the gateway
        // closes the admin socket, so the caller observes EOF.
        caller_admin
            .write_all(&encode_herdr_wire(WIRE_DATA, b"injected").unwrap())
            .unwrap();
        let mut byte = [0u8; 1];
        let read = caller_admin.read(&mut byte);
        assert!(
            matches!(read, Ok(0) | Err(_)),
            "observe admin relay must be closed after upstream DATA, got {read:?}"
        );
        drop(caller_admin);
        responder.join().unwrap();

        bridge.evict_node(&"a".repeat(64));
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn admit_upgrade_seq_rejects_stale_boot_without_clobbering_new_boot() {
        let keys = Arc::new(crate::cache::KeyCache::default());
        let auth_keys = Arc::clone(&keys);
        let bridge = TerminalBridge::with_authorizer(Arc::new(move |node_id, boot_id| {
            auth_keys
                .get(node_id)
                .is_some_and(|cached| cached.boot_id == boot_id)
        }));
        let node_id = "a".repeat(64);
        let key = spawn_node_proto::SigningKey::from_seed(&[1u8; 32])
            .expect("seed")
            .public_key();
        keys.insert_with_name(
            &node_id,
            key,
            "b".repeat(32).as_str(),
            Some("orb".to_string()),
        );

        let new_boot = "b".repeat(32);
        let old_boot = "c".repeat(32);
        assert!(matches!(
            bridge.admit_upgrade_seq(&node_id, &new_boot, 1),
            UpgradeAdmission::Admitted(_)
        ));
        assert_eq!(
            bridge.admit_upgrade_seq(&node_id, &old_boot, 50),
            UpgradeAdmission::BeatFirst
        );
        assert_eq!(
            bridge.admit_upgrade_seq(&node_id, &new_boot, 1),
            UpgradeAdmission::Replay
        );
        assert!(matches!(
            bridge.admit_upgrade_seq(&node_id, &new_boot, 2),
            UpgradeAdmission::Admitted(_)
        ));
    }

    #[test]
    fn expired_authorization_terminates_live_session_and_hides_terminals() {
        let authorized = Arc::new(AtomicBool::new(true));
        let auth_flag = Arc::clone(&authorized);
        let bridge = Arc::new(TerminalBridge::with_authorizer(Arc::new(move |_, _| {
            auth_flag.load(Ordering::Acquire)
        })));
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let node_id = "a".repeat(64);
        let boot_id = "b".repeat(32);
        bridge.attach_node(&node_id, &boot_id, "orb", Box::new(gw_sock), Vec::new());

        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t1", true)],
        });
        node_sock
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();
        for _ in 0..50 {
            if !bridge.list_terminals(BridgeScope::All).is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(bridge.list_terminals(BridgeScope::All).len(), 1);

        authorized.store(false, Ordering::Release);
        assert!(bridge.list_terminals(BridgeScope::All).is_empty());
        let err = bridge
            .snapshot("orb", "t1", BridgeScope::All, Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(err.status, 503);

        // Poll loop aborts the unauthorized socket immediately without sending WS Close.
        let mut eof_buf = [0u8; 16];
        assert_eq!(node_sock.read(&mut eof_buf).unwrap_or(0), 0);
        bridge.drain(Duration::from_secs(2));
    }

    fn sample_raw_snapshot(local: &str, raw_vt: &str, turn: u64) -> RemoteRawSnapshot {
        RemoteRawSnapshot {
            local: local.to_string(),
            origin: TerminalOrigin::SpawnManaged {
                owner_session: "supervisor".to_string(),
                terminal_name: local.to_string(),
                workspace: None,
            },
            state: TerminalLiveState::Live { pid: Some(7) },
            cols: 80,
            rows: 24,
            title: None,
            raw_vt: Some(raw_vt.to_string()),
            raw_text: None,
            how: None,
            complete: true,
            why: None,
            osc_status: None,
            agent: None,
            agent_status: AgentStatus::Idle,
            turn,
        }
    }

    fn spawn_spoof_mac_node(
        mut node_mac: UnixStream,
        id_rx: mpsc::Receiver<String>,
        done_rx: mpsc::Receiver<()>,
    ) -> thread::JoinHandle<()> {
        use spawn_node_proto::terminal_bridge::{BridgeRpcResponse, BridgeSnapshotResponse};

        thread::spawn(move || {
            for seq in 1..=2u64 {
                let req_id = id_rx.recv().unwrap();
                let forged = if seq == 1 {
                    BridgeFrame::SnapshotResp(Box::new(BridgeSnapshotResponse {
                        id: req_id,
                        snapshot: Some(sample_raw_snapshot("forged", "forged", 99)),
                        error: None,
                    }))
                } else {
                    BridgeFrame::RpcResp(BridgeRpcResponse {
                        id: req_id,
                        result: Some(BridgeRpcResult::Keys {
                            status: Some("forged".to_string()),
                            turn: 99,
                        }),
                        error: None,
                    })
                };
                node_mac
                    .write_all(&mask_client_frame(
                        OPCODE_TEXT,
                        &encode_bridge_frame(&forged).unwrap(),
                    ))
                    .unwrap();
                let marker = BridgeFrame::Inventory(TerminalInventoryPush {
                    seq,
                    terminals: vec![sample_node_terminal(&format!("m{seq}"), true)],
                });
                node_mac
                    .write_all(&mask_client_frame(
                        OPCODE_TEXT,
                        &encode_bridge_frame(&marker).unwrap(),
                    ))
                    .unwrap();
                done_rx.recv().unwrap();
            }
        })
    }

    fn spawn_spoof_orb_node(
        bridge_orb: Arc<TerminalBridge>,
        mut node_orb: UnixStream,
        id_tx: mpsc::Sender<String>,
        done_tx: mpsc::Sender<()>,
    ) -> thread::JoinHandle<()> {
        use spawn_node_proto::terminal_bridge::{BridgeRpcResponse, BridgeSnapshotResponse};

        thread::spawn(move || {
            for step in 1..=2u64 {
                let (op, bytes) = read_server_ws_frame(&mut node_orb);
                assert_eq!(op, OPCODE_TEXT);
                let marker = format!("mac24/m{step}");
                let real = match parse_bridge_frame(&bytes).unwrap() {
                    BridgeFrame::SnapshotReq(req) => {
                        id_tx.send(req.id.clone()).unwrap();
                        wait_for_marker(&bridge_orb, &marker);
                        done_tx.send(()).unwrap();
                        BridgeFrame::SnapshotResp(Box::new(BridgeSnapshotResponse {
                            id: req.id,
                            snapshot: Some(sample_raw_snapshot("t1", "real", 2)),
                            error: None,
                        }))
                    }
                    BridgeFrame::RpcReq(req) => {
                        id_tx.send(req.id.clone()).unwrap();
                        wait_for_marker(&bridge_orb, &marker);
                        done_tx.send(()).unwrap();
                        BridgeFrame::RpcResp(BridgeRpcResponse {
                            id: req.id,
                            result: Some(BridgeRpcResult::Keys {
                                status: Some("idle".to_string()),
                                turn: 7,
                            }),
                            error: None,
                        })
                    }
                    other => panic!("unexpected frame: {other:?}"),
                };
                node_orb
                    .write_all(&mask_client_frame(
                        OPCODE_TEXT,
                        &encode_bridge_frame(&real).unwrap(),
                    ))
                    .unwrap();
            }
        })
    }

    fn wait_for_marker(bridge: &TerminalBridge, marker: &str) {
        for _ in 0..100 {
            if bridge
                .list_terminals(BridgeScope::All)
                .iter()
                .any(|t| t.address == marker)
            {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn cross_node_waiter_reply_spoofing_is_ignored() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_orb, node_orb) = UnixStream::pair().unwrap();
        let (gw_mac, node_mac) = UnixStream::pair().unwrap();
        for s in [&node_orb, &node_mac] {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        }
        bridge.attach_node(
            &"a".repeat(64),
            &"b".repeat(32),
            "orb",
            Box::new(gw_orb),
            Vec::new(),
        );
        bridge.attach_node(
            &"c".repeat(64),
            &"d".repeat(32),
            "mac24",
            Box::new(gw_mac),
            Vec::new(),
        );

        let (id_tx, id_rx) = mpsc::channel::<String>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mac_thread = spawn_spoof_mac_node(node_mac, id_rx, done_rx);
        let orb_thread = spawn_spoof_orb_node(Arc::clone(&bridge), node_orb, id_tx, done_tx);

        let snap = bridge
            .snapshot("orb", "t1", BridgeScope::All, Duration::from_secs(3))
            .unwrap();
        assert_eq!(snap.local, "t1");
        assert_eq!(snap.raw_vt.as_deref(), Some("real"));

        let rpc = bridge
            .rpc(
                "orb",
                "t1",
                BridgeScope::All,
                BridgeRpcCommand::Keys {
                    keys: vec!["Enter".to_string()],
                },
                Duration::from_secs(3),
            )
            .unwrap();
        assert!(matches!(rpc, BridgeRpcResult::Keys { turn: 7, .. }));

        orb_thread.join().unwrap();
        mac_thread.join().unwrap();
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn drain_and_concurrent_session_cleanup_never_deadlock() {
        let bridge = Arc::new(TerminalBridge::new());
        let mut keep_alive = Vec::new();
        for idx in 0..16u8 {
            let (gw_sock, node_sock) = UnixStream::pair().unwrap();
            let node_id = format!("{:064x}", u64::from(idx / 4) + 1);
            let boot_id = format!("{:032x}", u64::from(idx) + 1);
            bridge.attach_node(&node_id, &boot_id, "orb", Box::new(gw_sock), Vec::new());
            if idx % 3 == 0 {
                drop(node_sock);
            } else {
                keep_alive.push(node_sock);
            }
        }
        bridge.evict_node(&format!("{:064x}", 1));
        bridge.drain(Duration::from_secs(2));
        assert!(bridge.list_terminals(BridgeScope::All).is_empty());
    }

    #[test]
    fn prepare_attach_binds_session_id_and_reconnect_cancels_cleanly() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_1, mut node_1) = UnixStream::pair().unwrap();
        node_1
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_1
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let node_id = "a".repeat(64);
        bridge.attach_node(&node_id, &"b".repeat(32), "orb", Box::new(gw_1), Vec::new());

        let node_1_thread = thread::spawn(move || {
            let (op, bytes) = read_server_ws_frame(&mut node_1);
            assert_eq!(op, OPCODE_TEXT);
            let open = match parse_bridge_frame(&bytes).unwrap() {
                BridgeFrame::AttachOpen(open) => open,
                other => panic!("expected AttachOpen, got {other:?}"),
            };
            let ready = BridgeFrame::AttachReady(BridgeAttachReady {
                stream_id: open.stream_id.clone(),
                resize_notifications: true,
                error: None,
            });
            node_1
                .write_all(&mask_client_frame(
                    OPCODE_TEXT,
                    &encode_bridge_frame(&ready).unwrap(),
                ))
                .unwrap();
            let (op2, cancel_bytes) = read_server_ws_frame(&mut node_1);
            if op2 == OPCODE_TEXT {
                match parse_bridge_frame(&cancel_bytes).unwrap() {
                    BridgeFrame::AttachClose(close) => assert_eq!(close.stream_id, open.stream_id),
                    other => panic!("expected AttachClose, got {other:?}"),
                }
            } else {
                assert_eq!(op2, OPCODE_CLOSE);
            }
        });

        let pending = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                80,
                24,
                BridgeAttachMode::Observe,
                Duration::from_secs(2),
            )
            .unwrap();

        // Replace `orb` session between `prepare_attach` and `activate_attach`.
        let (gw_2, mut node_2) = UnixStream::pair().unwrap();
        bridge.attach_node(&node_id, &"c".repeat(32), "orb", Box::new(gw_2), Vec::new());

        let (gw_admin, mut caller_admin) = UnixStream::pair().unwrap();
        caller_admin
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        bridge.activate_attach(pending, Box::new(gw_admin), Vec::new());

        let mut buf = [0u8; 16];
        let n = caller_admin.read(&mut buf).unwrap_or(0);
        assert_eq!(n, 0, "stale pending attach must close admin relay");
        node_1_thread.join().unwrap();

        // New session must never receive AttachClose for session 1's stream.
        node_2
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let mut s2_buf = [0u8; 64];
        if let Ok(read_n) = node_2.read(&mut s2_buf) {
            assert!(
                !String::from_utf8_lossy(&s2_buf[..read_n]).contains("att_"),
                "session 2 must not see session 1 stream"
            );
        }
        bridge.drain(Duration::from_secs(2));
    }

    struct ControlledBridgeSocket {
        inner: UnixStream,
        block_write_once_or_flag: Arc<AtomicBool>,
        clear_after_one_block: bool,
        eof_unblocks_write: bool,
        eof_seen: Arc<AtomicBool>,
        allow_close_writes: bool,
        close_seen: AtomicBool,
        partial_write_remaining: usize,
        write_blocked: Arc<AtomicBool>,
    }

    impl ControlledBridgeSocket {
        fn blocking(
            inner: UnixStream,
            block_write_once_or_flag: Arc<AtomicBool>,
            clear_after_one_block: bool,
            write_blocked: Arc<AtomicBool>,
        ) -> Self {
            Self {
                inner,
                block_write_once_or_flag,
                clear_after_one_block,
                eof_unblocks_write: false,
                eof_seen: Arc::new(AtomicBool::new(false)),
                allow_close_writes: false,
                close_seen: AtomicBool::new(false),
                partial_write_remaining: 0,
                write_blocked,
            }
        }

        fn blocking_non_close(
            inner: UnixStream,
            block_write_once_or_flag: Arc<AtomicBool>,
            write_blocked: Arc<AtomicBool>,
        ) -> Self {
            Self {
                inner,
                block_write_once_or_flag,
                clear_after_one_block: false,
                eof_unblocks_write: false,
                eof_seen: Arc::new(AtomicBool::new(false)),
                allow_close_writes: true,
                close_seen: AtomicBool::new(false),
                partial_write_remaining: 0,
                write_blocked,
            }
        }

        fn partial_then_block_non_close(
            inner: UnixStream,
            prefix_len: usize,
            block_write_once_or_flag: Arc<AtomicBool>,
            write_blocked: Arc<AtomicBool>,
        ) -> Self {
            Self {
                inner,
                block_write_once_or_flag,
                clear_after_one_block: false,
                eof_unblocks_write: false,
                eof_seen: Arc::new(AtomicBool::new(false)),
                allow_close_writes: true,
                close_seen: AtomicBool::new(false),
                partial_write_remaining: prefix_len,
                write_blocked,
            }
        }

        fn until_eof(inner: UnixStream, write_blocked: Arc<AtomicBool>) -> Self {
            Self {
                inner,
                block_write_once_or_flag: Arc::new(AtomicBool::new(true)),
                clear_after_one_block: false,
                eof_unblocks_write: true,
                eof_seen: Arc::new(AtomicBool::new(false)),
                allow_close_writes: false,
                close_seen: AtomicBool::new(false),
                partial_write_remaining: 0,
                write_blocked,
            }
        }
    }

    impl std::os::fd::AsFd for ControlledBridgeSocket {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.inner.as_fd()
        }
    }

    impl Read for ControlledBridgeSocket {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let res = self.inner.read(buf);
            if matches!(res, Ok(0)) {
                self.eof_seen.store(true, Ordering::Release);
            }
            res
        }
    }

    impl Write for ControlledBridgeSocket {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.partial_write_remaining > 0 {
                let limit = buf.len().min(self.partial_write_remaining);
                let written = self.inner.write(&buf[..limit])?;
                self.partial_write_remaining -= written;
                return Ok(written);
            }
            let bypass_for_close = self.allow_close_writes
                && (buf.first().copied() == Some(0x80 | OPCODE_CLOSE)
                    || self.close_seen.load(Ordering::Acquire));
            if bypass_for_close {
                self.close_seen.store(true, Ordering::Release);
            }
            let blocked_by_eof =
                !(self.eof_unblocks_write && self.eof_seen.load(Ordering::Acquire));
            let blocked = !bypass_for_close
                && blocked_by_eof
                && if self.clear_after_one_block {
                    self.block_write_once_or_flag.swap(false, Ordering::AcqRel)
                } else {
                    self.block_write_once_or_flag.load(Ordering::Acquire)
                };
            if blocked {
                self.write_blocked.store(true, Ordering::Release);
                if !self.clear_after_one_block {
                    thread::sleep(Duration::from_millis(5));
                }
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "test backpressure",
                ));
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl BridgeSocket for ControlledBridgeSocket {
        fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
            self.inner.set_nonblocking(nonblocking)
        }

        fn shutdown_write(&self) -> io::Result<()> {
            self.inner.shutdown(std::net::Shutdown::Write)
        }

        fn shutdown_both(&self) -> io::Result<()> {
            self.inner.shutdown(std::net::Shutdown::Both)
        }
    }

    #[test]
    fn out_of_order_same_boot_upgrade_installation_does_not_displace_newer_session() {
        let bridge = Arc::new(TerminalBridge::new());
        let node_id = "a".repeat(64);
        let boot_id = "b".repeat(32);

        let UpgradeAdmission::Admitted(adm1) = bridge.admit_upgrade_seq(&node_id, &boot_id, 1)
        else {
            panic!("adm1 must admit");
        };
        let UpgradeAdmission::Admitted(adm2) = bridge.admit_upgrade_seq(&node_id, &boot_id, 2)
        else {
            panic!("adm2 must admit");
        };

        let (gw_2, mut node_2) = UnixStream::pair().unwrap();
        node_2
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        bridge.attach_admitted_node(&node_id, &boot_id, "orb", adm2, Box::new(gw_2), Vec::new());

        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t_new", true)],
        });
        node_2
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();
        wait_for_marker(&bridge, "orb/t_new");

        // Out-of-order delayed HTTP callback for adm1 arrives after adm2 is live.
        let (gw_1, mut node_1) = UnixStream::pair().unwrap();
        node_1
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        bridge.attach_admitted_node(&node_id, &boot_id, "orb", adm1, Box::new(gw_1), Vec::new());

        let mut eof_buf = [0u8; 16];
        assert_eq!(node_1.read(&mut eof_buf).unwrap_or(0), 0);
        thread::sleep(Duration::from_millis(50));
        assert!(
            bridge
                .list_terminals(BridgeScope::All)
                .iter()
                .any(|t| t.address == "orb/t_new"),
            "newer upgrade session adm2 must stay installed"
        );
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn admit_upgrade_seq_fails_closed_when_replay_table_is_full_of_live_entries() {
        let bridge = TerminalBridge::with_replay_cap(None, 2);
        let n1 = "1".repeat(64);
        let n2 = "2".repeat(64);
        let n3 = "3".repeat(64);
        let boot = "b".repeat(32);

        assert!(matches!(
            bridge.admit_upgrade_seq(&n1, &boot, 5),
            UpgradeAdmission::Admitted(_)
        ));
        assert!(matches!(
            bridge.admit_upgrade_seq(&n2, &boot, 1),
            UpgradeAdmission::Admitted(_)
        ));
        assert_eq!(
            bridge.admit_upgrade_seq(&n3, &boot, 1),
            UpgradeAdmission::Busy
        );
        // n1's watermark must never have been evicted.
        assert_eq!(
            bridge.admit_upgrade_seq(&n1, &boot, 5),
            UpgradeAdmission::Replay
        );
        assert!(matches!(
            bridge.admit_upgrade_seq(&n1, &boot, 6),
            UpgradeAdmission::Admitted(_)
        ));
    }

    #[test]
    fn evict_superseded_node_id_does_not_disconnect_reenrolled_replacement() {
        let bridge = Arc::new(TerminalBridge::new());
        let old_id = "1".repeat(64);
        let new_id = "2".repeat(64);
        let b1 = "a".repeat(32);
        let b2 = "b".repeat(32);

        let (gw_old, _node_old) = UnixStream::pair().unwrap();
        let (gw_new, mut node_new) = UnixStream::pair().unwrap();
        node_new
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_new
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        bridge.attach_node(&old_id, &b1, "orb", Box::new(gw_old), Vec::new());
        bridge.attach_node(&new_id, &b2, "orb", Box::new(gw_new), Vec::new());

        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t_rep", true)],
        });
        node_new
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();
        wait_for_marker(&bridge, "orb/t_rep");

        // Evicting old_id must NOT touch the re-enrolled replacement under "orb".
        bridge.evict_node(&old_id);
        thread::sleep(Duration::from_millis(50));
        assert!(
            bridge
                .list_terminals(BridgeScope::All)
                .iter()
                .any(|t| t.address == "orb/t_rep")
        );

        let responder = thread::spawn(move || {
            let (op, bytes) = read_server_ws_frame(&mut node_new);
            assert_eq!(op, OPCODE_TEXT);
            let BridgeFrame::RpcReq(req) = parse_bridge_frame(&bytes).unwrap() else {
                panic!("expected RpcReq");
            };
            let reply =
                BridgeFrame::RpcResp(spawn_node_proto::terminal_bridge::BridgeRpcResponse {
                    id: req.id,
                    result: Some(BridgeRpcResult::Keys {
                        status: Some("idle".to_string()),
                        turn: 42,
                    }),
                    error: None,
                });
            node_new
                .write_all(&mask_client_frame(
                    OPCODE_TEXT,
                    &encode_bridge_frame(&reply).unwrap(),
                ))
                .unwrap();
        });
        let res = bridge
            .rpc(
                "orb",
                "t_rep",
                BridgeScope::All,
                BridgeRpcCommand::Keys {
                    keys: vec!["Enter".to_string()],
                },
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(matches!(res, BridgeRpcResult::Keys { turn: 42, .. }));
        responder.join().unwrap();
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn authorization_failure_discards_queued_rpcs_without_flushing() {
        let authorized = Arc::new(AtomicBool::new(true));
        let auth_flag = Arc::clone(&authorized);
        let bridge = Arc::new(TerminalBridge::with_authorizer(Arc::new(move |_, _| {
            auth_flag.load(Ordering::Acquire)
        })));

        let block_write = Arc::new(AtomicBool::new(true));
        let write_blocked = Arc::new(AtomicBool::new(false));
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let node_id = "a".repeat(64);
        let boot_id = "b".repeat(32);
        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t1", true)],
        });
        node_sock
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();

        bridge.attach_node(
            &node_id,
            &boot_id,
            "orb",
            Box::new(ControlledBridgeSocket::blocking(
                gw_sock,
                Arc::clone(&block_write),
                false,
                Arc::clone(&write_blocked),
            )),
            Vec::new(),
        );
        wait_for_marker(&bridge, "orb/t1");

        let rpc_bridge = Arc::clone(&bridge);
        let rpc_handle = thread::spawn(move || {
            rpc_bridge.rpc(
                "orb",
                "t1",
                BridgeScope::All,
                BridgeRpcCommand::Send {
                    text: "MUST_NOT_TRANSMIT_AFTER_REVOKE".to_string(),
                    force: true,
                    only_if: None,
                    wait_timeout_ms: None,
                },
                Duration::from_secs(2),
            )
        });

        for _ in 0..100 {
            if write_blocked.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            write_blocked.load(Ordering::Acquire),
            "expected queued RPC write to hit controlled backpressure"
        );

        // Revoke authorization AND lift socket write block before triggering SessionCmd::Revoke.
        // If teardown flushes ws_tx, the queued payload would now write through to node_sock.
        authorized.store(false, Ordering::Release);
        block_write.store(false, Ordering::Release);
        bridge.evict_node(&node_id);

        let rpc_err = rpc_handle.join().unwrap().unwrap_err();
        assert_eq!(rpc_err.status, 503);

        let mut received = Vec::new();
        let _ = node_sock.read_to_end(&mut received);
        let text = String::from_utf8_lossy(&received);
        assert!(
            !text.contains("MUST_NOT_TRANSMIT_AFTER_REVOKE"),
            "revocation must discard queued RPCs instead of flushing: got {text:?}"
        );
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn timed_out_prepare_attach_reclaims_pending_stream_slot() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let node_id = "a".repeat(64);
        let boot_id = "b".repeat(32);
        bridge.attach_node(&node_id, &boot_id, "orb", Box::new(gw_sock), Vec::new());

        let node_thread = thread::spawn(move || {
            let mut ignored_opens = 0usize;
            loop {
                let (op, bytes) = read_server_ws_frame(&mut node_sock);
                if op == OPCODE_CLOSE {
                    break;
                }
                if op != OPCODE_TEXT {
                    continue;
                }
                match parse_bridge_frame(&bytes).unwrap() {
                    BridgeFrame::AttachOpen(open) => {
                        ignored_opens += 1;
                        if ignored_opens > MAX_STREAMS_PER_NODE + 2 {
                            let ready = BridgeFrame::AttachReady(BridgeAttachReady {
                                stream_id: open.stream_id,
                                resize_notifications: false,
                                error: None,
                            });
                            node_sock
                                .write_all(&mask_client_frame(
                                    OPCODE_TEXT,
                                    &encode_bridge_frame(&ready).unwrap(),
                                ))
                                .unwrap();
                            break;
                        }
                    }
                    BridgeFrame::AttachClose(_) => {}
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        });

        for _ in 0..(MAX_STREAMS_PER_NODE + 2) {
            let Err(err) = bridge.prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                80,
                24,
                BridgeAttachMode::Observe,
                Duration::from_millis(15),
            ) else {
                panic!("timed-out prepare_attach must return 504");
            };
            assert_eq!(err.status, 504);
        }

        let pending = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                80,
                24,
                BridgeAttachMode::Observe,
                Duration::from_secs(2),
            )
            .expect("timed-out pending_streams must not exhaust 32-stream cap");
        drop(pending);
        node_thread.join().unwrap();
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn orderly_eof_drains_final_binary_relay_output_before_closing_observer() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        bridge.attach_node(
            &"a".repeat(64),
            &"b".repeat(32),
            "orb",
            Box::new(gw_sock),
            Vec::new(),
        );

        let payload = vec![b'Z'; 64 * 1024];
        let payload_copy = payload.clone();
        let node_thread = thread::spawn(move || {
            let (op, bytes) = read_server_ws_frame(&mut node_sock);
            assert_eq!(op, OPCODE_TEXT);
            let BridgeFrame::AttachOpen(open) = parse_bridge_frame(&bytes).unwrap() else {
                panic!("expected AttachOpen");
            };
            let ready = BridgeFrame::AttachReady(BridgeAttachReady {
                stream_id: open.stream_id.clone(),
                resize_notifications: false,
                error: None,
            });
            node_sock
                .write_all(&mask_client_frame(
                    OPCODE_TEXT,
                    &encode_bridge_frame(&ready).unwrap(),
                ))
                .unwrap();

            // Wait for AttachCredit(1) proving ActivateStream has installed ControlledBridgeSocket,
            // then send final 64 KiB output + AttachClose followed immediately by orderly write FIN.
            let (op_c, credit_bytes) = read_server_ws_frame(&mut node_sock);
            assert_eq!(op_c, OPCODE_TEXT);
            assert!(matches!(
                parse_bridge_frame(&credit_bytes).unwrap(),
                BridgeFrame::AttachCredit(c) if c.bytes == 1
            ));
            let bin = encode_binary_frame(&open.stream_id, WIRE_DATA, &payload_copy).unwrap();
            let close = BridgeFrame::AttachClose(BridgeAttachClose {
                stream_id: open.stream_id,
                reason: "done".to_string(),
            });
            node_sock
                .write_all(&mask_client_frame(OPCODE_BINARY, &bin))
                .unwrap();
            node_sock
                .write_all(&mask_client_frame(
                    OPCODE_TEXT,
                    &encode_bridge_frame(&close).unwrap(),
                ))
                .unwrap();
            node_sock.shutdown(std::net::Shutdown::Write).unwrap();
        });

        let pending = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                80,
                24,
                BridgeAttachMode::Observe,
                Duration::from_secs(2),
            )
            .unwrap();
        let (gw_admin, mut caller_admin) = UnixStream::pair().unwrap();
        caller_admin
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let block_once = Arc::new(AtomicBool::new(true));
        let first_blocked = Arc::new(AtomicBool::new(false));
        bridge.activate_attach(
            pending,
            Box::new(ControlledBridgeSocket::blocking(
                gw_admin,
                block_once,
                true,
                Arc::clone(&first_blocked),
            )),
            Vec::new(),
        );
        caller_admin
            .write_all(&encode_herdr_wire(WIRE_CREDIT, &1u32.to_le_bytes()).unwrap())
            .unwrap();

        let mut received = Vec::new();
        caller_admin.read_to_end(&mut received).unwrap();
        node_thread.join().unwrap();

        assert!(
            first_blocked.load(Ordering::Acquire),
            "expected admin relay write to hit initial WouldBlock before EOF drain"
        );
        let expected_data = encode_herdr_wire(WIRE_DATA, &payload).unwrap();
        let expected_close = encode_herdr_wire(WIRE_CLOSE, b"done").unwrap();
        let mut expected = Vec::with_capacity(expected_data.len() + expected_close.len());
        expected.extend_from_slice(&expected_data);
        expected.extend_from_slice(&expected_close);
        assert_eq!(received, expected);
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn same_boot_replacement_discards_queued_rpcs_and_emits_close_only() {
        let bridge = Arc::new(TerminalBridge::new());
        let block_write = Arc::new(AtomicBool::new(true));
        let write_blocked = Arc::new(AtomicBool::new(false));
        let (gw_1, mut node_1) = UnixStream::pair().unwrap();
        node_1
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_1
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let node_id = "a".repeat(64);
        let boot_id = "b".repeat(32);
        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t1", true)],
        });
        node_1
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();
        bridge.attach_node(
            &node_id,
            &boot_id,
            "orb",
            Box::new(ControlledBridgeSocket::blocking_non_close(
                gw_1,
                Arc::clone(&block_write),
                Arc::clone(&write_blocked),
            )),
            Vec::new(),
        );
        wait_for_marker(&bridge, "orb/t1");

        let rpc_bridge = Arc::clone(&bridge);
        let rpc_handle = thread::spawn(move || {
            rpc_bridge.rpc(
                "orb",
                "t1",
                BridgeScope::All,
                BridgeRpcCommand::Keys {
                    keys: vec!["QUEUED_ON_DISPLACED".to_string()],
                },
                Duration::from_secs(2),
            )
        });
        for _ in 0..100 {
            if write_blocked.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(write_blocked.load(Ordering::Acquire));

        let (gw_2, _node_2) = UnixStream::pair().unwrap();
        bridge.attach_node(&node_id, &boot_id, "orb", Box::new(gw_2), Vec::new());
        block_write.store(false, Ordering::Release);

        assert_eq!(rpc_handle.join().unwrap().unwrap_err().status, 503);
        let (op, close_pl) = read_server_ws_frame(&mut node_1);
        assert_eq!(op, OPCODE_CLOSE);
        assert_eq!(close_pl, 1001u16.to_be_bytes());
        let mut rest = Vec::new();
        let _ = node_1.read_to_end(&mut rest);
        assert!(
            rest.is_empty(),
            "same-boot replacement must discard queued RPCs and emit only Close(1001), got {rest:?}"
        );
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn orderly_peer_eof_discards_queued_rpcs_and_emits_close_only() {
        let bridge = Arc::new(TerminalBridge::new());
        let write_blocked = Arc::new(AtomicBool::new(false));
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t1", true)],
        });
        node_sock
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();
        bridge.attach_node(
            &"c".repeat(64),
            &"d".repeat(32),
            "orb",
            Box::new(ControlledBridgeSocket::until_eof(
                gw_sock,
                Arc::clone(&write_blocked),
            )),
            Vec::new(),
        );
        wait_for_marker(&bridge, "orb/t1");

        let rpc_bridge = Arc::clone(&bridge);
        let rpc_handle = thread::spawn(move || {
            rpc_bridge.rpc(
                "orb",
                "t1",
                BridgeScope::All,
                BridgeRpcCommand::Keys {
                    keys: vec!["QUEUED_BEFORE_EOF".to_string()],
                },
                Duration::from_secs(2),
            )
        });
        for _ in 0..100 {
            if write_blocked.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(write_blocked.load(Ordering::Acquire));

        node_sock.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(rpc_handle.join().unwrap().unwrap_err().status, 503);

        let (op, close_pl) = read_server_ws_frame(&mut node_sock);
        assert_eq!(op, OPCODE_CLOSE);
        assert_eq!(close_pl, 1001u16.to_be_bytes());
        let mut rest = Vec::new();
        let _ = node_sock.read_to_end(&mut rest);
        assert!(
            rest.is_empty(),
            "unexpected trailing bytes after EOF Close: {rest:?}"
        );
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn key_cache_revocation_serializes_with_ws_writes() {
        let keys = Arc::new(crate::cache::KeyCache::default());
        let bridge = Arc::new(TerminalBridge::with_key_cache(Arc::clone(&keys)));
        let node_id = "e".repeat(64);
        let boot_id = "f".repeat(32);
        let key = spawn_node_proto::SigningKey::from_seed(&[3u8; 32])
            .unwrap()
            .public_key();
        keys.insert_with_name(&node_id, key, &boot_id, Some("orb".to_string()));

        let block_write = Arc::new(AtomicBool::new(true));
        let write_blocked = Arc::new(AtomicBool::new(false));
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t1", true)],
        });
        node_sock
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();

        bridge.attach_node(
            &node_id,
            &boot_id,
            "orb",
            Box::new(ControlledBridgeSocket::blocking(
                gw_sock,
                Arc::clone(&block_write),
                false,
                Arc::clone(&write_blocked),
            )),
            Vec::new(),
        );
        wait_for_marker(&bridge, "orb/t1");

        let rpc_bridge = Arc::clone(&bridge);
        let rpc_handle = thread::spawn(move || {
            rpc_bridge.rpc(
                "orb",
                "t1",
                BridgeScope::All,
                BridgeRpcCommand::Send {
                    text: "QUEUED_BEFORE_KEY_EVICT".to_string(),
                    force: true,
                    only_if: None,
                    wait_timeout_ms: None,
                },
                Duration::from_secs(2),
            )
        });
        for _ in 0..100 {
            if write_blocked.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(write_blocked.load(Ordering::Acquire));

        // Evict directly in KeyCache without calling bridge.evict_node, then clear backpressure.
        keys.evict(&node_id);
        block_write.store(false, Ordering::Release);

        assert_eq!(rpc_handle.join().unwrap().unwrap_err().status, 503);
        let mut received = Vec::new();
        let _ = node_sock.read_to_end(&mut received);
        assert!(
            received.is_empty(),
            "KeyCache revocation must prevent both queued RPCs and Close frames: got {:?}",
            String::from_utf8_lossy(&received)
        );
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn spawn_managed_only_rejects_external_snapshot_even_without_inventory() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        bridge.attach_node(
            &"a".repeat(64),
            &"b".repeat(32),
            "orb",
            Box::new(gw_sock),
            Vec::new(),
        );

        let responder = thread::spawn(move || {
            use spawn_node_proto::terminal_bridge::BridgeSnapshotResponse;
            for _ in 0..2 {
                let (op, bytes) = read_server_ws_frame(&mut node_sock);
                assert_eq!(op, OPCODE_TEXT);
                let BridgeFrame::SnapshotReq(req) = parse_bridge_frame(&bytes).unwrap() else {
                    panic!("expected SnapshotReq");
                };
                let mut ext_snap = sample_raw_snapshot("ext1", "secret-external", 1);
                ext_snap.origin = TerminalOrigin::External {};
                let resp = BridgeFrame::SnapshotResp(Box::new(BridgeSnapshotResponse {
                    id: req.id,
                    snapshot: Some(ext_snap),
                    error: None,
                }));
                node_sock
                    .write_all(&mask_client_frame(
                        OPCODE_TEXT,
                        &encode_bridge_frame(&resp).unwrap(),
                    ))
                    .unwrap();
            }
        });

        // No inventory exists yet: precheck passes, response origin enforcement must reject.
        let err = bridge
            .snapshot(
                "orb",
                "ext1",
                BridgeScope::SpawnManagedOnly,
                Duration::from_secs(2),
            )
            .unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.kind, "forbidden_external");

        let ok = bridge
            .snapshot("orb", "ext1", BridgeScope::All, Duration::from_secs(2))
            .unwrap();
        assert_eq!(ok.local, "ext1");

        responder.join().unwrap();
        bridge.drain(Duration::from_secs(2));
    }

    fn sync_ping_stream(sock: &mut UnixStream, ts: u64) {
        let ping = BridgeFrame::Ping { ts_ms: ts };
        sock.write_all(&mask_client_frame(
            OPCODE_TEXT,
            &encode_bridge_frame(&ping).unwrap(),
        ))
        .unwrap();
        let (op, bytes) = read_server_ws_frame(sock);
        assert_eq!(op, OPCODE_TEXT);
        assert!(matches!(
            parse_bridge_frame(&bytes).unwrap(),
            BridgeFrame::Pong { ts_ms } if ts_ms == ts
        ));
    }

    fn overflow_pending_stream_via_text_close(node_sock: &mut UnixStream) {
        let (first_op, first_open_bytes) = read_server_ws_frame(node_sock);
        assert_eq!(first_op, OPCODE_TEXT);
        let BridgeFrame::AttachOpen(first_open) = parse_bridge_frame(&first_open_bytes).unwrap()
        else {
            panic!("expected AttachOpen A");
        };
        let ready = BridgeFrame::AttachReady(BridgeAttachReady {
            stream_id: first_open.stream_id.clone(),
            resize_notifications: false,
            error: None,
        });
        node_sock
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&ready).unwrap(),
            ))
            .unwrap();

        let chunk = vec![b'X'; 240 * 1024];
        let bin = encode_binary_frame(&first_open.stream_id, WIRE_DATA, &chunk).unwrap();
        let bin_ws = mask_client_frame(OPCODE_BINARY, &bin);
        for idx in 0..4u64 {
            node_sock.write_all(&bin_ws).unwrap();
            sync_ping_stream(node_sock, idx + 1);
        }

        let close = BridgeFrame::AttachClose(BridgeAttachClose {
            stream_id: first_open.stream_id.clone(),
            reason: "r".repeat(256),
        });
        let close_ws = mask_client_frame(OPCODE_TEXT, &encode_bridge_frame(&close).unwrap());
        let mut batch = Vec::with_capacity(close_ws.len() * 260);
        for _ in 0..260 {
            batch.extend_from_slice(&close_ws);
        }
        node_sock.write_all(&batch).unwrap();

        let (overflow_op, overflow_bytes) = read_server_ws_frame(node_sock);
        assert_eq!(overflow_op, OPCODE_TEXT);
        match parse_bridge_frame(&overflow_bytes).unwrap() {
            BridgeFrame::AttachClose(c) => {
                assert_eq!(c.stream_id, first_open.stream_id);
                assert_eq!(c.reason, "pending relay buffer exceeded");
            }
            other => panic!("expected text overflow AttachClose, got {other:?}"),
        }
    }

    fn overflow_pending_stream_via_binary(node_sock: &mut UnixStream) {
        let (second_op, second_open_bytes) = read_server_ws_frame(node_sock);
        assert_eq!(second_op, OPCODE_TEXT);
        let BridgeFrame::AttachOpen(second_open) = parse_bridge_frame(&second_open_bytes).unwrap()
        else {
            panic!("expected AttachOpen B");
        };
        let ready = BridgeFrame::AttachReady(BridgeAttachReady {
            stream_id: second_open.stream_id.clone(),
            resize_notifications: false,
            error: None,
        });
        node_sock
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&ready).unwrap(),
            ))
            .unwrap();

        let chunk = vec![b'Y'; 220 * 1024];
        let bin = encode_binary_frame(&second_open.stream_id, WIRE_DATA, &chunk).unwrap();
        let bin_ws = mask_client_frame(OPCODE_BINARY, &bin);
        for idx in 0..5u64 {
            node_sock.write_all(&bin_ws).unwrap();
            if idx < 4 {
                sync_ping_stream(node_sock, 10 + idx);
            }
        }
        let (overflow_op, overflow_bytes) = read_server_ws_frame(node_sock);
        assert_eq!(overflow_op, OPCODE_TEXT);
        match parse_bridge_frame(&overflow_bytes).unwrap() {
            BridgeFrame::AttachClose(c) => {
                assert_eq!(c.stream_id, second_open.stream_id);
                assert_eq!(c.reason, "pending relay buffer exceeded");
            }
            other => panic!("expected binary overflow AttachClose, got {other:?}"),
        }
    }

    #[test]
    fn pending_attach_bounds_text_close_and_rejects_activation_after_overflow() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        bridge.attach_node(
            &"a".repeat(64),
            &"b".repeat(32),
            "orb",
            Box::new(gw_sock),
            Vec::new(),
        );

        let (stream_a_done_tx, stream_a_done_rx) = mpsc::channel::<()>();
        let node_thread = thread::spawn(move || {
            overflow_pending_stream_via_text_close(&mut node_sock);
            stream_a_done_tx.send(()).unwrap();
            overflow_pending_stream_via_binary(&mut node_sock);
        });

        let pending_a = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                80,
                24,
                BridgeAttachMode::Observe,
                Duration::from_secs(2),
            )
            .unwrap();
        stream_a_done_rx.recv().unwrap();
        let pending_b = bridge
            .prepare_attach(
                "orb",
                "t1",
                BridgeScope::All,
                80,
                24,
                BridgeAttachMode::Observe,
                Duration::from_secs(2),
            )
            .unwrap();
        node_thread.join().unwrap();

        for pending in [pending_a, pending_b] {
            let (gw_admin, mut caller_admin) = UnixStream::pair().unwrap();
            caller_admin
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            bridge.activate_attach(pending, Box::new(gw_admin), Vec::new());
            let mut buf = [0u8; 32];
            assert_eq!(
                caller_admin.read(&mut buf).unwrap_or(0),
                0,
                "overflowed pending stream activation must fail closed without an empty relay"
            );
        }
        bridge.drain(Duration::from_secs(2));
    }

    fn setup_partial_outbound_rpc_block(
        prefix_len: usize,
    ) -> (
        Arc<TerminalBridge>,
        UnixStream,
        thread::JoinHandle<Result<BridgeRpcResult, BridgeRpcError>>,
    ) {
        let bridge = Arc::new(TerminalBridge::new());
        let block_write = Arc::new(AtomicBool::new(true));
        let write_blocked = Arc::new(AtomicBool::new(false));
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![sample_node_terminal("t1", true)],
        });
        node_sock
            .write_all(&mask_client_frame(
                OPCODE_TEXT,
                &encode_bridge_frame(&inv).unwrap(),
            ))
            .unwrap();
        bridge.attach_node(
            &"d".repeat(64),
            &"e".repeat(32),
            "orb",
            Box::new(ControlledBridgeSocket::partial_then_block_non_close(
                gw_sock,
                prefix_len,
                block_write,
                Arc::clone(&write_blocked),
            )),
            Vec::new(),
        );
        wait_for_marker(&bridge, "orb/t1");

        let rpc_bridge = Arc::clone(&bridge);
        let rpc_handle = thread::spawn(move || {
            rpc_bridge.rpc(
                "orb",
                "t1",
                BridgeScope::All,
                BridgeRpcCommand::Keys {
                    keys: vec!["PARTIAL_OUTBOUND_RPC".to_string()],
                },
                Duration::from_secs(2),
            )
        });
        for _ in 0..100 {
            if write_blocked.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(write_blocked.load(Ordering::Acquire));
        (bridge, node_sock, rpc_handle)
    }

    #[test]
    fn partial_outbound_frame_teardown_skips_close_frame_on_shutdown() {
        let (bridge, mut node_sock, rpc_handle) = setup_partial_outbound_rpc_block(5);
        bridge.drain(Duration::from_secs(2));
        assert_eq!(rpc_handle.join().unwrap().unwrap_err().status, 503);

        let mut received = Vec::new();
        node_sock.read_to_end(&mut received).unwrap();
        assert_eq!(
            received.len(),
            5,
            "mid-frame teardown must not splice a Close frame or extra bytes: {received:?}"
        );
        assert_eq!(received[0], 0x80 | OPCODE_TEXT);
    }

    #[test]
    fn partial_outbound_frame_peer_close_skips_close_reply() {
        let (bridge, mut node_sock, rpc_handle) = setup_partial_outbound_rpc_block(5);
        node_sock
            .write_all(&mask_client_frame(OPCODE_CLOSE, &1000u16.to_be_bytes()))
            .unwrap();
        assert_eq!(rpc_handle.join().unwrap().unwrap_err().status, 503);

        let mut received = Vec::new();
        node_sock.read_to_end(&mut received).unwrap();
        assert_eq!(
            received.len(),
            5,
            "mid-frame peer Close must not splice a Close reply: {received:?}"
        );
        assert_eq!(received[0], 0x80 | OPCODE_TEXT);
        bridge.drain(Duration::from_secs(2));
    }

    #[test]
    fn unstarted_queued_frame_drain_emits_close_1001() {
        let (bridge, mut node_sock, rpc_handle) = setup_partial_outbound_rpc_block(0);
        bridge.drain(Duration::from_secs(2));
        assert_eq!(rpc_handle.join().unwrap().unwrap_err().status, 503);

        let (op, close_pl) = read_server_ws_frame(&mut node_sock);
        assert_eq!(op, OPCODE_CLOSE);
        assert_eq!(close_pl, 1001u16.to_be_bytes());
        let mut rest = Vec::new();
        node_sock.read_to_end(&mut rest).unwrap();
        assert!(
            rest.is_empty(),
            "unexpected trailing bytes after Close(1001): {rest:?}"
        );
    }

    fn external_snapshot_resp(id: String, local: String) -> BridgeFrame {
        BridgeFrame::SnapshotResp(Box::new(
            spawn_node_proto::terminal_bridge::BridgeSnapshotResponse {
                id,
                snapshot: Some(RemoteRawSnapshot {
                    local,
                    origin: TerminalOrigin::External {},
                    state: TerminalLiveState::Live { pid: Some(777) },
                    cols: 80,
                    rows: 24,
                    title: Some("agy".to_string()),
                    raw_vt: None,
                    raw_text: Some(String::new()),
                    how: Some("visible".to_string()),
                    complete: true,
                    why: None,
                    osc_status: None,
                    agent: Some("agy".to_string()),
                    agent_status: AgentStatus::Working,
                    turn: 1,
                }),
                error: None,
            },
        ))
    }

    #[test]
    fn external_origin_with_spawn_job_id_is_promoted_to_spawn_managed() {
        let bridge = Arc::new(TerminalBridge::new());
        let (gw_sock, mut node_sock) = UnixStream::pair().unwrap();
        node_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        node_sock
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        bridge.attach_node(
            &"c".repeat(64),
            &"d".repeat(32),
            "n252",
            Box::new(gw_sock),
            Vec::new(),
        );

        let mut job_term = sample_node_terminal("t60", false);
        job_term
            .labels
            .insert("spawn_terminal".to_string(), "t60".to_string());
        job_term
            .labels
            .insert("spawn_job_id".to_string(), "agent-job42".to_string());
        let inv = BridgeFrame::Inventory(TerminalInventoryPush {
            seq: 1,
            terminals: vec![job_term, sample_node_terminal("ext9", false)],
        });
        let inv_bytes = encode_bridge_frame(&inv).unwrap();
        node_sock
            .write_all(&mask_client_frame(OPCODE_TEXT, &inv_bytes))
            .unwrap();

        let mut managed = Vec::new();
        for _ in 0..50 {
            managed = bridge.list_terminals(BridgeScope::SpawnManagedOnly);
            if !managed.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].address, "n252/t60");
        assert!(matches!(
            managed[0].origin,
            TerminalOrigin::SpawnManaged { ref owner_session, ref terminal_name, .. }
                if owner_session == "spawn" && terminal_name == "t60"
        ));
        let all = bridge.list_terminals(BridgeScope::All);
        assert_eq!(all.len(), 2);
        let ext = all.iter().find(|t| t.address == "n252/ext9").unwrap();
        assert_eq!(ext.origin, TerminalOrigin::External {});

        let timeout = Duration::from_secs(2);
        let err = bridge
            .snapshot("n252", "ext9", BridgeScope::SpawnManagedOnly, timeout)
            .unwrap_err();
        assert_eq!(err.status, 403);

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let responder = thread::spawn(move || {
            let (op, bytes) = read_server_ws_frame(&mut node_sock);
            assert_eq!(op, OPCODE_TEXT);
            let BridgeFrame::SnapshotReq(req) = parse_bridge_frame(&bytes).unwrap() else {
                panic!("expected SnapshotReq");
            };
            let resp = external_snapshot_resp(req.id, req.local);
            let resp_bytes = encode_bridge_frame(&resp).unwrap();
            node_sock
                .write_all(&mask_client_frame(OPCODE_TEXT, &resp_bytes))
                .unwrap();
            let _ = done_rx.recv();
        });

        let snap = bridge
            .snapshot("n252", "t60", BridgeScope::SpawnManagedOnly, timeout)
            .unwrap();
        assert!(matches!(
            snap.origin,
            TerminalOrigin::SpawnManaged { ref owner_session, ref terminal_name, .. }
                if owner_session == "spawn" && terminal_name == "t60"
        ));
        let _ = done_tx.send(());
        responder.join().unwrap();
        bridge.drain(timeout);
    }
}
