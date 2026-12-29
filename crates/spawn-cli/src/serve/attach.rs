//! WebSocket observe/interactive attach for local and remote agent terminals.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{self, Read as _, Write as _};
use std::net::IpAddr;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::sockopt;
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use tiny_http::{Method, Request, Response};

use spawn_core::agent_events::{
    DiscoveryConfidence, EventFidelity, EventOrigin, FusedAgentEvent, FusedEventKind,
    FusedEventsReport, SessionDiscoveryMethod, SessionDiscoveryStatus, SummaryInput,
    fuse_all_agent_events, slice_events_after_key, summarize_agent_observability,
};
use spawn_core::id::{TerminalName, WorkspaceId};
use spawn_core::port::TerminalHost;
use spawn_core::tui::{
    DiscoveredTerminal, InterruptOutcome, InterruptReport, KeyChord, RawPlainSnapshot,
    RawStyledSnapshot, SPAWN_JOB_ID_LABEL, TerminalLiveState, TerminalOrigin, TuiAction,
    TuiActionOutcome, TuiSnapshot, WaitOutcome, WaitReason,
};
use spawn_host::herdr_global::{
    DiscoveryScope, GlobalErrorKind, GlobalHerdrError, HerdrAttachFrame, HerdrAttachStream,
    HerdrGlobalClient, SocketScope, herdr_events_from_snapshot,
    resolve_remote_snapshot_observation,
};
use spawn_node_proto::terminal_bridge::{
    ADMIN_RELAY_SUBPROTOCOL, AdminRpcBody, BridgeRpcCommand, BridgeRpcResult, BridgeScope,
    RemoteRawSnapshot, WIRE_CLOSE, WIRE_CREDIT, WIRE_DATA, WIRE_RESIZE, is_safe_local_terminal,
    is_safe_node_name,
};

use super::auth_token::{Clocks, StreamDeadline, StreamWindow, stream_window};
use super::device_auth::{self, DeviceLookup};
use super::ipc::reason_phrase;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnsureGuardianOutcome {
    pub(crate) local: String,
    pub(crate) status: String,
    pub(crate) engine: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) fallback: bool,
    pub(crate) fallback_reason: Option<String>,
}
use super::lock::lock;
use super::transport::{UpgradeOutcome, UpgradeRefused};
use super::{
    AccessDenied, Shared, dec_count, err, give_back_reader, json_response, not_allowed, now_ms,
    open_store, request_connection_upgrade, request_has_lazy_body, respond_terminal_json,
    respond_terminal_raw, session_id, static_header,
};

pub(super) const WS_SUBPROTOCOL: &str = "spawn-terminal.v1";
pub(super) const ATTACH_TICKET_ROUTE: &str = "/api/agents/:address/attach-ticket";
pub(super) const ATTACH_STREAM_ROUTE: &str = "/api/agents/:address/attach";
pub(super) const TICKET_BODY_REFUSE_DEADLINE: Duration = Duration::from_millis(500);
pub(super) const SHUTDOWN_DRAIN_WAIT: Duration = Duration::from_secs(3);

const TICKET_PROTOCOL_PREFIX: &str = "spawn-attach-ticket-";
const TICKET_TTL: Duration = Duration::from_secs(30);
const TICKET_MAP_CAP: usize = 256;
const WS_SLOTS: usize = 16;
const WS_PER_PEER: usize = 4;
const CLIENT_READ_CHUNK: usize = 16 * 1024;
const MAX_INBOUND_FRAME: usize = 64 * 1024 + 512;
const MAX_INBOUND_MESSAGE: usize = 64 * 1024 + 512;
const MAX_INPUT_DATA_BYTES: usize = 64 * 1024;
const MIN_RESIZE_COLS: u16 = 2;
const MAX_RESIZE_COLS: u16 = 500;
const MIN_RESIZE_ROWS: u16 = 2;
const MAX_RESIZE_ROWS: u16 = 200;
const OUT_FRAME_CHUNK: usize = 16 * 1024;
const OUTPUT_HIGH_WATER: usize = 4 * 1024 * 1024;
const TICK_MILLIS: u64 = 200;
const CLOSE_GRACE: Duration = Duration::from_secs(2);
const TICKET_BODY_LIMIT: usize = 4096;
const TICKET_BODY_READ_DEADLINE: Duration = Duration::from_secs(5);
const MAX_CLIENT_BUF: usize = 128 * 1024;
const MAX_ABORT_DRAIN_BYTES: usize = 1024 * 1024;
const MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;
const WS_COMPACT_AFTER_SENT: usize = 64 * 1024;
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);
const MAX_PIPELINED_UPGRADE: u64 = 128 * 1024;
const UPGRADE_LEASE_WAIT: Duration = Duration::from_secs(5);
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const PANE_LINES: usize = 120;
const ADMIN_BRIDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const ADMIN_BRIDGE_DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);
const ADMIN_BRIDGE_MAX_HTTP_BODY: usize = 512 * 1024;
const REMOTE_ATTACH_MAX_INBOUND: usize = 512 * 1024;
const REMOTE_ATTACH_MAX_FRAME_PAYLOAD: usize = 256 * 1024;
const REMOTE_ATTACH_MAX_OUTBOUND: usize = 128 * 1024;

const CLOSE_NORMAL: u16 = 1000;
const CLOSE_PROTOCOL: u16 = 1002;
const CLOSE_BAD_UTF8: u16 = 1007;
const CLOSE_POLICY: u16 = 1008;
const CLOSE_TOO_BIG: u16 = 1009;
const CLOSE_INTERNAL: u16 = 1011;
const CLOSE_DRAIN: u16 = 1012;

const OP_CONTINUATION: u8 = 0;
const OP_TEXT: u8 = 1;
const OP_BINARY: u8 = 2;
const OP_CLOSE: u8 = 8;
const OP_PING: u8 = 9;
const OP_PONG: u8 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortDrain {
    Eof,
    Pending,
    Capped,
}

fn drain_aborted_client(
    client: &mut std::net::TcpStream,
    scratch: &mut [u8],
    total_drained: &mut usize,
) -> AbortDrain {
    let cap_left = MAX_ABORT_DRAIN_BYTES.saturating_sub(*total_drained);
    if cap_left == 0 {
        return AbortDrain::Capped;
    }
    let read_len = scratch.len().min(cap_left);
    match client.read(&mut scratch[..read_len]) {
        Ok(0) => AbortDrain::Eof,
        Ok(read) => {
            *total_drained = total_drained.saturating_add(read);
            if *total_drained >= MAX_ABORT_DRAIN_BYTES {
                AbortDrain::Capped
            } else {
                AbortDrain::Pending
            }
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            AbortDrain::Pending
        }
        Err(_) => AbortDrain::Eof,
    }
}

fn turn_read_len(decoder_remaining: usize, bytes_read_this_turn: usize, chunk_len: usize) -> usize {
    decoder_remaining
        .min(MAX_CLIENT_BUF.saturating_sub(bytes_read_this_turn))
        .min(chunk_len)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachRoute {
    Ticket,
    Stream,
}

fn parse_attach_path(path: &str) -> Option<(AttachRoute, &str)> {
    let rest = path.strip_prefix("/api/agents/")?;
    for (suffix, route) in [
        ("/attach-ticket", AttachRoute::Ticket),
        ("/attach", AttachRoute::Stream),
    ] {
        if let Some(addr) = rest.strip_suffix(suffix)
            && !addr.is_empty()
            && !addr.contains('/')
        {
            return Some((route, addr));
        }
    }
    None
}

pub(super) fn is_attach_path(path: &str) -> bool {
    parse_attach_path(path).is_some()
}

pub(super) struct AttachSlot {
    peer: Option<IpAddr>,
}

struct AttachSlots {
    taken: AtomicUsize,
    peers: Mutex<HashMap<IpAddr, usize>>,
}

static ATTACH_SLOTS: LazyLock<AttachSlots> = LazyLock::new(|| AttachSlots {
    taken: AtomicUsize::new(0),
    peers: Mutex::new(HashMap::new()),
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachBusy {
    All,
    Peer,
}

impl AttachSlots {
    fn claim_global(&self) -> Result<(), AttachBusy> {
        self.taken
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < WS_SLOTS).then_some(n + 1)
            })
            .map(|_| ())
            .map_err(|_| AttachBusy::All)
    }

    fn take(&self, peer: Option<IpAddr>) -> Result<AttachSlot, AttachBusy> {
        let counted = peer
            .map(|ip| ip.to_canonical())
            .filter(|ip| !ip.is_loopback());
        if let Some(ip) = counted {
            let mut peers = lock(&self.peers);
            if *peers.get(&ip).unwrap_or(&0) >= WS_PER_PEER {
                return Err(AttachBusy::Peer);
            }
            self.claim_global()?;
            *peers.entry(ip).or_insert(0) += 1;
            Ok(AttachSlot { peer: Some(ip) })
        } else {
            self.claim_global()?;
            Ok(AttachSlot { peer: None })
        }
    }

    fn release(&self, peer: Option<IpAddr>) {
        self.taken.fetch_sub(1, Ordering::AcqRel);
        if let Some(ip) = peer {
            dec_count(&self.peers, &ip);
        }
    }
}

impl Drop for AttachSlot {
    fn drop(&mut self) {
        ATTACH_SLOTS.release(self.peer);
    }
}

pub(super) fn take_slot(peer: Option<IpAddr>) -> Result<AttachSlot, AttachBusy> {
    ATTACH_SLOTS.take(peer)
}

static DRAINING: AtomicBool = AtomicBool::new(false);

pub(super) fn drain_all() {
    DRAINING.store(true, Ordering::Release);
}

pub(super) fn draining() -> bool {
    DRAINING.load(Ordering::Acquire)
}

struct SessionRegistry {
    active: Mutex<usize>,
    changed: Condvar,
}

static SESSIONS: LazyLock<SessionRegistry> = LazyLock::new(|| SessionRegistry {
    active: Mutex::new(0),
    changed: Condvar::new(),
});

struct SessionGuard;

impl SessionGuard {
    fn enter() -> Self {
        let mut active = lock(&SESSIONS.active);
        *active = active.saturating_add(1);
        SESSIONS.changed.notify_all();
        Self
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut active = lock(&SESSIONS.active);
        *active = active.saturating_sub(1);
        SESSIONS.changed.notify_all();
    }
}

struct ActiveSession {
    herdr: UpstreamAttach,
    _slot: AttachSlot,
    _guard: SessionGuard,
}

pub(super) fn wait_drained(timeout: Duration) {
    let active = lock(&SESSIONS.active);
    let _ = SESSIONS
        .changed
        .wait_timeout_while(active, timeout, |count| *count > 0)
        .unwrap_or_else(PoisonError::into_inner);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::serve) enum AttachMode {
    Observe,
    Interactive,
}

impl AttachMode {
    const fn wire(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Interactive => "interactive",
        }
    }

    fn parse_wire(value: &str) -> Option<Self> {
        match value {
            "observe" => Some(Self::Observe),
            "interactive" => Some(Self::Interactive),
            _ => None,
        }
    }

    const fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AttachTicketRequestBody {
    mode: Option<String>,
}

fn parse_ticket_mode_body(body: &[u8]) -> Result<AttachMode, &'static str> {
    if body.is_empty() {
        return Ok(AttachMode::Observe);
    }
    let bad = "ticket body must be a JSON object with an optional \"mode\" string";
    let value: Value = serde_json::from_slice(body).map_err(|_| bad)?;
    if !value.is_object() {
        return Err("ticket body must be a JSON object");
    }
    let parsed: AttachTicketRequestBody = serde_json::from_value(value).map_err(|_| bad)?;
    match parsed.mode.as_deref() {
        None | Some("") => Ok(AttachMode::Observe),
        Some(raw) => {
            AttachMode::parse_wire(raw).ok_or("ticket mode must be \"observe\" or \"interactive\"")
        }
    }
}

fn parse_attach_stream_dims(query: &str) -> (u16, u16) {
    let (mut cols, mut rows) = (DEFAULT_COLS, DEFAULT_ROWS);
    for part in query.split('&').filter(|p| !p.is_empty()) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let Ok(number) = value.parse::<u32>() else {
            continue;
        };
        if key == "cols" {
            cols = u16::try_from(number.clamp(1, 512)).unwrap_or(DEFAULT_COLS);
        } else if key == "rows" {
            rows = u16::try_from(number.clamp(1, 256)).unwrap_or(DEFAULT_ROWS);
        }
    }
    (cols, rows)
}

#[derive(Debug, PartialEq, Eq)]
enum ClientControl {
    Ack(u64),
    Input(String),
    Resize { cols: u16, rows: u16 },
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum RawClientControl {
    Ack { bytes: u64 },
    Input { data: String },
    Resize { cols: u16, rows: u16 },
}

fn clamp_resize_dims(cols: u16, rows: u16) -> (u16, u16) {
    (
        cols.clamp(MIN_RESIZE_COLS, MAX_RESIZE_COLS),
        rows.clamp(MIN_RESIZE_ROWS, MAX_RESIZE_ROWS),
    )
}

fn parse_client_control(bytes: &[u8], mode: AttachMode) -> Result<ClientControl, &'static str> {
    let raw: RawClientControl =
        serde_json::from_slice(bytes).map_err(|_| "invalid attach control frame")?;
    match raw {
        RawClientControl::Ack { bytes } => Ok(ClientControl::Ack(bytes)),
        RawClientControl::Input { data } => {
            if !mode.is_interactive() {
                return Err("input frames are only accepted on an interactive ticket");
            }
            if data.is_empty() || data.len() > MAX_INPUT_DATA_BYTES {
                return Err("input \"data\" must be non-empty and within 64 KiB");
            }
            Ok(ClientControl::Input(data))
        }
        RawClientControl::Resize { cols, rows } => {
            if !mode.is_interactive() {
                return Err("resize frames are only accepted on an interactive ticket");
            }
            if !(MIN_RESIZE_COLS..=MAX_RESIZE_COLS).contains(&cols)
                || !(MIN_RESIZE_ROWS..=MAX_RESIZE_ROWS).contains(&rows)
            {
                return Err("resize bounds are cols 2..=500 and rows 2..=200");
            }
            Ok(ClientControl::Resize { cols, rows })
        }
    }
}

#[derive(Debug, Clone)]
struct Ticket {
    origin: String,
    address: String,
    mode: AttachMode,
    visibility: DiscoveryScope,
    deadline: StreamDeadline,
    device_hash: Option<String>,
    expires: Instant,
}

#[derive(Default)]
struct TicketMap {
    by_token: HashMap<String, Ticket>,
}

static TICKETS: LazyLock<Mutex<TicketMap>> = LazyLock::new(|| Mutex::new(TicketMap::default()));

impl TicketMap {
    fn insert(&mut self, token: String, ticket: Ticket, now: Instant) {
        self.by_token.retain(|_, existing| existing.expires > now);
        if self.by_token.len() >= TICKET_MAP_CAP
            && let Some(oldest) = self
                .by_token
                .iter()
                .min_by_key(|(_, t)| t.expires)
                .map(|(k, _)| k.clone())
        {
            self.by_token.remove(&oldest);
        }
        self.by_token.insert(token, ticket);
    }

    fn peek(&self, token: &str, now: Instant) -> Option<Ticket> {
        self.by_token
            .get(token)
            .filter(|t| t.expires > now)
            .cloned()
    }

    fn redeem(&mut self, token: &str, now: Instant) -> Option<Ticket> {
        let ticket = self.by_token.remove(token)?;
        (ticket.expires > now).then_some(ticket)
    }
}

fn mint_ticket_token() -> String {
    let mut bytes = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("ring SystemRandom fills 32 bytes");
    URL_SAFE_NO_PAD.encode(bytes)
}

fn valid_ticket_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn header_values<'a>(request: &'a Request, name: &'static str) -> Vec<&'a str> {
    request
        .headers()
        .iter()
        .filter(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
        .collect()
}

fn trim_ows(value: &str) -> &str {
    value.trim_matches(|c: char| c == ' ' || c == '\t')
}

fn first_connection_is_upgrade(values: &[&str]) -> bool {
    values.first().is_some_and(|first| {
        first
            .split(',')
            .any(|t| trim_ows(t).eq_ignore_ascii_case("upgrade"))
    })
}

fn canonical_origin_key(origin: &str, https_request: bool) -> Option<String> {
    let raw = origin.trim();
    let (scheme, default_port, authority) = if let Some(rest) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("HTTPS://"))
    {
        ("https", 443_u16, rest)
    } else if !https_request
        && let Some(rest) = raw
            .strip_prefix("http://")
            .or_else(|| raw.strip_prefix("HTTP://"))
    {
        ("http", 80_u16, rest)
    } else {
        return None;
    };
    let (host, explicit_port) = device_auth::split_host_and_port(authority)?;
    let port = explicit_port.unwrap_or(default_port);
    (port != 0).then(|| format!("{scheme}://{}:{port}", host.to_ascii_lowercase()))
}

fn strict_origin_key(request: &Request) -> Option<String> {
    let origins = header_values(request, "Origin");
    let hosts = header_values(request, "Host");
    if origins.len() != 1 || hosts.len() != 1 {
        return None;
    }
    let (raw_origin, host) = (origins[0], hosts[0]);
    if raw_origin.trim().is_empty() || raw_origin.trim() == "null" || host.trim().is_empty() {
        return None;
    }
    let https = device_auth::is_https_request(request);
    if !device_auth::origin_names_host(Some(host), Some(raw_origin), https) {
        return None;
    }
    canonical_origin_key(raw_origin, https)
}

fn websocket_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.trim().as_bytes());
    hasher.update(WS_GUID.as_bytes());
    STANDARD.encode(hasher.finalize())
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn strict_protocol_tokens(values: &[&str]) -> Result<Vec<String>, (u16, &'static str)> {
    let mut entries = Vec::new();
    for value in values {
        for token in value.split(',') {
            let token = trim_ows(token);
            if token.is_empty() || !token.bytes().all(is_token_char) {
                return Err((
                    400,
                    "Sec-WebSocket-Protocol contains an empty or malformed token",
                ));
            }
            entries.push(token.to_owned());
        }
    }
    Ok(entries)
}

fn strict_protocol_entries(request: &Request) -> Result<Vec<String>, (u16, &'static str)> {
    strict_protocol_tokens(&header_values(request, "Sec-WebSocket-Protocol"))
}

fn validate_upgrade(request: &Request) -> Result<String, (u16, &'static str)> {
    if request.http_version() != &tiny_http::HTTPVersion(1, 1) {
        return Err((400, "HTTP/1.1 is required for the WebSocket upgrade"));
    }
    let upgrades = header_values(request, "Upgrade");
    if upgrades.len() != 1 || !trim_ows(upgrades[0]).eq_ignore_ascii_case("websocket") {
        return Err((400, "Upgrade: websocket is required"));
    }
    if !first_connection_is_upgrade(&header_values(request, "Connection")) {
        return Err((400, "Connection must contain upgrade"));
    }
    let versions = header_values(request, "Sec-WebSocket-Version");
    if versions.len() != 1 || trim_ows(versions[0]) != "13" {
        return Err((400, "Sec-WebSocket-Version: 13 is required"));
    }
    let keys = header_values(request, "Sec-WebSocket-Key");
    if keys.len() != 1 {
        return Err((400, "Sec-WebSocket-Key is required"));
    }
    let key = trim_ows(keys[0]);
    let decoded = STANDARD
        .decode(key)
        .map_err(|_| (400_u16, "Sec-WebSocket-Key is not valid base64"))?;
    if decoded.len() != 16 {
        return Err((400, "Sec-WebSocket-Key must decode to 16 bytes"));
    }
    Ok(key.to_owned())
}

fn respond_json_error(request: Request, status: u16, message: &str) -> Result<(), String> {
    request
        .respond(json_response(status, &json!({ "error": message })))
        .map_err(|e| e.to_string())
}

fn route_terminal_json(
    request: Request,
    client: Option<&super::transport::Client>,
    status: u16,
    message: &str,
    extra_headers: &[(&str, &str)],
) -> Result<(), String> {
    if let Some(client) = client
        && request_has_lazy_body(&request)
    {
        super::capture_server_error(status, message);
        let body = serde_json::to_vec(&json!({ "error": message }))
            .map_err(|e| format!("encode refusal JSON: {e}"))?;
        return respond_terminal_raw(
            request,
            &client.abort,
            &super::TerminalReply {
                status,
                reason: reason_phrase(status),
                body: &body,
                content_type: "application/json; charset=utf-8",
                extra_headers,
            },
            TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    if status == 405
        && let Some((_, allow)) = extra_headers.first()
    {
        return request
            .respond(not_allowed(match *allow {
                "POST" => "POST",
                _ => "GET",
            }))
            .map_err(|e| e.to_string());
    }
    respond_json_error(request, status, message)
}

fn route_early_json(
    request: Request,
    client: Option<&super::transport::Client>,
    status: u16,
    message: &str,
) -> Result<(), String> {
    route_terminal_json(request, client, status, message, &[])
}

fn route_method_not_allowed(
    request: Request,
    client: Option<&super::transport::Client>,
    allow: &'static str,
) -> Result<(), String> {
    let message = format!("method not allowed: this path takes {allow} only");
    route_terminal_json(request, client, 405, &message, &[("Allow", allow)])
}

#[derive(Debug)]
enum TicketBodyError {
    TooLarge,
    ReadFailed(io::Error),
}

fn read_ticket_body_from(reader: &mut dyn io::Read) -> Result<Vec<u8>, TicketBodyError> {
    let mut body = Vec::new();
    let cap = u64::try_from(TICKET_BODY_LIMIT + 1).unwrap_or(u64::MAX);
    io::Read::take(reader, cap)
        .read_to_end(&mut body)
        .map_err(TicketBodyError::ReadFailed)?;
    if body.len() > TICKET_BODY_LIMIT {
        return Err(TicketBodyError::TooLarge);
    }
    Ok(body)
}

fn ticket_body_length_matches(declared: usize, actual: usize) -> bool {
    declared == actual
}

#[derive(Clone)]
struct GatewayBridgeInner {
    addr: std::net::SocketAddr,
    token: crate::config::SecretString,
}

#[derive(Clone)]
pub(crate) struct GatewayBridgeClient(Arc<GatewayBridgeInner>);

impl std::fmt::Debug for GatewayBridgeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayBridgeClient")
            .field("addr", &self.0.addr)
            .finish_non_exhaustive()
    }
}

fn check_remote_addr(node: &str, local: &str) -> Result<(), (u16, String)> {
    if is_safe_node_name(node) && is_safe_local_terminal(local) {
        Ok(())
    } else {
        Err((400, "invalid remote terminal address".to_string()))
    }
}

fn excerpt_lines(engine: Option<&str>, raw: &str) -> Vec<String> {
    let mut lines: Vec<String> = spawn_core::driver::excerpt_for(engine, raw)
        .lines()
        .map(str::to_string)
        .collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines
}

fn parse_http_status(header_text: &str, label: &str) -> Result<u16, (u16, String)> {
    header_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| (502, format!("{label} invalid status line")))
}

fn extract_bridge_error(payload: &[u8], status: u16, label: &str) -> String {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{label} returned HTTP {status}"))
}

impl GatewayBridgeClient {
    pub(crate) fn from_config(
        config: crate::config::GatewayAdminBridgeConfig,
    ) -> Result<Self, String> {
        let shape = || {
            "SPAWN_NODE_GATEWAY_ADMIN_URL must be http://<loopback ip>:<port> (127.0.0.1 or [::1])"
                .to_string()
        };
        let rest = config
            .url
            .trim()
            .strip_prefix("http://")
            .ok_or_else(shape)?;
        let addr: std::net::SocketAddr = rest
            .strip_suffix('/')
            .unwrap_or(rest)
            .parse()
            .map_err(|_| shape())?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(shape());
        }
        Ok(Self(Arc::new(GatewayBridgeInner {
            addr,
            token: config.token,
        })))
    }

    pub(crate) fn addr(&self) -> std::net::SocketAddr {
        self.0.addr
    }

    pub(crate) fn split_remote_address(address: &str) -> Option<(&str, &str)> {
        let (node, local) = address.split_once('/')?;
        (is_safe_node_name(node) && is_safe_local_terminal(local)).then_some((node, local))
    }

    fn scope_query(scope: DiscoveryScope) -> &'static str {
        match scope {
            DiscoveryScope::SpawnManagedOnly => "spawn_managed_only",
            DiscoveryScope::All => "all",
        }
    }

    fn connect_bridge(
        &self,
        read_timeout: Duration,
        label: &str,
    ) -> Result<std::net::TcpStream, (u16, String)> {
        let stream =
            std::net::TcpStream::connect_timeout(&self.0.addr, ADMIN_BRIDGE_CONNECT_TIMEOUT)
                .map_err(|e| (503, format!("{label} connect: {e}")))?;
        let _ = stream.set_read_timeout(Some(read_timeout));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        Ok(stream)
    }

    fn bridge_request_head(&self, method: &str, path: &str, tail: &str) -> String {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n{tail}",
            self.0.addr,
            self.0.token.expose_secret()
        )
    }

    fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        read_timeout: Duration,
    ) -> Result<Vec<u8>, (u16, String)> {
        let mut stream = self.connect_bridge(read_timeout, "terminal bridge")?;
        let tail = match body {
            Some(bytes) => format!(
                "Connection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                bytes.len()
            ),
            None => "Connection: close\r\nContent-Length: 0\r\n\r\n".to_string(),
        };
        let head = self.bridge_request_head(method, path, &tail);
        stream
            .write_all(head.as_bytes())
            .and_then(|()| body.map_or(Ok(()), |b| stream.write_all(b)))
            .and_then(|()| stream.flush())
            .map_err(|e| (503, format!("terminal bridge write: {e}")))?;
        let mut raw = Vec::new();
        let read = (&mut stream)
            .take(u64::try_from(ADMIN_BRIDGE_MAX_HTTP_BODY + 16 * 1024).unwrap_or(u64::MAX))
            .read_to_end(&mut raw)
            .map_err(|e| (502, format!("terminal bridge read: {e}")))?;
        let sep = raw[..read]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| (502, "terminal bridge truncated response head".to_string()))?;
        let header_text = std::str::from_utf8(&raw[..sep])
            .map_err(|_| (502, "terminal bridge invalid response headers".to_string()))?;
        let status = parse_http_status(header_text, "terminal bridge")?;
        let content_length = header_text.lines().skip(1).find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.trim()
                .eq_ignore_ascii_case("Content-Length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        });
        let payload = &raw[sep + 4..];
        if let Some(declared) = content_length
            && (declared > ADMIN_BRIDGE_MAX_HTTP_BODY || payload.len() != declared)
        {
            return Err((502, "terminal bridge body length mismatch".to_string()));
        }
        if status == 200 {
            return Ok(payload.to_vec());
        }
        Err((
            status,
            extract_bridge_error(payload, status, "terminal bridge"),
        ))
    }

    pub(crate) fn list_terminals(
        &self,
        include_exited: bool,
        scope: DiscoveryScope,
    ) -> Result<Vec<DiscoveredTerminal>, (u16, String)> {
        #[derive(serde::Deserialize)]
        struct ListPayload {
            terminals: Vec<DiscoveredTerminal>,
        }
        let path = format!("/internal/v1/terminals?scope={}", Self::scope_query(scope));
        let bytes = self.request_json("GET", &path, None, ADMIN_BRIDGE_DEFAULT_TIMEOUT)?;
        let parsed: ListPayload = serde_json::from_slice(&bytes)
            .map_err(|e| (502, format!("decode remote terminal list: {e}")))?;
        Ok(if include_exited {
            parsed.terminals
        } else {
            parsed
                .terminals
                .into_iter()
                .filter(|t| matches!(t.state, TerminalLiveState::Live { .. }))
                .collect()
        })
    }

    pub(crate) fn fetch_raw_snapshot(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
    ) -> Result<RemoteRawSnapshot, (u16, String)> {
        check_remote_addr(node, local)?;
        let path = format!(
            "/internal/v1/terminals/{node}/{local}/snapshot?scope={}",
            Self::scope_query(scope)
        );
        let bytes = self.request_json("GET", &path, None, ADMIN_BRIDGE_DEFAULT_TIMEOUT)?;
        let raw: RemoteRawSnapshot = serde_json::from_slice(&bytes)
            .map_err(|e| (502, format!("decode remote snapshot: {e}")))?;
        if raw.validate().is_err() || raw.local != local {
            return Err((
                502,
                "remote snapshot failed structural validation".to_string(),
            ));
        }
        if scope == DiscoveryScope::SpawnManagedOnly
            && !matches!(raw.origin, TerminalOrigin::SpawnManaged { .. })
        {
            return Err((
                403,
                format!(
                    "forbidden: read-only viewer cannot access external terminal {node}/{local}"
                ),
            ));
        }
        Ok(raw)
    }

    pub(crate) fn raw_snapshot_to_tui(node: &str, raw: RemoteRawSnapshot) -> TuiSnapshot {
        let canonical = format!("{node}/{}", raw.local);
        let is_t3 = raw.how.as_deref() == Some("t3_code") || raw.t3_json.is_some();
        let osc_json = raw
            .osc_status
            .as_ref()
            .map(spawn_node_proto::terminal_bridge::BridgeOscStatus::to_json_value);
        if let Some(vt) = raw.raw_vt.as_deref()
            && matches!(raw.state, TerminalLiveState::Live { .. })
        {
            return TuiSnapshot::from_styled_vt_observed(
                RawStyledSnapshot {
                    address: &canonical,
                    cols: raw.cols,
                    rows: raw.rows,
                    live_state: raw.state,
                    title: raw.title.as_deref(),
                    raw_vt: vt,
                },
                |plain_lines| {
                    if is_t3 {
                        return spawn_core::tui::SnapshotObservation {
                            agent: raw.agent.clone().filter(|s| !s.is_empty()),
                            agent_status: raw.agent_status,
                            rule: Some("t3_code".to_string()),
                            blocker_visible: raw.agent_status
                                == spawn_core::port::AgentStatus::Blocked,
                        };
                    }
                    resolve_remote_snapshot_observation(
                        &plain_lines.join("\n"),
                        osc_json.as_ref(),
                        raw.agent.as_deref(),
                        raw.agent_status,
                    )
                },
            )
            .with_t3_json(raw.t3_json)
            .with_agent_phase(raw.agent_phase);
        }
        let plain_text = raw.raw_text.as_deref().unwrap_or("");
        let (agent, agent_status, rule, blocker_visible) = if is_t3 {
            (
                raw.agent.filter(|s| !s.is_empty()),
                raw.agent_status,
                Some("t3_code".to_string()),
                raw.agent_status == spawn_core::port::AgentStatus::Blocked,
            )
        } else {
            let obs = resolve_remote_snapshot_observation(
                plain_text,
                osc_json.as_ref(),
                raw.agent.as_deref(),
                raw.agent_status,
            );
            (obs.agent, obs.agent_status, obs.rule, obs.blocker_visible)
        };
        TuiSnapshot::from_plain_text(RawPlainSnapshot {
            address: &canonical,
            cols: raw.cols,
            rows: raw.rows,
            live_state: raw.state,
            how: raw.how.as_deref().unwrap_or("visible"),
            complete: raw.complete,
            why: raw.why.as_deref(),
            title: raw.title.as_deref(),
            raw_text: plain_text,
            agent: agent.as_deref(),
            agent_status,
            rule: rule.as_deref(),
            blocker_visible,
        })
        .with_t3_json(raw.t3_json)
        .with_agent_phase(raw.agent_phase)
    }

    pub(crate) fn snapshot(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
    ) -> Result<TuiSnapshot, (u16, String)> {
        Ok(Self::raw_snapshot_to_tui(
            node,
            self.fetch_raw_snapshot(node, local, scope)?,
        ))
    }

    pub(crate) fn is_observe_only_remote(
        &self,
        node: &str,
        local: &str,
    ) -> Result<bool, (u16, String)> {
        let canonical = format!("{node}/{local}");
        self.list_terminals(true, DiscoveryScope::All).map(|list| {
            list.into_iter().any(|t| {
                t.address == canonical
                    && t.labels.get("spawn.control").map(String::as_str) == Some("observe_only")
            })
        })
    }

    pub(crate) fn events_with_origin(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
        limit: usize,
        after_key: Option<&str>,
    ) -> Result<(TerminalOrigin, FusedEventsReport), (u16, String)> {
        self.events_with_observed(node, local, scope, limit, after_key, &[])
    }

    pub(crate) fn events(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
        limit: usize,
        after_key: Option<&str>,
    ) -> Result<FusedEventsReport, (u16, String)> {
        self.events_with_origin(node, local, scope, limit, after_key)
            .map(|(_, report)| report)
    }

    pub(crate) fn events_with_observed(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
        limit: usize,
        after_key: Option<&str>,
        persisted: &[spawn_postgres::ObservedEventRow],
    ) -> Result<(TerminalOrigin, FusedEventsReport), (u16, String)> {
        let raw = self.fetch_raw_snapshot(node, local, scope)?;
        let origin = raw.origin.clone();
        let is_live = matches!(raw.state, TerminalLiveState::Live { .. });
        let has_osc = raw.osc_status.is_some();
        let snap = Self::raw_snapshot_to_tui(node, raw);
        let mut herdr_events = herdr_events_from_snapshot(&snap, is_live);
        let (mut session_events, mut control_events) = (Vec::new(), Vec::new());
        let (mut obs_engine, mut persisted_count) = (None, 0usize);
        for row in persisted {
            if let Some((eng, ev)) = observed_row_to_fused(row) {
                if obs_engine.is_none() {
                    obs_engine = eng;
                }
                persisted_count += 1;
                if ev.origins.contains(&EventOrigin::NativeSession)
                    || ev.fidelity == EventFidelity::SessionEnriched
                {
                    session_events.push(ev);
                } else if ev.origins.contains(&EventOrigin::SpawnControl) {
                    control_events.push(ev);
                } else {
                    herdr_events.push(ev);
                }
            }
        }
        let full_events = fuse_all_agent_events(herdr_events, session_events, control_events);
        let fidelity = if full_events
            .iter()
            .any(|e| e.fidelity == EventFidelity::SessionEnriched)
        {
            EventFidelity::SessionEnriched
        } else if full_events
            .iter()
            .any(|e| e.fidelity == EventFidelity::ControlOnly)
        {
            EventFidelity::ControlOnly
        } else {
            EventFidelity::ScreenOnly
        };
        let discovery_status = if persisted_count > 0 {
            SessionDiscoveryStatus::Attached {
                method: SessionDiscoveryMethod::DriverHint,
                confidence: DiscoveryConfidence::MatchedMetadata,
            }
        } else {
            SessionDiscoveryStatus::RemoteTerminalUnscanned {}
        };
        let now_ms = Some(super::now_ms());
        let summary = summarize_agent_observability(&SummaryInput {
            events: &full_events,
            is_live,
            agent_status: snap.agent_status(),
            active_rule: snap.rule(),
            has_osc_signal: has_osc,
            process_tree: None,
            discovery_status,
            now_ms,
        });
        let (events, latest_key, truncated, cursor_reset) =
            slice_events_after_key(full_events, after_key, limit.clamp(1, 1000));
        Ok((
            origin,
            FusedEventsReport {
                address: snap.address().to_string(),
                engine: snap.agent().map(str::to_string).or(obs_engine),
                session: None,
                fidelity,
                summary,
                process_tree: None,
                latest_key,
                cursor_reset,
                count: events.len(),
                truncated,
                events,
            },
        ))
    }

    pub(crate) fn capture_remote_pane(
        &self,
        session_id: &str,
        exec_id: &str,
        terminal_name_want: &str,
        agent_id: Option<&str>,
        engine: Option<&str>,
    ) -> (Option<String>, Vec<String>) {
        let Ok(terminals) = self.list_terminals(false, DiscoveryScope::SpawnManagedOnly) else {
            return (None, Vec::new());
        };
        let Some(found) = match_remote_pane_terminal(
            &terminals,
            session_id,
            exec_id,
            terminal_name_want,
            agent_id,
        ) else {
            return (None, Vec::new());
        };
        let addr = found.address.clone();
        let Some((node, local)) = Self::split_remote_address(&addr) else {
            return (Some(addr), Vec::new());
        };
        let Ok(snap) = self.snapshot(node, local, DiscoveryScope::SpawnManagedOnly) else {
            return (Some(addr), Vec::new());
        };
        (Some(addr), excerpt_lines(engine, &snap.plain_text()))
    }

    pub(crate) fn remote_job_execution_id(
        &self,
        address: &str,
        local: &str,
        scope: DiscoveryScope,
    ) -> Option<String> {
        if local.starts_with("agent-") {
            return Some(format!("exec_{local}"));
        }
        self.list_terminals(true, scope)
            .ok()
            .and_then(|list| {
                list.into_iter()
                    .find(|t| t.address == address)
                    .and_then(|t| t.labels.get(SPAWN_JOB_ID_LABEL).cloned())
            })
            .map(|j| format!("exec_{j}"))
    }

    fn verify_remote_guard(
        &self,
        node: &str,
        local: &str,
        expected: Option<spawn_core::tui::ScreenGuard>,
    ) -> Result<(), (u16, String)> {
        let Some(want) = expected else {
            return Ok(());
        };
        let actual = self.snapshot(node, local, DiscoveryScope::All)?;
        if !actual.selection_observable() {
            return Err((
                409,
                format!(
                    "unobservable_selection: terminal {node}/{local} guarded mutation rejected under PlainTextOnly fidelity"
                ),
            ));
        }
        let got = actual.guard();
        if got != want {
            return Err((
                409,
                format!(
                    "guard_mismatch: terminal {node}/{local} screen changed (expected {want}, got {got})"
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn execute(
        &self,
        node: &str,
        local: &str,
        action: &TuiAction,
    ) -> Result<TuiActionOutcome, (u16, String)> {
        check_remote_addr(node, local)?;
        let (command, timeout) = self.build_rpc_command(node, local, action)?;
        let req_body = serde_json::to_vec(&AdminRpcBody {
            scope: BridgeScope::All,
            command,
        })
        .map_err(|e| (500, format!("encode remote rpc body: {e}")))?;
        let resp_bytes = self.request_json(
            "POST",
            &format!("/internal/v1/terminals/{node}/{local}/rpc"),
            Some(&req_body),
            timeout,
        )?;
        let res: BridgeRpcResult = serde_json::from_slice(&resp_bytes)
            .map_err(|e| (502, format!("decode remote rpc result: {e}")))?;
        Self::decode_rpc_result(node, res)
    }

    pub(crate) fn ensure_guardian(
        &self,
        node: &str,
    ) -> Result<EnsureGuardianOutcome, (u16, String)> {
        if !is_safe_node_name(node) {
            return Err((400, format!("invalid node name: {node}")));
        }
        let req_body = serde_json::to_vec(&AdminRpcBody {
            scope: BridgeScope::All,
            command: BridgeRpcCommand::EnsureGuardian {},
        })
        .map_err(|e| (500, format!("encode guardian.ensure rpc body: {e}")))?;
        let resp_bytes = self.request_json(
            "POST",
            &format!(
                "/internal/v1/terminals/{node}/{}/rpc",
                spawn_node_proto::terminal_bridge::GUARDIAN_RPC_LOCAL
            ),
            Some(&req_body),
            Duration::from_secs(20),
        )?;
        let res: BridgeRpcResult = serde_json::from_slice(&resp_bytes)
            .map_err(|e| (502, format!("decode guardian.ensure rpc result: {e}")))?;
        res.validate()
            .map_err(|e| (502, format!("invalid guardian.ensure rpc result: {e}")))?;
        match res {
            BridgeRpcResult::EnsureGuardian {
                terminal,
                status,
                engine,
                model,
                fallback,
                fallback_reason,
            } => Ok(EnsureGuardianOutcome {
                local: terminal,
                status,
                engine,
                model,
                fallback,
                fallback_reason: fallback_reason.map(|r| r.as_wire().to_string()),
            }),
            _ => Err((
                502,
                "unexpected rpc result kind for guardian.ensure".to_string(),
            )),
        }
    }

    fn build_rpc_command(
        &self,
        node: &str,
        local: &str,
        action: &TuiAction,
    ) -> Result<(BridgeRpcCommand, Duration), (u16, String)> {
        let budget = |ms: u64| Duration::from_millis(ms.min(120_000)) + Duration::from_secs(12);
        match action {
            TuiAction::SendText {
                text,
                policy,
                wait_timeout_ms,
            } => {
                self.verify_remote_guard(node, local, policy.expected_guard())?;
                let (force, only_if) = policy.to_herdr_params();
                Ok((
                    BridgeRpcCommand::Send {
                        text: text.clone(),
                        force,
                        only_if: only_if.map(str::to_string),
                        wait_timeout_ms: *wait_timeout_ms,
                    },
                    wait_timeout_ms.map_or(ADMIN_BRIDGE_DEFAULT_TIMEOUT, budget),
                ))
            }
            TuiAction::SendKeys {
                keys,
                expected_guard,
            } => {
                self.verify_remote_guard(node, local, *expected_guard)?;
                Ok((
                    BridgeRpcCommand::Keys {
                        keys: keys
                            .as_slice()
                            .iter()
                            .map(KeyChord::to_herdr_spec)
                            .collect(),
                    },
                    ADMIN_BRIDGE_DEFAULT_TIMEOUT,
                ))
            }
            TuiAction::Interrupt { timeout_ms } => Ok((
                BridgeRpcCommand::Interrupt {
                    timeout_ms: *timeout_ms,
                },
                budget(timeout_ms.unwrap_or(10_000)),
            )),
            TuiAction::WaitSettled {
                after_turn,
                output_contains,
                timeout_ms,
            } => Ok((
                BridgeRpcCommand::Wait {
                    after_turn: *after_turn,
                    output_contains: output_contains.clone(),
                    timeout_ms: *timeout_ms,
                },
                budget(*timeout_ms),
            )),
            TuiAction::RespondRequest {
                request_id,
                decision,
                feedback,
                answers,
            } => Ok((
                BridgeRpcCommand::RespondRequest {
                    request_id: request_id.clone(),
                    decision: decision.clone(),
                    feedback: feedback.clone(),
                    answers: answers.clone(),
                },
                ADMIN_BRIDGE_DEFAULT_TIMEOUT,
            )),
        }
    }

    fn decode_rpc_result(
        node: &str,
        res: BridgeRpcResult,
    ) -> Result<TuiActionOutcome, (u16, String)> {
        match res {
            BridgeRpcResult::Send {
                status,
                turn,
                started,
            } => Ok(TuiActionOutcome::TextSent {
                status,
                turn,
                started,
            }),
            BridgeRpcResult::Keys { status, turn } => {
                Ok(TuiActionOutcome::KeysSent { status, turn })
            }
            BridgeRpcResult::Interrupt { outcome, key } => {
                Ok(TuiActionOutcome::Interrupted(InterruptReport {
                    outcome: InterruptOutcome::parse(&outcome),
                    key_sent: key,
                }))
            }
            BridgeRpcResult::Wait {
                terminal,
                ended,
                reason,
                exit_code,
                signal,
                from,
                status,
                turn,
            } => {
                let parsed = WaitReason::from_herdr(&reason, ended, exit_code, signal, from)
                    .map_err(|msg| (500, msg))?;
                let canonical = if terminal.contains('/') {
                    terminal
                } else {
                    format!("{node}/{terminal}")
                };
                Ok(TuiActionOutcome::Waited(WaitOutcome {
                    terminal: canonical,
                    reason: parsed,
                    status,
                    turn,
                }))
            }
            BridgeRpcResult::EnsureGuardian { .. } => Err((
                502,
                "unexpected guardian.ensure result for terminal action".to_string(),
            )),
            BridgeRpcResult::RespondRequest {
                request_id,
                outcome,
            } => Ok(TuiActionOutcome::RequestResponded {
                request_id,
                outcome,
            }),
        }
    }

    pub(in crate::serve) fn open_attach(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
        cols: u16,
        rows: u16,
        mode: AttachMode,
    ) -> Result<RemoteAttachStream, (u16, String)> {
        check_remote_addr(node, local)?;
        let mut stream =
            self.connect_bridge(ADMIN_BRIDGE_DEFAULT_TIMEOUT, "terminal attach relay")?;
        let _ = stream.set_nodelay(true);
        let path = format!(
            "/internal/v1/terminals/{node}/{local}/attach?scope={}&cols={cols}&rows={rows}&mode={}",
            Self::scope_query(scope),
            mode.wire(),
        );
        let head = self.bridge_request_head(
            "GET",
            &path,
            &format!("Connection: Upgrade\r\nUpgrade: {ADMIN_RELAY_SUBPROTOCOL}\r\n\r\n"),
        );
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| (503, format!("terminal attach relay write: {e}")))?;
        let (header_text, leftover) = read_upgrade_head(&mut stream)?;
        let status = parse_http_status(&header_text, "terminal attach relay")?;
        if status != 101 {
            let mut err_body = leftover;
            let _ = (&mut stream).take(8192).read_to_end(&mut err_body);
            return Err((
                status,
                extract_bridge_error(&err_body, status, "terminal attach relay"),
            ));
        }
        let upgrade_ok = header_text.lines().skip(1).any(|line| {
            line.split_once(':').is_some_and(|(n, v)| {
                n.trim().eq_ignore_ascii_case("Upgrade")
                    && v.trim().eq_ignore_ascii_case(ADMIN_RELAY_SUBPROTOCOL)
            })
        });
        if !upgrade_ok {
            return Err((
                502,
                "terminal attach relay missing Upgrade header".to_string(),
            ));
        }
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);
        stream
            .set_nonblocking(true)
            .map_err(|e| (503, format!("terminal attach relay nonblocking: {e}")))?;
        Ok(RemoteAttachStream {
            stream,
            eof: false,
            inbound: leftover,
            outbound: VecDeque::new(),
            close_queued: false,
            mode,
        })
    }
}

fn observed_event_kind(
    event_kind: &str,
    summary_opt: Option<&str>,
    meta: Option<&serde_json::Map<String, Value>>,
) -> FusedEventKind {
    let summary = summary_opt.unwrap_or("");
    let mstr = |k: &str| meta.and_then(|m| m.get(k)?.as_str()).map(str::to_string);
    let mu64 = |k: &str| meta.and_then(|m| m.get(k)?.as_u64());
    let mbool = |k: &str, d: bool| meta.and_then(|m| m.get(k)?.as_bool()).unwrap_or(d);
    let tool_body = |name: &str| {
        summary
            .strip_prefix(name)
            .and_then(|r| (!name.is_empty()).then(|| r.strip_prefix(": ")).flatten())
            .unwrap_or(summary)
            .to_string()
    };
    match event_kind {
        "session_meta" => FusedEventKind::SessionMeta {
            engine: mstr("engine"),
            cli_version: mstr("cli_version"),
            cwd: mstr("cwd"),
            model: mstr("model"),
        },
        "turn_started" => FusedEventKind::TurnStarted {
            turn_id: mstr("turn_id"),
        },
        "turn_completed" => FusedEventKind::TurnCompleted {
            turn_id: mstr("turn_id"),
            duration_ms: mu64("duration_ms"),
            error: summary_opt.map(str::to_string),
        },
        "user_input" => FusedEventKind::UserInput {
            summary: summary.to_string(),
        },
        "thinking" => FusedEventKind::Thinking {
            summary: summary.to_string(),
            duration_ms: mu64("duration_ms"),
        },
        "assistant_message" => FusedEventKind::AssistantMessage {
            summary: summary.to_string(),
        },
        "tool_started" => {
            let tool_name = mstr("tool_name").unwrap_or_default();
            FusedEventKind::ToolStarted {
                tool_call_id: mstr("tool_call_id"),
                summary: tool_body(&tool_name),
                tool_name,
            }
        }
        "tool_completed" => {
            let tool_name = mstr("tool_name").unwrap_or_default();
            FusedEventKind::ToolCompleted {
                tool_call_id: mstr("tool_call_id"),
                ok: mbool("ok", true),
                duration_ms: mu64("duration_ms"),
                summary: tool_body(&tool_name),
                tool_name,
            }
        }
        "usage_recorded" | "model_usage" => FusedEventKind::UsageRecorded {
            model: mstr("model").or_else(|| summary_opt.map(str::to_string)),
            input_tokens: mu64("input_tokens").unwrap_or(0),
            output_tokens: mu64("output_tokens").unwrap_or(0),
            cache_read_tokens: mu64("cache_read_tokens").unwrap_or(0),
            cache_write_tokens: mu64("cache_write_tokens").unwrap_or(0),
            cumulative: mbool("cumulative", false),
        },
        "prompt_blocked" => FusedEventKind::PromptBlocked {
            rule: mstr("rule").unwrap_or_else(|| summary.to_string()),
            choices_count: usize::try_from(mu64("choices_count").unwrap_or(0)).unwrap_or(0),
        },
        "process_state" => FusedEventKind::ProcessState {
            status: mstr("status").unwrap_or_else(|| summary.to_string()),
            rule: mstr("rule"),
        },
        "error_observed" => FusedEventKind::ErrorObserved {
            message: summary.to_string(),
        },
        _ => summary_opt.map_or_else(
            || FusedEventKind::ProcessState {
                status: event_kind.to_string(),
                rule: None,
            },
            |s| FusedEventKind::AssistantMessage {
                summary: s.to_string(),
            },
        ),
    }
}

fn observed_row_to_fused(
    row: &spawn_postgres::ObservedEventRow,
) -> Option<(Option<String>, FusedAgentEvent)> {
    let detail = row.kind.get("detail")?.as_object()?;
    let event_kind = detail.get("event_kind").and_then(Value::as_str)?;
    let summary_opt = detail
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let kind = observed_event_kind(
        event_kind,
        summary_opt,
        detail.get("metadata").and_then(Value::as_object),
    );
    let fidelity = match detail.get("fidelity").and_then(Value::as_str) {
        Some("session_enriched") => EventFidelity::SessionEnriched,
        Some("control_only") => EventFidelity::ControlOnly,
        _ => EventFidelity::ScreenOnly,
    };
    let mut origins: BTreeSet<EventOrigin> = detail
        .get("origins")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| match v.as_str()? {
            "herdr_pty" => Some(EventOrigin::HerdrPty),
            "native_session" => Some(EventOrigin::NativeSession),
            "spawn_control" => Some(EventOrigin::SpawnControl),
            _ => None,
        })
        .collect();
    if origins.is_empty() {
        origins.insert(match fidelity {
            EventFidelity::SessionEnriched => EventOrigin::NativeSession,
            EventFidelity::ControlOnly => EventOrigin::SpawnControl,
            EventFidelity::ScreenOnly => EventOrigin::HerdrPty,
        });
    }
    let canonical_key = row.source_event_id.as_deref().map_or_else(
        || format!("obs:{}", row.id),
        |s| s.strip_prefix("ar4c:obs:").unwrap_or(s).to_string(),
    );
    let dstr = |k: &str| detail.get(k).and_then(Value::as_str).map(str::to_string);
    Some((
        dstr("engine"),
        FusedAgentEvent {
            canonical_key,
            timestamp_ms: detail
                .get("observed_at_ms")
                .and_then(Value::as_i64)
                .or(Some(row.recorded_at_ms)),
            fidelity,
            origins,
            kind,
            session_id: dstr("native_session_id"),
            terminal_address: dstr("terminal_address"),
        },
    ))
}

pub(crate) fn match_remote_pane_terminal<'a>(
    terminals: &'a [DiscoveredTerminal],
    session_id: &str,
    exec_id: &str,
    terminal_name_want: &str,
    agent_id: Option<&str>,
) -> Option<&'a DiscoveredTerminal> {
    let bare_job = exec_id.strip_prefix("exec_");
    let mut best: Option<(u8, &'a DiscoveredTerminal)> = None;
    for t in terminals {
        let TerminalOrigin::SpawnManaged {
            owner_session,
            terminal_name,
            workspace,
        } = &t.origin
        else {
            continue;
        };
        let tier = if owner_session == session_id {
            Some(0)
        } else if terminal_name == terminal_name_want
            || terminal_name == exec_id
            || bare_job == Some(terminal_name.as_str())
            || (bare_job.is_some()
                && t.labels.get(SPAWN_JOB_ID_LABEL).map(String::as_str) == bare_job)
        {
            Some(1)
        } else if agent_id.is_some_and(|a| {
            workspace
                .as_deref()
                .is_some_and(|w| w == a || w.starts_with(&format!("{a}:")))
        }) {
            Some(2)
        } else {
            None
        };
        if let Some(rank) = tier
            && best.is_none_or(|(best_rank, _)| rank < best_rank)
        {
            best = Some((rank, t));
        }
    }
    best.map(|(_, t)| t)
}

enum PaneLocation {
    Local { live: bool },
    Remote { active: bool },
}

struct PaneExecution {
    exec_id: String,
    location: PaneLocation,
    engine: Option<String>,
}

fn resolve_pane_execution(
    store: &spawn_postgres::PostgresStore,
    id: &str,
    session: &spawn_core::id::SessionId,
) -> Result<Option<PaneExecution>, String> {
    let latest = store.executions(session).map_err(err)?.into_iter().next();
    match latest {
        Some(ex) if ex.ended_at.is_none() => Ok(Some(PaneExecution {
            exec_id: ex.execution_id.as_str().to_string(),
            location: PaneLocation::Local { live: true },
            engine: ex.engine,
        })),
        other => match store.latest_session_remote_execution(id).map_err(err)? {
            Some(rem) => {
                let job = rem
                    .strip_prefix("exec_")
                    .and_then(|j| store.remote_job(j).ok().flatten());
                let active = job.as_ref().is_some_and(|j| {
                    matches!(
                        j.state(),
                        spawn_postgres::RemoteJobState::Queued
                            | spawn_postgres::RemoteJobState::Leased
                            | spawn_postgres::RemoteJobState::ResultPending
                    )
                });
                let engine = job
                    .as_ref()
                    .and_then(|j| j.spec.pointer("/inputs/engine").and_then(Value::as_str))
                    .map(str::to_string)
                    .or_else(|| other.and_then(|ex| ex.engine));
                Ok(Some(PaneExecution {
                    exec_id: rem,
                    location: PaneLocation::Remote { active },
                    engine,
                }))
            }
            None => Ok(other.map(|ex| PaneExecution {
                exec_id: ex.execution_id.as_str().to_string(),
                location: PaneLocation::Local { live: false },
                engine: ex.engine,
            })),
        },
    }
}

pub(super) fn pane_with_bridge(
    id: &str,
    owner: Option<&str>,
    gateway_bridge: Option<&GatewayBridgeClient>,
) -> Result<Value, String> {
    let store = open_store()?;
    let session = session_id(id)?;
    let Some(PaneExecution {
        exec_id,
        location,
        mut engine,
    }) = resolve_pane_execution(&store, id, &session)?
    else {
        return Ok(pane_json_payload(false, None, &[], false));
    };
    let (mut live, is_remote) = match location {
        PaneLocation::Local { live } => (live, false),
        PaneLocation::Remote { active } => (active, true),
    };
    let Some(agent) = owner
        .map(str::to_string)
        .or_else(|| {
            store
                .state(&session)
                .ok()
                .flatten()
                .map(|s| s.agent_id.to_string())
        })
        .or_else(|| {
            is_remote.then(|| {
                id.strip_prefix("session_")
                    .map_or_else(|| id.to_string(), |s| format!("agent_{s}"))
            })
        })
    else {
        return Err(format!("{id} has no owner"));
    };
    let terminal_str = format!("spawn-{exec_id}");
    if !live && !is_remote {
        return Ok(pane_json_payload(false, Some(&terminal_str), &[], false));
    }
    if engine.is_none() {
        engine = store.latest_engine(&session).ok().flatten();
    }
    let mut lines: Vec<String> = Vec::new();
    if live && !is_remote {
        let terminal = TerminalName::for_execution(
            &spawn_core::id::ExecutionId::new(exec_id.clone()).map_err(err)?,
        );
        let root = crate::env_or("SPAWN_WORKSPACE_ROOT", "/tmp");
        let workspace = WorkspaceId::new(format!("{agent}:{root}/{agent}")).map_err(err)?;
        let raw = crate::config::terminal_host()?
            .capture_tail(&terminal, &workspace, PANE_LINES)
            .unwrap_or_default();
        lines = excerpt_lines(engine.as_deref(), &raw);
    }
    let mut matched_addr = None;
    let mut store_opt = Some(store);
    if (live || is_remote)
        && lines.is_empty()
        && let Some(bridge) = gateway_bridge
    {
        drop(store_opt.take());
        give_back_reader();
        let (addr, remote_lines) = bridge.capture_remote_pane(
            id,
            &exec_id,
            &terminal_str,
            Some(&agent),
            engine.as_deref(),
        );
        matched_addr = addr;
        if !remote_lines.is_empty() {
            lines = remote_lines;
            live = true;
        }
    }
    let mut from_observed = false;
    if (live || is_remote) && lines.is_empty() {
        let obs = store_opt
            .or_else(|| open_store().ok())
            .and_then(|s| {
                s.recent_agent_observed(Some(&exec_id), matched_addr.as_deref(), 40)
                    .ok()
            })
            .unwrap_or_default();
        lines = format_observed_pane_lines(&obs);
        from_observed = !lines.is_empty();
        live = from_observed;
    }
    Ok(pane_json_payload(
        live && !lines.is_empty(),
        Some(matched_addr.as_deref().unwrap_or(&terminal_str)),
        &lines,
        from_observed,
    ))
}

fn pane_json_payload(
    live: bool,
    terminal: Option<&str>,
    lines: &[String],
    from_observed: bool,
) -> Value {
    json!({
        "live": live, "terminal": terminal, "captured_at_ms": now_ms(),
        "text": lines.join("\n"), "source": if from_observed { "observed" } else { "pty" },
    })
}

pub(crate) fn format_observed_pane_lines(rows: &[spawn_postgres::ObservedEventRow]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| {
            let detail = row.kind.get("detail")?.as_object()?;
            let body = ["summary", "event_kind"].into_iter().find_map(|k| {
                detail
                    .get(k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })?;
            let ts_ms = detail
                .get("observed_at_ms")
                .and_then(Value::as_i64)
                .unwrap_or(row.recorded_at_ms);
            let secs = ts_ms.div_euclid(1000).rem_euclid(86_400);
            Some(format!(
                "[{:02}:{:02}:{:02}] {body}",
                secs / 3600,
                (secs % 3600) / 60,
                secs % 60
            ))
        })
        .collect()
}

fn read_upgrade_head(stream: &mut std::net::TcpStream) -> Result<(String, Vec<u8>), (u16, String)> {
    let mut head_buf = Vec::new();
    let mut byte = [0u8; 4096];
    let sep = loop {
        if let Some(pos) = head_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if head_buf.len() >= 16 * 1024 {
            return Err((
                502,
                "terminal attach relay response head too large".to_string(),
            ));
        }
        let n = stream
            .read(&mut byte)
            .map_err(|e| (502, format!("terminal attach relay read: {e}")))?;
        if n == 0 {
            return Err((
                502,
                "terminal attach relay closed during handshake".to_string(),
            ));
        }
        head_buf.extend_from_slice(&byte[..n]);
    };
    let header_text = String::from_utf8(head_buf[..sep].to_vec()).map_err(|_| {
        (
            502,
            "terminal attach relay invalid header encoding".to_string(),
        )
    })?;
    Ok((header_text, head_buf[sep + 4..].to_vec()))
}

pub(in crate::serve) struct RemoteAttachStream {
    stream: std::net::TcpStream,
    eof: bool,
    inbound: Vec<u8>,
    outbound: VecDeque<u8>,
    close_queued: bool,
    mode: AttachMode,
}

fn herdr_err(kind: GlobalErrorKind, msg: impl Into<String>) -> GlobalHerdrError {
    GlobalHerdrError::new(kind, msg)
}

fn queue_upstream_close(stream: &mut UpstreamAttach) {
    if let Err(error) = stream.queue_close() {
        eprintln!("serve-attach: herdr close queue failed: {error}");
    }
}

impl RemoteAttachStream {
    fn eof(&self) -> bool {
        self.eof
    }

    fn queue_wire(&mut self, wire_type: u8, payload: &[u8]) -> Result<(), GlobalHerdrError> {
        let frame_len = 9usize.saturating_add(payload.len());
        if self.outbound.len().saturating_add(frame_len) > REMOTE_ATTACH_MAX_OUTBOUND {
            return Err(herdr_err(
                GlobalErrorKind::Unavailable,
                format!("remote attach outbound queue exceeded {REMOTE_ATTACH_MAX_OUTBOUND} bytes"),
            ));
        }
        let len = u32::try_from(payload.len()).map_err(|_| {
            herdr_err(
                GlobalErrorKind::Internal,
                "remote attach frame payload exceeds u32 length",
            )
        })?;
        self.outbound.extend(&1u32.to_le_bytes());
        self.outbound.push_back(wire_type);
        self.outbound.extend(&len.to_le_bytes());
        self.outbound.extend(payload);
        Ok(())
    }

    fn queue_credit(&mut self, bytes: u32) -> Result<(), GlobalHerdrError> {
        self.queue_wire(WIRE_CREDIT, &bytes.to_le_bytes())
    }

    fn queue_close(&mut self) -> Result<(), GlobalHerdrError> {
        if !self.close_queued {
            self.queue_wire(WIRE_CLOSE, &[])?;
            self.close_queued = true;
        }
        Ok(())
    }

    fn queue_input(&mut self, data: &[u8]) -> Result<(), GlobalHerdrError> {
        if self.mode.is_interactive() {
            self.queue_wire(WIRE_DATA, data)?;
        }
        Ok(())
    }

    fn queue_resize(&mut self, cols: u16, rows: u16) -> Result<(), GlobalHerdrError> {
        if self.mode.is_interactive() {
            let mut payload = [0_u8; 4];
            payload[0..2].copy_from_slice(&cols.to_le_bytes());
            payload[2..4].copy_from_slice(&rows.to_le_bytes());
            self.queue_wire(WIRE_RESIZE, &payload)?;
        }
        Ok(())
    }

    fn outbound_pending(&self) -> bool {
        !self.outbound.is_empty()
    }

    fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError> {
        while !self.outbound.is_empty() {
            let (slice, _) = self.outbound.as_slices();
            match self.stream.write(slice) {
                Ok(0) => {
                    return Err(herdr_err(
                        GlobalErrorKind::Unavailable,
                        "remote attach relay closed on write",
                    ));
                }
                Ok(n) => {
                    self.outbound.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => {
                    return Err(herdr_err(
                        GlobalErrorKind::Unavailable,
                        format!("remote attach relay write: {e}"),
                    ));
                }
            }
        }
        Ok(true)
    }

    fn poll_frame(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        if let Some(frame) = self.take_buffered_frame()? {
            return Ok(Some(frame));
        }
        let mut buf = [0u8; 16 * 1024];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    if self.inbound.len().saturating_add(n) > REMOTE_ATTACH_MAX_INBOUND {
                        return Err(herdr_err(
                            GlobalErrorKind::Internal,
                            "remote attach inbound buffer exceeded cap",
                        ));
                    }
                    self.inbound.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    return Err(herdr_err(
                        GlobalErrorKind::Unavailable,
                        format!("remote attach relay read: {e}"),
                    ));
                }
            }
        }
        self.take_buffered_frame()
    }

    fn take_buffered_frame(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        if self.inbound.len() < 9 {
            return Ok(None);
        }
        let chan = u32::from_le_bytes(self.inbound[0..4].try_into().expect("4"));
        let wire_type = self.inbound[4];
        let payload_len = usize::try_from(u32::from_le_bytes(
            self.inbound[5..9].try_into().expect("4"),
        ))
        .unwrap_or(usize::MAX);
        if chan != 1 || payload_len > REMOTE_ATTACH_MAX_FRAME_PAYLOAD {
            return Err(herdr_err(
                GlobalErrorKind::Internal,
                "invalid remote attach wire frame",
            ));
        }
        if self.inbound.len() < 9 + payload_len {
            return Ok(None);
        }
        let payload = self.inbound[9..9 + payload_len].to_vec();
        self.inbound.drain(..9 + payload_len);
        match wire_type {
            WIRE_DATA => Ok(Some(HerdrAttachFrame::Data(payload))),
            WIRE_RESIZE => {
                if payload.len() != 4 {
                    return Err(herdr_err(
                        GlobalErrorKind::Internal,
                        "invalid remote resize frame length",
                    ));
                }
                Ok(Some(HerdrAttachFrame::Resize {
                    cols: u16::from_le_bytes([payload[0], payload[1]]),
                    rows: u16::from_le_bytes([payload[2], payload[3]]),
                }))
            }
            WIRE_CLOSE => {
                self.eof = true;
                Ok(Some(HerdrAttachFrame::Close(payload)))
            }
            _ => Err(herdr_err(
                GlobalErrorKind::Internal,
                "unsupported remote attach wire frame",
            )),
        }
    }
}

impl AsFd for RemoteAttachStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl Drop for RemoteAttachStream {
    fn drop(&mut self) {
        let _ = self.queue_close();
        if !self.outbound.is_empty() {
            let _ = self.stream.set_nonblocking(false);
            let _ = self
                .stream
                .set_write_timeout(Some(Duration::from_millis(100)));
            let (a, b) = self.outbound.as_slices();
            let _ = self
                .stream
                .write_all(a)
                .and_then(|()| self.stream.write_all(b));
        }
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
    }
}

enum UpstreamAttach {
    Local(HerdrAttachStream),
    Remote(RemoteAttachStream),
}

macro_rules! delegate_upstream {
    ($self:ident, $m:ident($($arg:expr),*)) => {
        match $self {
            Self::Local(s) => s.$m($($arg),*),
            Self::Remote(s) => s.$m($($arg),*),
        }
    };
}

impl AsFd for UpstreamAttach {
    fn as_fd(&self) -> BorrowedFd<'_> {
        delegate_upstream!(self, as_fd())
    }
}

impl UpstreamAttach {
    fn eof(&self) -> bool {
        delegate_upstream!(self, eof())
    }
    fn queue_credit(&mut self, b: u32) -> Result<(), GlobalHerdrError> {
        delegate_upstream!(self, queue_credit(b))
    }
    fn queue_close(&mut self) -> Result<(), GlobalHerdrError> {
        delegate_upstream!(self, queue_close())
    }
    fn queue_input(&mut self, d: &[u8]) -> Result<(), GlobalHerdrError> {
        delegate_upstream!(self, queue_input(d))
    }
    fn queue_resize(&mut self, c: u16, r: u16) -> Result<(), GlobalHerdrError> {
        delegate_upstream!(self, queue_resize(c, r))
    }
    fn outbound_pending(&self) -> bool {
        delegate_upstream!(self, outbound_pending())
    }
    fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError> {
        delegate_upstream!(self, flush_outbound())
    }
    fn poll_frame(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        delegate_upstream!(self, poll_frame())
    }
}

fn resolve_local_client(
    shared: &Shared,
    address: &str,
) -> Result<HerdrGlobalClient, (u16, String)> {
    SocketScope::resolve(shared.agent_socket.as_deref(), &shared.herdr_discovery)
        .and_then(|scope| HerdrGlobalClient::client_for_address(&scope, address))
        .map_err(super::agent_queue::agent_error_tuple)
}

fn ensure_interactive_target(
    shared: &Shared,
    address: &str,
    visibility: DiscoveryScope,
) -> Result<(), (u16, String)> {
    match resolve_local_client(shared, address) {
        Ok(client) => {
            return client
                .check_interactive_allowed(address, visibility)
                .map_err(super::agent_queue::agent_error_tuple);
        }
        Err(e) if matches!(e.0, 404 | 503) => {}
        Err(e) => return Err(e),
    }
    if let Some(bridge) = shared.gateway_bridge.as_ref()
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(address)
    {
        if bridge.is_observe_only_remote(node, local)? {
            return Err((
                409,
                format!("observe_only: terminal {address} has no controllable input channel"),
            ));
        }
        bridge
            .fetch_raw_snapshot(node, local, visibility)
            .map(|_| ())
    } else {
        Err((
            404,
            format!("terminal {address} was not found on any local herdr core or gateway bridge"),
        ))
    }
}

fn open_attach(
    shared: &Shared,
    address: &str,
    visibility: DiscoveryScope,
    mode: AttachMode,
    cols: u16,
    rows: u16,
) -> Result<UpstreamAttach, (u16, String)> {
    let viewer_observe = !mode.is_interactive() && visibility == DiscoveryScope::SpawnManagedOnly;
    let local_err = match resolve_local_client(shared, address) {
        Ok(client) => {
            let check = if mode.is_interactive() {
                client.check_interactive_allowed(address, visibility)
            } else if viewer_observe {
                client
                    .terminal_labels(address)
                    .and_then(|(origin, labels)| {
                        if super::is_viewer_visible_agent(&origin, None, &labels) {
                            Ok(())
                        } else {
                            let snap = client.snapshot_scoped(address, DiscoveryScope::All)?;
                            if super::is_viewer_visible_agent(&origin, snap.agent(), &labels) {
                                Ok(())
                            } else {
                                Err(GlobalHerdrError::new(
                                    GlobalErrorKind::ForbiddenExternal,
                                    super::viewer_forbidden_external("observe", address).1,
                                ))
                            }
                        }
                    })
            } else {
                client.check_observe_allowed(address, visibility)
            };
            match check.map_err(super::agent_queue::agent_error_tuple) {
                Ok(()) => {
                    return HerdrAttachStream::open_with_mode(
                        client.socket(),
                        address,
                        cols,
                        rows,
                        mode.is_interactive(),
                    )
                    .map(UpstreamAttach::Local)
                    .map_err(super::agent_queue::agent_error_tuple);
                }
                Err(e) => e,
            }
        }
        Err(e) => e,
    };
    if matches!(local_err.0, 404 | 503)
        && let Some(bridge) = shared.gateway_bridge.as_ref()
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(address)
    {
        let remote_scope = if viewer_observe {
            let raw = bridge.fetch_raw_snapshot(node, local, DiscoveryScope::All)?;
            if !super::is_viewer_visible_raw_snapshot(&raw) {
                return Err(super::viewer_forbidden_external("observe", address));
            }
            DiscoveryScope::All
        } else {
            visibility
        };
        return bridge
            .open_attach(node, local, remote_scope, cols, rows, mode)
            .map(UpstreamAttach::Remote);
    }
    Err(local_err)
}

pub(super) fn handle_route(
    guarded: super::GuardedRequest,
    path: &str,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    let Some((route, raw_addr)) = parse_attach_path(path) else {
        return guarded.handle(|req| respond_json_error(req, 404, "unknown attach route"));
    };
    match route {
        AttachRoute::Ticket => guarded.handle(|req| handle_ticket(req, query, raw_addr, shared)),
        AttachRoute::Stream => handle_stream(guarded, query, raw_addr, shared),
    }
}

fn read_ticket_mode(
    request: &mut Request,
    abort: &super::transport::TransportAbort,
) -> Result<AttachMode, (u16, &'static str)> {
    if request_connection_upgrade(request) {
        return Err((400, "ticket request does not accept Connection: upgrade"));
    }
    if !header_values(request, "Transfer-Encoding").is_empty() {
        return Err((
            411,
            "ticket request does not accept Transfer-Encoding; send Content-Length",
        ));
    }
    let body_length = request.body_length();
    if body_length.is_some_and(|len| len > TICKET_BODY_LIMIT) {
        return Err((413, "ticket request body is too large"));
    }
    if body_length.is_none_or(|len| len == 0) {
        return Ok(AttachMode::Observe);
    }
    let _read_guard = request_has_lazy_body(request)
        .then(|| abort.arm_abort_at(Instant::now() + TICKET_BODY_READ_DEADLINE));
    let body = match read_ticket_body_from(request.as_reader()) {
        Ok(b) => b,
        Err(TicketBodyError::ReadFailed(error)) => {
            eprintln!("serve-attach: ticket body read: {error}");
            return Err((400, "ticket request body could not be read"));
        }
        Err(TicketBodyError::TooLarge) => return Err((413, "ticket request body is too large")),
    };
    if body_length.is_some_and(|declared| !ticket_body_length_matches(declared, body.len())) {
        return Err((
            400,
            "ticket request body length does not match Content-Length",
        ));
    }
    parse_ticket_mode_body(&body).map_err(|msg| (400, msg))
}

fn handle_ticket(
    mut request: Request,
    query: &str,
    raw_addr: &str,
    shared: &Shared,
) -> Result<(), String> {
    spawn_core::server_error::set_current_route(Some(ATTACH_TICKET_ROUTE));
    let transport_client = shared.peers.client(&request);
    let dom = shared.cookie_domain.as_deref();
    if *request.method() != Method::Post {
        return route_method_not_allowed(request, transport_client.as_ref(), "POST");
    }
    let Some(origin) = strict_origin_key(&request) else {
        return route_early_json(
            request,
            transport_client.as_ref(),
            403,
            "forbidden: a strict same-origin Origin is required",
        );
    };
    let principal = match super::access(&request, query, shared, DeviceLookup::Authoritative) {
        Ok(p) => p,
        Err(reason) => {
            return super::refuse_routed(request, reason, transport_client.as_ref(), dom);
        }
    };
    let Some(transport_client) = transport_client else {
        return respond_json_error(request, 403, "attach connection is no longer registered");
    };
    let ticket_mode = match read_ticket_mode(&mut request, &transport_client.abort) {
        Ok(m) => m,
        Err((status, msg)) => {
            return respond_terminal_json(
                request,
                &transport_client.abort,
                status,
                reason_phrase(status),
                msg,
                TICKET_BODY_REFUSE_DEADLINE,
            );
        }
    };
    let body = match mint_ticket_body(
        &request,
        query,
        raw_addr,
        origin,
        &principal,
        ticket_mode,
        shared,
    ) {
        Ok(body) => body,
        Err((status, msg)) => return respond_json_error(request, status, &msg),
    };
    request
        .respond(json_response(200, &body).with_header(static_header("Cache-Control", "no-store")))
        .map_err(err)
}

fn mint_ticket_body(
    request: &Request,
    query: &str,
    raw_addr: &str,
    origin: String,
    principal: &super::auth_token::AuthPrincipal,
    ticket_mode: AttachMode,
    shared: &Shared,
) -> Result<Value, (u16, String)> {
    let address = super::decode_agent_address(raw_addr)
        .ok_or_else(|| (400, "invalid terminal address".to_string()))?;
    let visibility = super::agent_visibility(principal);
    let address_text = address.as_str().to_owned();
    if ticket_mode.is_interactive() {
        if !principal.can_mutate() {
            return Err((
                403,
                "forbidden: read-only credentials cannot open an interactive terminal".to_string(),
            ));
        }
        if matches!(principal, super::auth_token::AuthPrincipal::LocalOwner)
            && shared.token.is_none()
            && !super::owners_client(shared.peer(request), shared.port)
        {
            return Err((
                403,
                "forbidden: with no SPAWN_SERVE_TOKEN set, only the owner's own client on this machine opens an interactive terminal".to_string(),
            ));
        }
        ensure_interactive_target(shared, &address_text, visibility)?;
    }
    open_attach(
        shared,
        &address_text,
        visibility,
        AttachMode::Observe,
        DEFAULT_COLS,
        DEFAULT_ROWS,
    )?;
    let device_hash = if principal.device_id().is_some() {
        let raw = super::presented_token(request, query)
            .or_else(|| device_auth::extract_device_cookie(request))
            .ok_or_else(|| {
                (
                    500,
                    "device principal without a present credential".to_string(),
                )
            })?;
        Some(super::auth_token::hash_device_token(raw))
    } else {
        None
    };
    let now = Instant::now();
    let token = mint_ticket_token();
    lock(&TICKETS).insert(
        token.clone(),
        Ticket {
            origin,
            address: address_text,
            mode: ticket_mode,
            visibility,
            deadline: principal.stream_deadline(now),
            device_hash,
            expires: now + TICKET_TTL,
        },
        now,
    );
    Ok(json!({
        "ticket": token, "subprotocol": WS_SUBPROTOCOL, "protocol": "spawn-attach-ticket",
        "mode": ticket_mode.wire(), "expires_in_secs": TICKET_TTL.as_secs(),
    }))
}

struct StreamAuth {
    key: String,
    selects_main: bool,
    address: String,
    visibility: DiscoveryScope,
    deadline: StreamDeadline,
    mode: AttachMode,
}

enum StreamReject {
    Json(u16, String),
    Access(AccessDenied),
}

fn authorize_stream(
    request: &Request,
    query: &str,
    raw_addr: &str,
    shared: &Shared,
) -> Result<StreamAuth, StreamReject> {
    let err_j = |s: u16, m: &str| StreamReject::Json(s, m.to_string());
    let key = validate_upgrade(request).map_err(|(s, m)| err_j(s, m))?;
    let origin = strict_origin_key(request)
        .ok_or_else(|| err_j(403, "forbidden: a strict same-origin Origin is required"))?;
    let entries = strict_protocol_entries(request).map_err(|(s, m)| err_j(s, m))?;
    let main_offers = entries
        .iter()
        .filter(|e| e.as_str() == WS_SUBPROTOCOL)
        .count();
    if main_offers > 1 {
        return Err(err_j(
            400,
            "at most one spawn-terminal.v1 protocol offer is allowed",
        ));
    }
    let selects_main = main_offers == 1;
    let ticket_tokens: Vec<&str> = entries
        .iter()
        .filter_map(|e| e.strip_prefix(TICKET_PROTOCOL_PREFIX))
        .collect();
    if ticket_tokens.len() > 1 {
        return Err(err_j(400, "at most one attach ticket protocol entry"));
    }
    if let Some(&token) = ticket_tokens.first() {
        if !valid_ticket_token(token) {
            return Err(err_j(401, "attach ticket is malformed"));
        }
        if !selects_main {
            return Err(StreamReject::Json(
                400,
                format!("Sec-WebSocket-Protocol must offer {WS_SUBPROTOCOL}"),
            ));
        }
        let ticket = lock(&TICKETS)
            .peek(token, Instant::now())
            .ok_or_else(|| err_j(401, "attach ticket is invalid or expired"))?;
        if ticket.origin != origin {
            return Err(err_j(403, "attach ticket was minted for another Origin"));
        }
        let ticket_address = super::decode_agent_address(&ticket.address)
            .ok_or_else(|| err_j(400, "ticket names an invalid terminal address"))?;
        if ticket_address.as_str() != ticket.address {
            return Err(err_j(400, "ticket terminal address is not canonical"));
        }
        let path_address = super::decode_agent_address(raw_addr)
            .ok_or_else(|| err_j(400, "invalid terminal address"))?;
        if path_address.as_str() != ticket.address {
            return Err(err_j(
                403,
                "attach ticket is bound to a different terminal address",
            ));
        }
        if let Some(device_hash) = &ticket.device_hash {
            match device_auth::device_hash_still_active(shared, device_hash) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(err_j(
                        401,
                        "the device credential behind this ticket was revoked",
                    ));
                }
                Err(()) => return Err(err_j(503, "device store unavailable; try again")),
            }
        }
        let ticket = lock(&TICKETS)
            .redeem(token, Instant::now())
            .ok_or_else(|| err_j(401, "attach ticket is invalid or already used"))?;
        if ticket.mode.is_interactive() {
            ensure_interactive_target(shared, &ticket.address, ticket.visibility)
                .map_err(|(status, msg)| StreamReject::Json(status, msg))?;
        }
        return Ok(StreamAuth {
            key,
            selects_main,
            address: ticket.address,
            visibility: ticket.visibility,
            deadline: ticket.deadline,
            mode: ticket.mode,
        });
    }
    let principal = super::access(request, query, shared, DeviceLookup::Authoritative)
        .map_err(StreamReject::Access)?;
    let address = super::decode_agent_address(raw_addr)
        .ok_or_else(|| err_j(400, "invalid terminal address"))?;
    Ok(StreamAuth {
        key,
        selects_main,
        address: address.as_str().to_owned(),
        visibility: super::agent_visibility(&principal),
        deadline: principal.stream_deadline(Instant::now()),
        mode: AttachMode::Observe,
    })
}

fn handle_stream(
    guarded: super::GuardedRequest,
    query: &str,
    raw_addr: &str,
    shared: &Shared,
) -> Result<(), String> {
    spawn_core::server_error::set_current_route(Some(ATTACH_STREAM_ROUTE));
    let request = guarded.request();
    let transport_client = shared.peers.client(request);
    let dom = shared.cookie_domain.as_deref();
    if *request.method() != Method::Get {
        return guarded
            .handle(|req| route_method_not_allowed(req, transport_client.as_ref(), "GET"));
    }
    let auth = match authorize_stream(request, query, raw_addr, shared) {
        Ok(a) => a,
        Err(StreamReject::Json(status, msg)) => {
            return guarded
                .handle(|req| route_early_json(req, transport_client.as_ref(), status, &msg));
        }
        Err(StreamReject::Access(reason)) => {
            return guarded
                .handle(|req| super::refuse_routed(req, reason, transport_client.as_ref(), dom));
        }
    };
    let (cols, rows) = parse_attach_stream_dims(query);
    let herdr = match open_attach(
        shared,
        &auth.address,
        auth.visibility,
        auth.mode,
        cols,
        rows,
    ) {
        Ok(s) => s,
        Err((status, msg)) => {
            return guarded
                .handle(|req| route_early_json(req, transport_client.as_ref(), status, &msg));
        }
    };
    let Some(transport_client) = transport_client else {
        return guarded.handle(|req| {
            respond_json_error(req, 403, "attach connection is no longer registered")
        });
    };
    let slot = match take_slot(Some(transport_client.peer.ip())) {
        Ok(slot) => slot,
        Err(busy) => {
            let msg = match busy {
                AttachBusy::Peer => "busy: too many observe sessions from this address",
                AttachBusy::All => "busy: too many observe sessions at once",
            };
            return guarded.handle(|req| route_early_json(req, Some(&transport_client), 503, msg));
        }
    };
    spawn_attach_session(guarded, &transport_client, herdr, slot, auth, cols, rows);
    Ok(())
}

fn spawn_attach_session(
    guarded: super::GuardedRequest,
    transport_client: &super::transport::Client,
    herdr: UpstreamAttach,
    slot: AttachSlot,
    auth: StreamAuth,
    cols: u16,
    rows: u16,
) {
    let session_guard = SessionGuard::enter();
    let request_slot = Arc::new(Mutex::new(Some(guarded)));
    let session_request = Arc::clone(&request_slot);
    let session_client = transport_client.clone();
    let spawned = std::thread::Builder::new()
        .name("serve-attach".to_owned())
        .spawn(move || {
            run_attach_thread_captured(ATTACH_STREAM_ROUTE, move || {
                let guarded = lock(&session_request)
                    .take()
                    .expect("handle_stream placed GuardedRequest");
                let session = ActiveSession {
                    herdr,
                    _slot: slot,
                    _guard: session_guard,
                };
                run_attach_thread(
                    guarded,
                    &session_client,
                    session,
                    &auth.key,
                    auth.selects_main,
                    SessionSpec {
                        address: &auth.address,
                        deadline: auth.deadline,
                        mode: auth.mode,
                        cols,
                        rows,
                    },
                );
            });
        });
    if let Err(error) = spawned {
        eprintln!("serve: no thread for an attach session: {error}");
        if let Some(guarded) = lock(&request_slot).take() {
            let _ = guarded.handle(|req| {
                route_early_json(
                    req,
                    Some(transport_client),
                    503,
                    "could not start the observe session",
                )
            });
        }
    }
}

fn combined_pipeline_too_large(
    prefix_len: usize,
    trailing_len: usize,
    max_pipeline: usize,
) -> bool {
    prefix_len.saturating_add(trailing_len) > max_pipeline
}

fn run_attach_thread_captured<F: FnOnce()>(route: &str, body: F) {
    let _route_scope = spawn_core::server_error::enter_request_scope(route);
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        let redacted = spawn_core::server_error::capture_panic(
            spawn_core::server_error::Service::SpawnServe,
            route,
            &*payload,
        );
        eprintln!(
            "serve-attach: session thread panicked on {}: {redacted}",
            spawn_core::server_error::sanitize_route(route)
        );
    }
}

#[cfg(test)]
struct PrefixDrainBarrier {
    state: Mutex<PrefixDrainBarrierState>,
    cond: Condvar,
}

#[cfg(test)]
#[derive(Default)]
struct PrefixDrainBarrierState {
    entered: bool,
    released: bool,
}

#[cfg(test)]
static PREFIX_DRAIN_BARRIERS: LazyLock<Mutex<HashMap<String, Arc<PrefixDrainBarrier>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
pub(super) struct PrefixDrainBarrierGuard {
    key: String,
    barrier: Arc<PrefixDrainBarrier>,
}

#[cfg(test)]
impl PrefixDrainBarrierGuard {
    pub(super) fn wait_entered(&self, timeout: Duration) -> bool {
        let (state, _) = self
            .barrier
            .cond
            .wait_timeout_while(lock(&self.barrier.state), timeout, |s| !s.entered)
            .unwrap_or_else(PoisonError::into_inner);
        state.entered
    }

    pub(super) fn release(&self) {
        lock(&self.barrier.state).released = true;
        self.barrier.cond.notify_all();
    }
}

#[cfg(test)]
impl Drop for PrefixDrainBarrierGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = PREFIX_DRAIN_BARRIERS.lock() {
            map.remove(&self.key);
        }
        self.release();
    }
}

#[cfg(test)]
pub(super) fn test_install_prefix_drain_barrier(key: &str) -> PrefixDrainBarrierGuard {
    let barrier = Arc::new(PrefixDrainBarrier {
        state: Mutex::new(PrefixDrainBarrierState::default()),
        cond: Condvar::new(),
    });
    lock(&PREFIX_DRAIN_BARRIERS).insert(key.to_owned(), Arc::clone(&barrier));
    PrefixDrainBarrierGuard {
        key: key.to_owned(),
        barrier,
    }
}

#[cfg(test)]
fn prefix_drain_barrier_handoff(key: &str) {
    let Some(barrier) = lock(&PREFIX_DRAIN_BARRIERS).get(key).cloned() else {
        return;
    };
    let mut state = lock(&barrier.state);
    state.entered = true;
    barrier.cond.notify_all();
    let (state, _) = barrier
        .cond
        .wait_timeout_while(state, Duration::from_secs(10), |s| !s.released)
        .unwrap_or_else(PoisonError::into_inner);
    if !state.released {
        eprintln!("serve-attach: R12 prefix-drain barrier timed out for key {key:?}; proceeding");
    }
}

#[derive(Debug)]
enum PrefixDrainError {
    TooLarge { len: usize, cap: u64 },
    Io(io::Error),
}

fn drain_upgrade_prefix(
    reader: &mut dyn io::Read,
    max_pipeline: u64,
) -> Result<Vec<u8>, PrefixDrainError> {
    let mut prefix = Vec::new();
    match io::Read::take(reader, max_pipeline + 1).read_to_end(&mut prefix) {
        Ok(_) if prefix.len() as u64 > max_pipeline => Err(PrefixDrainError::TooLarge {
            len: prefix.len(),
            cap: max_pipeline,
        }),
        Ok(_) => Ok(prefix),
        Err(error) => Err(PrefixDrainError::Io(error)),
    }
}

#[derive(Clone, Copy)]
struct SessionSpec<'a> {
    address: &'a str,
    deadline: StreamDeadline,
    mode: AttachMode,
    cols: u16,
    rows: u16,
}

fn run_attach_thread(
    guarded: super::GuardedRequest,
    transport_client: &super::transport::Client,
    mut session: ActiveSession,
    key: &str,
    selects_main: bool,
    spec: SessionSpec<'_>,
) {
    transport_client.abort.bound(spec.deadline);
    let accept = websocket_accept(key);
    let (nonce, done_rx) = match transport_client.abort.begin_upgrade() {
        Ok(pair) => pair,
        Err(reason) => {
            let (status, msg) = match reason {
                UpgradeRefused::Draining => {
                    (503, "server is draining; reconnect to resume observe")
                }
                UpgradeRefused::Severed | UpgradeRefused::Missing => {
                    (502, "transport could not hand over the client")
                }
            };
            guarded.handle(|req| {
                let _ = respond_json_error(req, status, msg);
            });
            return;
        }
    };
    let mut response = Response::empty(101)
        .with_header(static_header("Sec-WebSocket-Accept", &accept))
        .with_header(static_header("X-Spawn-Upgrade-Grant", &nonce));
    if selects_main {
        response = response.with_header(static_header("Sec-WebSocket-Protocol", WS_SUBPROTOCOL));
    }
    let mut upgraded = guarded.upgrade("websocket", response);
    let lease = match done_rx.recv_timeout(UPGRADE_LEASE_WAIT) {
        Ok(UpgradeOutcome::Granted(lease)) => lease,
        Ok(UpgradeOutcome::Refused(reason)) => {
            eprintln!("serve-attach: upgrade refused after 101: {reason:?}");
            return;
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            eprintln!("serve-attach: upgrade lease timed out");
            return;
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            eprintln!("serve-attach: upgrade relay vanished");
            return;
        }
    };
    let drain = drain_upgrade_prefix(upgraded.stream_mut(), MAX_PIPELINED_UPGRADE);
    #[cfg(test)]
    prefix_drain_barrier_handoff(key);
    drop(upgraded);
    let max_pipeline = usize::try_from(MAX_PIPELINED_UPGRADE).expect("128 KiB");
    let mut prefix = match drain {
        Ok(p) => p,
        Err(PrefixDrainError::TooLarge { len, cap }) => {
            eprintln!(
                "serve-attach: pipelined prefix exceeds {cap} bytes (collected {len}); resetting"
            );
            reset_with_linger_zero(lease.client);
            return;
        }
        Err(PrefixDrainError::Io(error)) => {
            eprintln!("serve-attach: pipelined prefix drain failed: {error}; resetting");
            reset_with_linger_zero(lease.client);
            return;
        }
    };
    if combined_pipeline_too_large(prefix.len(), lease.trailing.len(), max_pipeline) {
        eprintln!("serve-attach: combined pipeline prefix exceeds {max_pipeline} bytes; resetting");
        reset_with_linger_zero(lease.client);
        return;
    }
    prefix.extend_from_slice(&lease.trailing);
    run_session_with_mode(lease.client, &mut session.herdr, prefix, spec);
}

#[derive(Debug, PartialEq, Eq)]
enum WsEvent {
    Text(Vec<u8>),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close { code: Option<u16> },
}

#[derive(Debug)]
struct WsProtocolError {
    code: u16,
}

impl WsProtocolError {
    const fn new(code: u16) -> Self {
        Self { code }
    }
}

enum ParsedFrame {
    Data {
        opcode: u8,
        fin: bool,
        payload: Vec<u8>,
    },
    Continuation(bool, Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<u16>),
}

fn valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

#[derive(Debug)]
struct WsDecoder {
    buf: Vec<u8>,
    head: usize,
    message: Vec<u8>,
    message_opcode: Option<u8>,
}

impl WsDecoder {
    fn new(initial: Vec<u8>) -> Result<Self, WsProtocolError> {
        if initial.len() > MAX_CLIENT_BUF {
            return Err(WsProtocolError::new(CLOSE_TOO_BIG));
        }
        Ok(Self {
            buf: initial,
            head: 0,
            message: Vec::new(),
            message_opcode: None,
        })
    }

    fn buffer_len(&self) -> usize {
        self.buf.len().saturating_sub(self.head)
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.head = 0;
        self.message.clear();
        self.message_opcode = None;
    }

    fn compact_if_needed(&mut self) {
        if self.head == self.buf.len() {
            self.buf.clear();
            self.head = 0;
        } else if self.head >= self.buf.len() / 2 {
            self.buf.drain(..self.head);
            self.head = 0;
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), WsProtocolError> {
        if self.buffer_len().saturating_add(bytes.len()) > MAX_CLIENT_BUF {
            return Err(WsProtocolError::new(CLOSE_TOO_BIG));
        }
        self.compact_if_needed();
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn finish_data(opcode: u8, data: Vec<u8>) -> Result<WsEvent, WsProtocolError> {
        if opcode == OP_TEXT {
            if std::str::from_utf8(&data).is_err() {
                return Err(WsProtocolError::new(CLOSE_BAD_UTF8));
            }
            Ok(WsEvent::Text(data))
        } else {
            Ok(WsEvent::Binary(data))
        }
    }

    fn next_event(&mut self) -> Result<Option<WsEvent>, WsProtocolError> {
        loop {
            let Some(frame) = self.parse_frame()? else {
                return Ok(None);
            };
            match frame {
                ParsedFrame::Data {
                    opcode,
                    fin,
                    payload,
                } => {
                    if self.message_opcode.is_some() {
                        return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                    }
                    if payload.len() > MAX_INBOUND_MESSAGE {
                        return Err(WsProtocolError::new(CLOSE_TOO_BIG));
                    }
                    if fin {
                        self.message_opcode = None;
                        return Self::finish_data(opcode, payload).map(Some);
                    }
                    self.message_opcode = Some(opcode);
                    self.message = payload;
                }
                ParsedFrame::Continuation(fin, payload) => {
                    let opcode = self
                        .message_opcode
                        .ok_or_else(|| WsProtocolError::new(CLOSE_PROTOCOL))?;
                    if self.message.len().saturating_add(payload.len()) > MAX_INBOUND_MESSAGE {
                        return Err(WsProtocolError::new(CLOSE_TOO_BIG));
                    }
                    self.message.extend_from_slice(&payload);
                    if fin {
                        let data = std::mem::take(&mut self.message);
                        self.message_opcode = None;
                        return Self::finish_data(opcode, data).map(Some);
                    }
                }
                ParsedFrame::Ping(p) => return Ok(Some(WsEvent::Ping(p))),
                ParsedFrame::Pong(p) => return Ok(Some(WsEvent::Pong(p))),
                ParsedFrame::Close(code) => return Ok(Some(WsEvent::Close { code })),
            }
        }
    }

    fn parse_frame(&mut self) -> Result<Option<ParsedFrame>, WsProtocolError> {
        let available = &self.buf[self.head..];
        if available.len() < 2 {
            return Ok(None);
        }
        let (first, second) = (available[0], available[1]);
        let (fin, opcode) = (first & 0x80 != 0, first & 0x0F);
        if first & 0x70 != 0 {
            return Err(WsProtocolError::new(CLOSE_PROTOCOL));
        }
        let masked = second & 0x80 != 0;
        let (header_len, payload_len): (usize, usize) = match second & 0x7F {
            126 => {
                if available.len() < 4 {
                    return Ok(None);
                }
                let declared = u16::from_be_bytes([available[2], available[3]]);
                if declared < 126 {
                    return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                }
                (4, usize::from(declared))
            }
            127 => {
                if available.len() < 10 {
                    return Ok(None);
                }
                let raw = u64::from_be_bytes(available[2..10].try_into().expect("8"));
                if raw < 65_536 {
                    return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                }
                (10, usize::try_from(raw).unwrap_or(usize::MAX))
            }
            n => (2, usize::from(n)),
        };
        if payload_len > MAX_INBOUND_FRAME {
            return Err(WsProtocolError::new(CLOSE_TOO_BIG));
        }
        if !masked {
            return Err(WsProtocolError::new(CLOSE_PROTOCOL));
        }
        let frame_len = header_len + 4 + payload_len;
        if available.len() < frame_len {
            return Ok(None);
        }
        let mask: [u8; 4] = available[header_len..header_len + 4].try_into().expect("4");
        let mut payload = available[header_len + 4..frame_len].to_vec();
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        self.head += frame_len;
        self.compact_if_needed();
        match opcode {
            OP_TEXT | OP_BINARY => Ok(Some(ParsedFrame::Data {
                opcode,
                fin,
                payload,
            })),
            OP_CONTINUATION => Ok(Some(ParsedFrame::Continuation(fin, payload))),
            OP_PING | OP_PONG | OP_CLOSE => {
                if !fin || payload.len() > 125 {
                    return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                }
                match opcode {
                    OP_PING => Ok(Some(ParsedFrame::Ping(payload))),
                    OP_PONG => Ok(Some(ParsedFrame::Pong(payload))),
                    _ => {
                        let code = if payload.is_empty() {
                            None
                        } else if payload.len() == 1 {
                            return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                        } else {
                            let code = u16::from_be_bytes([payload[0], payload[1]]);
                            if !valid_close_code(code) {
                                return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                            }
                            if std::str::from_utf8(&payload[2..]).is_err() {
                                return Err(WsProtocolError::new(CLOSE_BAD_UTF8));
                            }
                            Some(code)
                        };
                        Ok(Some(ParsedFrame::Close(code)))
                    }
                }
            }
            _ => Err(WsProtocolError::new(CLOSE_PROTOCOL)),
        }
    }
}

fn encode_frame(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(2 + payload.len() + 8);
    frame.push(if fin { 0x80 } else { 0 } | opcode);
    let len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
    if let Ok(n) = u8::try_from(len)
        && n <= 125
    {
        frame.push(n);
    } else if let Ok(n) = u16::try_from(len) {
        frame.push(126);
        frame.extend_from_slice(&n.to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&len.to_be_bytes());
    }
    frame.extend_from_slice(payload);
    frame
}

fn close_payload(code: u16, reason: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(2 + reason.len().min(123));
    payload.extend_from_slice(&code.to_be_bytes());
    payload.extend_from_slice(&close_reason_bytes(reason));
    payload
}

#[derive(Debug)]
enum FlushError {
    Expired,
    Io(io::Error),
}

#[derive(Default)]
struct WsOut {
    bytes: Vec<u8>,
    sent: usize,
    frame_ends: Vec<usize>,
    mid_frame_at_zero: bool,
}

impl WsOut {
    fn append_encoded(&mut self, frame: &[u8]) {
        self.bytes.extend_from_slice(frame);
        self.frame_ends.push(self.bytes.len());
    }

    fn push_frame(&mut self, opcode: u8, fin: bool, payload: &[u8]) -> bool {
        let frame = encode_frame(opcode, fin, payload);
        if self.pending_bytes().saturating_add(frame.len()) > MAX_OUTBOUND_BYTES {
            return false;
        }
        self.append_encoded(&frame);
        true
    }

    fn push_text_json(&mut self, value: &Value) -> bool {
        self.push_frame(OP_TEXT, true, value.to_string().as_bytes())
    }

    #[cfg(test)]
    fn push_close(&mut self, code: u16, reason: &[u8]) -> bool {
        self.push_frame(OP_CLOSE, true, &close_payload(code, reason))
    }

    fn push_terminal_close(&mut self, code: u16, reason: &[u8]) {
        let frame = encode_frame(OP_CLOSE, true, &close_payload(code, reason));
        self.append_encoded(&frame);
    }

    fn compact(&mut self) {
        let sent = self.sent;
        if sent == 0 {
            return;
        }
        let ended_on_boundary =
            sent >= self.bytes.len() || self.frame_ends.binary_search(&sent).is_ok();
        self.bytes.drain(..sent);
        for end in &mut self.frame_ends {
            *end = end.saturating_sub(sent);
        }
        self.frame_ends.retain(|&end| end > 0);
        self.sent = 0;
        self.mid_frame_at_zero = !ended_on_boundary && !self.bytes.is_empty();
    }

    fn compact_if_needed(&mut self) {
        if self.sent >= WS_COMPACT_AFTER_SENT || self.bytes.len() > MAX_OUTBOUND_BYTES {
            self.compact();
        }
    }

    fn push_binary_message(&mut self, data: &[u8]) -> bool {
        if data.is_empty() {
            return self.push_frame(OP_BINARY, true, &[]);
        }
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + OUT_FRAME_CHUNK).min(data.len());
            let op = if offset == 0 {
                OP_BINARY
            } else {
                OP_CONTINUATION
            };
            if !self.push_frame(op, end == data.len(), &data[offset..end]) {
                return false;
            }
            offset = end;
        }
        true
    }

    fn pending_bytes(&self) -> usize {
        self.bytes.len() - self.sent
    }

    fn is_flushed(&self) -> bool {
        self.sent >= self.bytes.len()
    }

    fn flush(
        &mut self,
        client: &mut std::net::TcpStream,
        deadline: StreamDeadline,
    ) -> Result<usize, FlushError> {
        let mut written_total = 0;
        loop {
            if deadline_expired(deadline) {
                return Err(FlushError::Expired);
            }
            if self.sent >= self.bytes.len() {
                break;
            }
            match client.write(&self.bytes[self.sent..]) {
                Ok(0) => {
                    return Err(FlushError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "websocket client write returned 0",
                    )));
                }
                Ok(written) => {
                    self.sent += written;
                    written_total += written;
                    self.compact_if_needed();
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.compact_if_needed();
                    return Ok(written_total);
                }
                Err(e) => return Err(FlushError::Io(e)),
            }
        }
        self.clear();
        Ok(written_total)
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.sent = 0;
        self.frame_ends.clear();
        self.mid_frame_at_zero = false;
    }

    fn truncate_to_current_frame(&mut self) {
        let at_boundary = if self.sent == 0 {
            !self.mid_frame_at_zero
        } else {
            self.frame_ends.binary_search(&self.sent).is_ok()
        };
        if at_boundary {
            self.clear();
            return;
        }
        let end = if self.sent == 0 {
            self.frame_ends.first().copied()
        } else {
            self.frame_ends.iter().copied().find(|&e| e > self.sent)
        };
        let Some(end) = end else {
            return;
        };
        self.bytes = self.bytes[self.sent..end].to_vec();
        self.sent = 0;
        self.frame_ends = vec![self.bytes.len()];
        self.mid_frame_at_zero = true;
    }
}

fn close_reason_bytes(reason: &[u8]) -> Vec<u8> {
    if let Ok(text) = std::str::from_utf8(reason) {
        let mut end = text.len().min(123);
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text.as_bytes()[..end].to_vec();
    }
    b"terminal closed".to_vec()
}

#[cfg(test)]
fn parse_ack(bytes: &[u8]) -> Option<u64> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let object = value.as_object()?;
    (object.len() == 2 && object.get("type")?.as_str() == Some("ack"))
        .then(|| object.get("bytes")?.as_u64())
        .flatten()
}

struct CloseDown {
    since: Instant,
    wait_echo: bool,
    extend_on_progress: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseQueue {
    PreserveQueued,
    TruncateToCurrentFrame,
}

fn begin_close(
    out: &mut WsOut,
    close_sent: &mut bool,
    closing: &mut Option<CloseDown>,
    code: u16,
    reason: &[u8],
    now: Instant,
    queue: CloseQueue,
) {
    if *close_sent {
        return;
    }
    *close_sent = true;
    if queue == CloseQueue::TruncateToCurrentFrame {
        out.truncate_to_current_frame();
    }
    out.push_terminal_close(code, reason);
    *closing = Some(CloseDown {
        since: now,
        wait_echo: true,
        extend_on_progress: queue == CloseQueue::PreserveQueued,
    });
}

fn close_grace_elapsed(down: &CloseDown, now: Instant) -> bool {
    down.since
        .checked_add(CLOSE_GRACE)
        .is_some_and(|d| d.saturating_duration_since(now).is_zero())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseCheckpoint {
    Continue,
    ExpirePrincipal,
    CloseGrace,
}

fn close_checkpoint(
    deadline: StreamDeadline,
    closing: Option<&CloseDown>,
    clocks: Clocks,
) -> CloseCheckpoint {
    if stream_window(deadline, clocks) == StreamWindow::Expired {
        CloseCheckpoint::ExpirePrincipal
    } else if closing.is_some_and(|d| close_grace_elapsed(d, clocks.monotonic)) {
        CloseCheckpoint::CloseGrace
    } else {
        CloseCheckpoint::Continue
    }
}

fn apply_drain_close_latch(down: &mut CloseDown, now: Instant) {
    down.extend_on_progress = false;
    down.since = now;
}

fn note_close_write_progress(
    down: &mut CloseDown,
    written: usize,
    out_flushed: bool,
    flush_now: Instant,
) {
    if written > 0 && down.extend_on_progress && !close_grace_elapsed(down, flush_now) {
        down.since = flush_now;
    }
    if out_flushed {
        down.extend_on_progress = false;
    }
}

fn deadline_expired(deadline: StreamDeadline) -> bool {
    stream_window(deadline, Clocks::now()) == StreamWindow::Expired
}

fn expire_session(client: std::net::TcpStream, herdr: &mut UpstreamAttach) {
    eprintln!("serve-attach: session deadline expired; resetting client");
    queue_upstream_close(herdr);
    let _ = herdr.flush_outbound();
    reset_with_linger_zero(client);
}

fn poll_timeout(deadline: StreamDeadline, closing: Option<&CloseDown>, now: Instant) -> Timespec {
    let mut wait = Duration::from_millis(TICK_MILLIS);
    match stream_window(deadline, Clocks::now()) {
        StreamWindow::Unbounded => {}
        StreamWindow::Remaining(rem) => wait = wait.min(rem),
        StreamWindow::Expired => wait = Duration::ZERO,
    }
    if let Some(down) = closing {
        let grace_end = down.since.checked_add(CLOSE_GRACE).unwrap_or(down.since);
        wait = wait.min(grace_end.saturating_duration_since(now));
    }
    Timespec::try_from(wait).expect("<=200ms fits Timespec")
}

fn reset_with_linger_zero(client: std::net::TcpStream) {
    let _ = sockopt::set_socket_linger(&client, Some(Duration::ZERO));
    drop(client);
}

fn note_write_progress(written: usize, pending: usize, since: &mut Option<Instant>, now: Instant) {
    if pending == 0 {
        *since = None;
    } else if written > 0 || since.is_none() {
        *since = Some(now);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ClientReadPoll {
    #[default]
    Active,
    Eof,
    AbortDrainCapped,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum HerdrLinkPoll {
    #[default]
    Live,
    Eof,
    Dead,
}

#[derive(Debug, Clone, Copy, Default)]
struct SessionPollState {
    client_read: ClientReadPoll,
    client_out_bytes: usize,
    close_sent: bool,
    herdr_link: HerdrLinkPoll,
    herdr_outbound_pending: bool,
}

fn session_poll_interest(state: SessionPollState) -> (PollFlags, PollFlags, bool) {
    let bit = |on, f| if on { f } else { PollFlags::empty() };
    let client_events = bit(state.client_read == ClientReadPoll::Active, PollFlags::IN)
        | bit(state.client_out_bytes > 0, PollFlags::OUT);
    let herdr_in = !state.close_sent
        && state.herdr_link == HerdrLinkPoll::Live
        && state.client_out_bytes < OUTPUT_HIGH_WATER;
    let herdr_events = if state.herdr_link == HerdrLinkPoll::Dead {
        PollFlags::empty()
    } else {
        bit(herdr_in, PollFlags::IN) | bit(state.herdr_outbound_pending, PollFlags::OUT)
    };
    (client_events, herdr_events, !herdr_events.is_empty())
}

struct ClientEventCtx<'a> {
    out: &'a mut WsOut,
    herdr: &'a mut UpstreamAttach,
    close_sent: &'a mut bool,
    closing: &'a mut Option<CloseDown>,
    client_echoed_close: &'a mut bool,
    pending_ack: &'a mut u64,
    ack_stall_since: &'a mut Option<Instant>,
    protocol_failure: &'a mut Option<WsProtocolError>,
    mode: AttachMode,
}

impl ClientEventCtx<'_> {
    fn close_with(&mut self, code: u16, reason: &[u8]) {
        queue_upstream_close(self.herdr);
        begin_close(
            self.out,
            self.close_sent,
            self.closing,
            code,
            reason,
            Instant::now(),
            CloseQueue::TruncateToCurrentFrame,
        );
    }

    fn fail_upstream_queue(&mut self, error: &GlobalHerdrError) -> bool {
        eprintln!("serve-attach: herdr upstream queue overflow: {error}");
        self.close_with(CLOSE_INTERNAL, b"upstream outbound queue limit");
        if let Some(down) = self.closing.as_mut() {
            down.wait_echo = false;
        }
        true
    }

    fn handle_event(&mut self, event: WsEvent) -> bool {
        match event {
            WsEvent::Text(data) => {
                if *self.close_sent {
                    return false;
                }
                match parse_client_control(&data, self.mode) {
                    Ok(ClientControl::Ack(ack))
                        if ack >= 1 && ack <= *self.pending_ack && u32::try_from(ack).is_ok() =>
                    {
                        *self.pending_ack -= ack;
                        if let Err(error) = self
                            .herdr
                            .queue_credit(u32::try_from(ack).expect("guard proved u32"))
                        {
                            return self.fail_upstream_queue(&error);
                        }
                        *self.ack_stall_since = (*self.pending_ack != 0).then(Instant::now);
                    }
                    Ok(ClientControl::Input(text)) => {
                        if let Err(error) = self.herdr.queue_input(text.as_bytes()) {
                            return self.fail_upstream_queue(&error);
                        }
                    }
                    Ok(ClientControl::Resize { cols, rows }) => {
                        if let Err(error) = self.herdr.queue_resize(cols, rows) {
                            return self.fail_upstream_queue(&error);
                        }
                    }
                    _ => self
                        .close_with(CLOSE_POLICY, b"unsupported or invalid attach control frame"),
                }
            }
            WsEvent::Binary(_) => {
                if !*self.close_sent {
                    self.close_with(
                        CLOSE_POLICY,
                        b"binary frames are not accepted on the attach session",
                    );
                }
            }
            WsEvent::Ping(payload) => {
                if *self.close_sent {
                    return false;
                }
                if !self.out.push_frame(OP_PONG, true, &payload) {
                    *self.protocol_failure = Some(WsProtocolError::new(CLOSE_TOO_BIG));
                    return true;
                }
            }
            WsEvent::Pong(_) => {}
            WsEvent::Close { code } => {
                *self.client_echoed_close = true;
                queue_upstream_close(self.herdr);
                if !*self.close_sent {
                    *self.close_sent = true;
                    self.out
                        .push_terminal_close(code.unwrap_or(CLOSE_NORMAL), &[]);
                    *self.closing = Some(CloseDown {
                        since: Instant::now(),
                        wait_echo: false,
                        extend_on_progress: true,
                    });
                }
            }
        }
        self.protocol_failure.is_some()
    }

    fn drain(&mut self, decoder: &mut WsDecoder) -> bool {
        loop {
            match decoder.next_event() {
                Ok(Some(event)) => {
                    if self.handle_event(event) {
                        return true;
                    }
                }
                Ok(None) => return false,
                Err(error) => {
                    *self.protocol_failure = Some(error);
                    return true;
                }
            }
        }
    }
}

enum AbortReadPhase {
    Draining(usize),
    Capped,
    Eof,
}

enum ClientPhase {
    Open,
    Eof,
    Aborted {
        write_shutdown: bool,
        read: AbortReadPhase,
    },
}

struct GridState {
    ready_sent: bool,
    cols: u16,
    rows: u16,
}

struct HerdrPipe<'a> {
    stream: &'a mut UpstreamAttach,
    dead: bool,
}

enum DrainPhase {
    Running,
    Draining,
}

struct SessionState<'a> {
    herdr: HerdrPipe<'a>,
    spec: SessionSpec<'a>,
    decoder: WsDecoder,
    out: WsOut,
    read_chunk: [u8; CLIENT_READ_CHUNK],
    pending_ack: u64,
    grid: GridState,
    closing: Option<CloseDown>,
    close_sent: bool,
    client_echoed_close: bool,
    drain: DrainPhase,
    client: ClientPhase,
    ack_stall_since: Option<Instant>,
    write_stall_since: Option<Instant>,
    protocol_failure: Option<WsProtocolError>,
    last_ws_activity: Instant,
}

enum FlushOutcome {
    Continue,
    Exit,
    Expired,
}

impl SessionState<'_> {
    fn close_with(&mut self, code: u16, reason: &[u8], now: Instant, queue: CloseQueue) {
        queue_upstream_close(self.herdr.stream);
        begin_close(
            &mut self.out,
            &mut self.close_sent,
            &mut self.closing,
            code,
            reason,
            now,
            queue,
        );
    }

    fn flush_both(&mut self, client: &mut std::net::TcpStream, label: &str) -> FlushOutcome {
        match close_checkpoint(self.spec.deadline, self.closing.as_ref(), Clocks::now()) {
            CloseCheckpoint::ExpirePrincipal => return FlushOutcome::Expired,
            CloseCheckpoint::CloseGrace => return FlushOutcome::Exit,
            CloseCheckpoint::Continue => {}
        }
        match self.out.flush(client, self.spec.deadline) {
            Ok(written) => {
                let flush_now = Instant::now();
                if written > 0 {
                    self.last_ws_activity = flush_now;
                }
                note_write_progress(
                    written,
                    self.out.pending_bytes(),
                    &mut self.write_stall_since,
                    flush_now,
                );
                if let Some(down) = self.closing.as_mut() {
                    note_close_write_progress(down, written, self.out.is_flushed(), flush_now);
                }
            }
            Err(FlushError::Expired) => return FlushOutcome::Expired,
            Err(FlushError::Io(error)) => {
                eprintln!("serve-attach: websocket write{label}: {error}");
                return FlushOutcome::Exit;
            }
        }
        if !self.herdr.dead
            && let Err(error) = self.herdr.stream.flush_outbound()
        {
            eprintln!("serve-attach: herdr outbound write{label}: {error}");
            self.herdr.dead = true;
            queue_upstream_close(self.herdr.stream);
            if self.closing.is_none() {
                self.close_with(
                    CLOSE_INTERNAL,
                    b"herdr outbound write failed",
                    Instant::now(),
                    CloseQueue::TruncateToCurrentFrame,
                );
            }
        }
        FlushOutcome::Continue
    }

    fn drain_decoder(&mut self) -> bool {
        let mut ctx = ClientEventCtx {
            out: &mut self.out,
            herdr: self.herdr.stream,
            close_sent: &mut self.close_sent,
            closing: &mut self.closing,
            client_echoed_close: &mut self.client_echoed_close,
            pending_ack: &mut self.pending_ack,
            ack_stall_since: &mut self.ack_stall_since,
            protocol_failure: &mut self.protocol_failure,
            mode: self.spec.mode,
        };
        ctx.drain(&mut self.decoder)
    }

    fn drain_abort_stream(&mut self, client: &mut std::net::TcpStream) {
        if let ClientPhase::Aborted { read, .. } = &mut self.client
            && let AbortReadPhase::Draining(drained) = read
        {
            match drain_aborted_client(client, &mut self.read_chunk, drained) {
                AbortDrain::Eof => *read = AbortReadPhase::Eof,
                AbortDrain::Capped => *read = AbortReadPhase::Capped,
                AbortDrain::Pending => {}
            }
        }
    }

    fn read_client_turn(
        &mut self,
        client: &mut std::net::TcpStream,
        client_rev: PollFlags,
    ) -> bool {
        if matches!(self.client, ClientPhase::Aborted { .. }) {
            if client_rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                self.drain_abort_stream(client);
            }
            return true;
        }
        let mut turn_failed = self.drain_decoder();
        let mut bytes_read_this_turn = 0usize;
        if !turn_failed
            && matches!(self.client, ClientPhase::Open)
            && client_rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
        {
            'read_turn: loop {
                if self.protocol_failure.is_some() {
                    turn_failed = true;
                    break;
                }
                let remaining = MAX_CLIENT_BUF.saturating_sub(self.decoder.buffer_len());
                if remaining == 0 {
                    self.protocol_failure = Some(WsProtocolError::new(CLOSE_TOO_BIG));
                    turn_failed = true;
                    break;
                }
                if MAX_CLIENT_BUF.saturating_sub(bytes_read_this_turn) == 0 {
                    break 'read_turn;
                }
                let read_len =
                    turn_read_len(remaining, bytes_read_this_turn, self.read_chunk.len());
                match client.read(&mut self.read_chunk[..read_len]) {
                    Ok(0) => {
                        self.client = ClientPhase::Eof;
                        queue_upstream_close(self.herdr.stream);
                        if !self.herdr.dead && self.herdr.stream.flush_outbound().is_err() {
                            eprintln!(
                                "serve-attach: herdr outbound flush on client half-close failed"
                            );
                            self.herdr.dead = true;
                        }
                        break;
                    }
                    Ok(read) => {
                        bytes_read_this_turn += read;
                        if let Err(error) = self.decoder.push(&self.read_chunk[..read]) {
                            self.protocol_failure = Some(error);
                            turn_failed = true;
                            break;
                        }
                        if self.drain_decoder() {
                            turn_failed = true;
                            break;
                        }
                        if bytes_read_this_turn >= MAX_CLIENT_BUF {
                            break 'read_turn;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        eprintln!("serve-attach: client read: {error}");
                        return false;
                    }
                }
            }
        }
        if bytes_read_this_turn > 0 {
            self.last_ws_activity = Instant::now();
        }
        if !turn_failed {
            let _ = self.drain_decoder();
        }
        true
    }

    fn send_ready(&mut self) -> bool {
        let (cols, rows) = clamp_resize_dims(self.grid.cols, self.grid.rows);
        self.grid.cols = cols;
        self.grid.rows = rows;
        self.grid.ready_sent = true;
        self.out.push_text_json(&json!({
            "type": "ready", "mode": self.spec.mode.wire(), "address": self.spec.address,
            "cols": cols, "rows": rows,
        }))
    }

    fn pull_herdr_frames(&mut self) {
        if self.herdr.dead || self.close_sent || self.out.pending_bytes() >= OUTPUT_HIGH_WATER {
            return;
        }
        let mut outbound_overflow = false;
        'pull: loop {
            match self.herdr.stream.poll_frame() {
                Ok(Some(HerdrAttachFrame::Resize { cols, rows })) => {
                    let (cols, rows) = clamp_resize_dims(cols, rows);
                    self.grid.cols = cols;
                    self.grid.rows = rows;
                    let queued = if self.grid.ready_sent {
                        self.out
                            .push_text_json(&json!({ "type": "size", "cols": cols, "rows": rows }))
                    } else {
                        self.send_ready()
                    };
                    if !queued {
                        outbound_overflow = true;
                        break 'pull;
                    }
                }
                Ok(Some(HerdrAttachFrame::Data(bytes))) => {
                    if !self.grid.ready_sent && !self.send_ready() {
                        outbound_overflow = true;
                        break 'pull;
                    }
                    let was_unacked = self.pending_ack == 0;
                    self.pending_ack = self
                        .pending_ack
                        .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                    if was_unacked {
                        self.ack_stall_since = Some(Instant::now());
                    }
                    if !self.out.push_binary_message(&bytes) {
                        outbound_overflow = true;
                        break 'pull;
                    }
                }
                Ok(Some(HerdrAttachFrame::Close(reason))) => {
                    self.close_with(
                        CLOSE_NORMAL,
                        &close_reason_bytes(&reason),
                        Instant::now(),
                        CloseQueue::PreserveQueued,
                    );
                    break;
                }
                Ok(None) => {
                    if self.herdr.stream.eof() {
                        self.close_with(
                            CLOSE_NORMAL,
                            b"terminal connection closed",
                            Instant::now(),
                            CloseQueue::PreserveQueued,
                        );
                    }
                    break;
                }
                Err(error) => {
                    eprintln!("serve-attach: herdr frame: {error}");
                    self.close_with(
                        CLOSE_INTERNAL,
                        b"terminal stream error",
                        Instant::now(),
                        CloseQueue::TruncateToCurrentFrame,
                    );
                    break;
                }
            }
        }
        if outbound_overflow {
            eprintln!(
                "serve-attach: outbound queue exceeded {MAX_OUTBOUND_BYTES} bytes; disconnecting 1009"
            );
            self.close_with(
                CLOSE_TOO_BIG,
                b"outbound queue limit",
                Instant::now(),
                CloseQueue::TruncateToCurrentFrame,
            );
        }
    }

    fn check_drain_and_stalls(&mut self, now: Instant) {
        if matches!(self.drain, DrainPhase::Running) && draining() {
            self.drain = DrainPhase::Draining;
            if self.close_sent {
                queue_upstream_close(self.herdr.stream);
                if let Some(down) = self.closing.as_mut()
                    && down.extend_on_progress
                {
                    apply_drain_close_latch(down, now);
                }
            } else {
                self.close_with(
                    CLOSE_DRAIN,
                    b"server draining",
                    now,
                    CloseQueue::TruncateToCurrentFrame,
                );
            }
        }
        if !self.close_sent {
            for (active, is_ack, label, reason) in [
                (
                    self.pending_ack > 0,
                    true,
                    "ack",
                    b"observe ack stall".as_slice(),
                ),
                (
                    self.out.pending_bytes() > 0,
                    false,
                    "write",
                    b"observe write stall".as_slice(),
                ),
            ] {
                if self.close_sent {
                    break;
                }
                let since_slot = if is_ack {
                    &mut self.ack_stall_since
                } else {
                    &mut self.write_stall_since
                };
                if active {
                    let since = *since_slot.get_or_insert(now);
                    if now.duration_since(since) >= STALL_TIMEOUT {
                        eprintln!(
                            "serve-attach: {label} stall for {STALL_TIMEOUT:?}; closing 1011"
                        );
                        self.close_with(
                            CLOSE_INTERNAL,
                            reason,
                            now,
                            CloseQueue::TruncateToCurrentFrame,
                        );
                    }
                } else {
                    *since_slot = None;
                }
            }
        }
        if !self.close_sent
            && matches!(self.client, ClientPhase::Open)
            && self.out.is_flushed()
            && now.duration_since(self.last_ws_activity) >= WS_PING_INTERVAL
        {
            let _ = self.out.push_frame(OP_PING, true, &[]);
            self.last_ws_activity = now;
        }
    }

    fn check_close_ready(&mut self, client: &mut std::net::TcpStream) -> FlushOutcome {
        match close_checkpoint(self.spec.deadline, self.closing.as_ref(), Clocks::now()) {
            CloseCheckpoint::ExpirePrincipal => FlushOutcome::Expired,
            CloseCheckpoint::CloseGrace => FlushOutcome::Exit,
            CloseCheckpoint::Continue => {
                if let Some(down) = self.closing.as_ref()
                    && self.out.is_flushed()
                    && (!down.wait_echo || self.client_echoed_close)
                {
                    let ClientPhase::Aborted {
                        write_shutdown,
                        read,
                    } = &mut self.client
                    else {
                        return FlushOutcome::Exit;
                    };
                    if !*write_shutdown {
                        let _ = client.shutdown(std::net::Shutdown::Write);
                        *write_shutdown = true;
                    }
                    if matches!(read, AbortReadPhase::Draining(_)) {
                        self.drain_abort_stream(client);
                    }
                    if matches!(
                        self.client,
                        ClientPhase::Aborted {
                            read: AbortReadPhase::Eof | AbortReadPhase::Capped,
                            ..
                        }
                    ) {
                        return FlushOutcome::Exit;
                    }
                }
                FlushOutcome::Continue
            }
        }
    }

    fn poll_client(&mut self, client: &std::net::TcpStream) -> Result<Option<PollFlags>, ()> {
        let client_read = match self.client {
            ClientPhase::Eof
            | ClientPhase::Aborted {
                read: AbortReadPhase::Eof,
                ..
            } => ClientReadPoll::Eof,
            ClientPhase::Aborted {
                read: AbortReadPhase::Capped,
                ..
            } => ClientReadPoll::AbortDrainCapped,
            ClientPhase::Open
            | ClientPhase::Aborted {
                read: AbortReadPhase::Draining(_),
                ..
            } => ClientReadPoll::Active,
        };
        let herdr_link = if self.herdr.dead {
            HerdrLinkPoll::Dead
        } else if self.herdr.stream.eof() {
            HerdrLinkPoll::Eof
        } else {
            HerdrLinkPoll::Live
        };
        let (client_events, herdr_events, push_herdr) = session_poll_interest(SessionPollState {
            client_read,
            client_out_bytes: self.out.pending_bytes(),
            close_sent: self.close_sent,
            herdr_link,
            herdr_outbound_pending: self.herdr.stream.outbound_pending(),
        });
        let mut fds = vec![PollFd::new(client, client_events)];
        if push_herdr {
            fds.push(PollFd::new(self.herdr.stream, herdr_events));
        }
        let timeout = poll_timeout(self.spec.deadline, self.closing.as_ref(), Instant::now());
        match poll(&mut fds[..], Some(&timeout)) {
            Ok(_) => Ok(Some(fds[0].revents())),
            Err(Errno::INTR) => Ok(None),
            Err(error) => {
                eprintln!("serve-attach: poll: {error}");
                Err(())
            }
        }
    }

    fn step_after_poll(
        &mut self,
        client: &mut std::net::TcpStream,
        client_rev: PollFlags,
    ) -> FlushOutcome {
        match self.flush_both(client, " after poll") {
            FlushOutcome::Continue => {}
            other => return other,
        }
        if !self.read_client_turn(client, client_rev) {
            return FlushOutcome::Exit;
        }
        if let Some(error) = self.protocol_failure.take() {
            self.client = ClientPhase::Aborted {
                write_shutdown: false,
                read: AbortReadPhase::Draining(0),
            };
            self.decoder.clear();
            self.close_with(
                error.code,
                b"websocket protocol error",
                Instant::now(),
                CloseQueue::TruncateToCurrentFrame,
            );
            if let Some(down) = self.closing.as_mut() {
                down.wait_echo = false;
            }
        }
        if matches!(
            self.client,
            ClientPhase::Eof
                | ClientPhase::Aborted {
                    read: AbortReadPhase::Eof,
                    ..
                }
        ) {
            if self.out.is_flushed() {
                if deadline_expired(self.spec.deadline) {
                    return FlushOutcome::Expired;
                }
                if !matches!(
                    self.client,
                    ClientPhase::Aborted {
                        write_shutdown: true,
                        ..
                    }
                ) {
                    let _ = client.shutdown(std::net::Shutdown::Write);
                }
                return FlushOutcome::Exit;
            }
            if self.closing.is_none() {
                begin_close(
                    &mut self.out,
                    &mut self.close_sent,
                    &mut self.closing,
                    CLOSE_NORMAL,
                    b"client closed read side",
                    Instant::now(),
                    CloseQueue::PreserveQueued,
                );
            }
            if let Some(down) = self.closing.as_mut() {
                down.wait_echo = false;
            }
            return FlushOutcome::Continue;
        }
        self.pull_herdr_frames();
        FlushOutcome::Continue
    }
}

fn run_session_with_mode(
    mut client: std::net::TcpStream,
    herdr: &mut UpstreamAttach,
    trailing: Vec<u8>,
    spec: SessionSpec<'_>,
) {
    let decoder = match WsDecoder::new(trailing) {
        Ok(d) => d,
        Err(error) => {
            eprintln!("serve-attach: initial pipeline exceeds decoder cap: {error:?}");
            reset_with_linger_zero(client);
            return;
        }
    };
    let mut s = SessionState {
        herdr: HerdrPipe {
            stream: herdr,
            dead: false,
        },
        spec,
        decoder,
        out: WsOut::default(),
        read_chunk: [0_u8; CLIENT_READ_CHUNK],
        pending_ack: 0,
        grid: GridState {
            ready_sent: false,
            cols: spec.cols,
            rows: spec.rows,
        },
        closing: None,
        close_sent: false,
        client_echoed_close: false,
        drain: DrainPhase::Running,
        client: ClientPhase::Open,
        ack_stall_since: None,
        write_stall_since: None,
        protocol_failure: None,
        last_ws_activity: Instant::now(),
    };
    loop {
        s.check_drain_and_stalls(Instant::now());
        for outcome in [
            s.flush_both(&mut client, ""),
            s.check_close_ready(&mut client),
        ] {
            match outcome {
                FlushOutcome::Continue => {}
                FlushOutcome::Exit => return,
                FlushOutcome::Expired => return expire_session(client, s.herdr.stream),
            }
        }
        let client_rev = match s.poll_client(&client) {
            Ok(Some(rev)) => rev,
            Ok(None) => continue,
            Err(()) => return,
        };
        match s.step_after_poll(&mut client, client_rev) {
            FlushOutcome::Continue => {}
            FlushOutcome::Exit => return,
            FlushOutcome::Expired => return expire_session(client, s.herdr.stream),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::event::PollFlags;
    use std::io::BufRead;
    use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn masked_frame(opcode: u8, fin: bool, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(2 + 4 + payload.len());
        frame.push(if fin { 0x80 } else { 0 } | opcode);
        frame.push(0x80 | u8::try_from(payload.len()).expect("payload <= 125"));
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        frame
    }

    fn wire_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(9 + payload.len());
        frame.extend_from_slice(&channel.to_le_bytes());
        frame.push(kind);
        frame.extend_from_slice(&(u32::try_from(payload.len()).unwrap()).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn read_ws_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).unwrap();
        let op = hdr[0] & 0x0F;
        let len = match hdr[1] & 0x7F {
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).unwrap();
                usize::from(u16::from_be_bytes(ext))
            }
            n => usize::from(n),
        };
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).unwrap();
        (op, buf)
    }

    use crate::serve::tests::{UdsScratch, short_uds_sock_dir};

    type FrameLog = Arc<Mutex<Vec<(u32, u8, Vec<u8>)>>>;

    fn respond_mock_herdr_attach(conn: &mut UnixStream, interactive: bool) -> bool {
        let _ = conn.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
        );
        let mut hdr = [0u8; 9];
        if conn.read_exact(&mut hdr).is_err() {
            return false;
        }
        let len = u32::from_le_bytes(hdr[5..9].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; len];
        if conn.read_exact(&mut payload).is_err() {
            return false;
        }
        let attach: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(attach["params"]["observe"], !interactive);
        let reply = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"channel":7,"resize_notifications":{}}}}}"#,
            !interactive
        );
        let _ = conn.write_all(&wire_frame(0, WIRE_DATA, reply.as_bytes()));
        if !interactive {
            let _ = conn.write_all(&wire_frame(7, WIRE_RESIZE, &[80, 0, 24, 0]));
        }
        let _ = conn.flush();
        true
    }

    fn spawn_mock_herdr<F>(
        interactive: bool,
        after_reply: F,
    ) -> (
        std::path::PathBuf,
        UdsScratch,
        FrameLog,
        std::thread::JoinHandle<()>,
    )
    where
        F: FnOnce(&mut UnixStream, &FrameLog) + Send + 'static,
    {
        let dir = short_uds_sock_dir("att");
        let sock = dir.join("herdr.sock");
        let listener = UnixListener::bind(&sock).expect("bind mock herdr");
        let frames: FrameLog = Arc::new(Mutex::new(Vec::new()));
        let frames_t = Arc::clone(&frames);
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut hello_line = Vec::new();
            let mut b = [0u8; 1];
            while conn.read_exact(&mut b).is_ok() && b[0] != b'\n' {
                hello_line.push(b[0]);
            }
            let hello: Value = serde_json::from_slice(&hello_line).unwrap();
            assert_eq!(hello["method"], "hello");
            assert!(respond_mock_herdr_attach(&mut conn, interactive));
            after_reply(&mut conn, &frames_t);
        });
        (sock, dir, frames, handle)
    }

    fn drain_wire_frames_with(
        conn: &mut UnixStream,
        frames: &FrameLog,
        mut on_frame: impl FnMut(&mut UnixStream, u32, u8) -> bool,
    ) {
        let (mut pending, mut buf) = (Vec::new(), [0u8; 4096]);
        while let Ok(n) = conn.read(&mut buf) {
            if n == 0 {
                break;
            }
            pending.extend_from_slice(&buf[..n]);
            while pending.len() >= 9 {
                let len = u32::from_le_bytes(pending[5..9].try_into().unwrap()) as usize;
                if pending.len() < 9 + len {
                    break;
                }
                let (ch, kind) = (
                    u32::from_le_bytes(pending[0..4].try_into().unwrap()),
                    pending[4],
                );
                let pl = pending[9..9 + len].to_vec();
                pending.drain(..9 + len);
                frames.lock().unwrap().push((ch, kind, pl));
                if on_frame(conn, ch, kind) {
                    return;
                }
            }
        }
    }

    fn drain_wire_frames(conn: &mut UnixStream, frames: &FrameLog, stop_on_close: bool) {
        drain_wire_frames_with(conn, frames, |_, _, kind| {
            stop_on_close && kind == WIRE_CLOSE
        });
    }

    fn test_ticket(expires: Instant) -> Ticket {
        Ticket {
            origin: "http://127.0.0.1:8080".to_owned(),
            address: "t1".to_owned(),
            mode: AttachMode::Observe,
            visibility: DiscoveryScope::All,
            deadline: StreamDeadline::Unbounded,
            device_hash: None,
            expires,
        }
    }

    #[test]
    fn attach_protocol_parsing_and_policy_matrix() {
        assert_eq!(
            websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        for (path, expected) in [
            (
                "/api/agents/t1/attach-ticket",
                Some((AttachRoute::Ticket, "t1")),
            ),
            (
                "/api/agents/n252%2Ft1/attach",
                Some((AttachRoute::Stream, "n252%2Ft1")),
            ),
            ("/api/agents/t1/snapshot", None),
            ("/api/agents//attach", None),
            ("/api/agents/t1/attach/extra", None),
        ] {
            assert_eq!(parse_attach_path(path), expected, "{path}");
        }
        assert!(is_attach_path("/api/agents/t1/attach"));
        assert!(!is_attach_path("/api/stream"));

        for (origin, https, expected) in [
            (
                "http://127.0.0.1:8080",
                false,
                Some("http://127.0.0.1:8080"),
            ),
            ("http://host", false, Some("http://host:80")),
            ("https://host", false, Some("https://host:443")),
            ("http://host", true, None),
            ("null", false, None),
            ("http://host/path", false, None),
            ("http://[::1]:8080", false, Some("http://[::1]:8080")),
        ] {
            assert_eq!(canonical_origin_key(origin, https).as_deref(), expected);
        }

        for (body, expected) in [
            (&b""[..], Some(AttachMode::Observe)),
            (b"{}", Some(AttachMode::Observe)),
            (br#"{"mode":"observe"}"#, Some(AttachMode::Observe)),
            (br#"{"mode":""}"#, Some(AttachMode::Observe)),
            (br#"{"mode":"interactive"}"#, Some(AttachMode::Interactive)),
            (b"x", None),
            (b"[]", None),
            (br#"{"mode":"bogus"}"#, None),
            (br#"{"mode":"observe","extra":1}"#, None),
        ] {
            assert_eq!(parse_ticket_mode_body(body).ok(), expected);
        }
        assert_eq!(parse_attach_stream_dims("cols=120&rows=40"), (120, 40));
        assert_eq!(
            parse_attach_stream_dims("cols=99999&rows=99999"),
            (512, 256)
        );
        assert_eq!(
            parse_attach_stream_dims("cols=abc&rows=40"),
            (DEFAULT_COLS, 40)
        );

        assert_eq!(parse_ack(br#"{"type":"ack","bytes":42}"#), Some(42));
        assert_eq!(parse_ack(br#"{"type":"ack","bytes":-1}"#), None);
        assert_eq!(parse_ack(br#"{"type":"ack","bytes":1,"x":2}"#), None);

        assert_eq!(
            strict_protocol_tokens(&["spawn-terminal.v1, spawn-attach-ticket-abc"]).unwrap(),
            vec!["spawn-terminal.v1", "spawn-attach-ticket-abc"]
        );
        for bad in ["", "a,,b", "spawn terminal.v1", "a/b", "a;b"] {
            assert!(strict_protocol_tokens(&[bad]).is_err(), "{bad}");
        }

        assert!(first_connection_is_upgrade(&["keep-alive, Upgrade"]));
        assert!(!first_connection_is_upgrade(&["keep-alive", "upgrade"]));
        assert!(!first_connection_is_upgrade(&["upgradex"]));
        assert!(ticket_body_length_matches(4096, 4096));
        assert!(!ticket_body_length_matches(4096, 4095));

        assert_client_control_matrix();
    }

    fn assert_client_control_matrix() {
        assert_eq!(
            parse_client_control(br#"{"type":"ack","bytes":7}"#, AttachMode::Observe).unwrap(),
            ClientControl::Ack(7)
        );
        assert!(
            parse_client_control(br#"{"type":"input","data":"ls"}"#, AttachMode::Observe).is_err()
        );
        assert_eq!(
            parse_client_control(br#"{"type":"input","data":"ls"}"#, AttachMode::Interactive)
                .unwrap(),
            ClientControl::Input("ls".to_string())
        );
        assert_eq!(
            parse_client_control(
                br#"{"type":"resize","cols":120,"rows":40}"#,
                AttachMode::Interactive
            )
            .unwrap(),
            ClientControl::Resize {
                cols: 120,
                rows: 40
            }
        );
        assert!(
            parse_client_control(
                br#"{"type":"resize","cols":501,"rows":40}"#,
                AttachMode::Interactive
            )
            .is_err()
        );
        let over = serde_json::json!({"type":"input","data":"x".repeat(MAX_INPUT_DATA_BYTES + 1)})
            .to_string();
        assert!(parse_client_control(over.as_bytes(), AttachMode::Interactive).is_err());
    }

    #[test]
    fn ws_decoder_and_outbound_queue_contract() {
        let mut dec = WsDecoder::new(Vec::new()).unwrap();
        dec.push(&masked_frame(OP_TEXT, false, b"ab", [9, 8, 7, 6]))
            .unwrap();
        dec.push(&masked_frame(OP_CONTINUATION, true, b"cd", [5, 4, 3, 2]))
            .unwrap();
        dec.push(&masked_frame(OP_PING, true, b"hi", [1, 1, 1, 1]))
            .unwrap();
        assert_eq!(
            dec.next_event().unwrap(),
            Some(WsEvent::Text(b"abcd".to_vec()))
        );
        assert_eq!(
            dec.next_event().unwrap(),
            Some(WsEvent::Ping(b"hi".to_vec()))
        );

        for (bad_wire, expected_code) in [
            (
                vec![0x81, 0x05, b'h', b'e', b'l', b'l', b'o'],
                CLOSE_PROTOCOL,
            ),
            (
                vec![0x91, 0x85, 1, 2, 3, 4, b'h', b'e', b'l', b'l', b'o'],
                CLOSE_PROTOCOL,
            ),
            (vec![0x81, 0xFE, 0x00, 0x05], CLOSE_PROTOCOL),
            (
                masked_frame(OP_CLOSE, true, &[0x03, 0xFC], [1, 2, 3, 4]),
                CLOSE_PROTOCOL,
            ),
            (
                masked_frame(OP_CLOSE, true, &[0x03, 0xE8, 0xFF, 0xFE], [1, 2, 3, 4]),
                CLOSE_BAD_UTF8,
            ),
        ] {
            let mut bad = WsDecoder::new(bad_wire).unwrap();
            assert_eq!(bad.next_event().unwrap_err().code, expected_code);
        }
        assert_eq!(
            WsDecoder::new(vec![0; MAX_CLIENT_BUF + 1])
                .unwrap_err()
                .code,
            CLOSE_TOO_BIG
        );

        let mut out = WsOut::default();
        assert!(out.push_frame(OP_BINARY, true, &vec![b'q'; 4096]));
        let first_end = out.frame_ends[0];
        assert!(out.push_frame(OP_TEXT, true, b"later"));
        assert!(!out.push_frame(OP_BINARY, true, &vec![0; MAX_OUTBOUND_BYTES]));
        assert!(out.push_frame(OP_PING, true, &[]));
        out.sent = 100;
        out.compact();
        assert!(out.mid_frame_at_zero);
        let mut close_sent = false;
        let mut closing = None;
        begin_close(
            &mut out,
            &mut close_sent,
            &mut closing,
            CLOSE_TOO_BIG,
            b"outbound queue limit",
            Instant::now(),
            CloseQueue::TruncateToCurrentFrame,
        );
        assert!(close_sent && closing.is_some());
        assert_eq!(out.frame_ends.len(), 2);
        assert_eq!(out.frame_ends[0], first_end - 100);

        let mut close_out = WsOut::default();
        assert!(close_out.push_close(CLOSE_DRAIN, b"drain"));
        assert_eq!(
            encode_frame(OP_TEXT, true, b"hi"),
            vec![0x81, 0x02, b'h', b'i']
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cli = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _peer = listener.accept().unwrap().0;
        cli.set_nonblocking(true).unwrap();
        let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
        assert!(matches!(
            close_out.flush(&mut cli, StreamDeadline::Monotonic { closes_at: past }),
            Err(FlushError::Expired)
        ));
    }

    #[test]
    fn ticket_map_slots_drain_and_checkpoint_matrix() {
        let now = Instant::now();
        let mut map = TicketMap {
            by_token: HashMap::new(),
        };
        map.insert(
            "one".into(),
            test_ticket(now + Duration::from_secs(30)),
            now,
        );
        assert!(map.peek("one", now).is_some());
        assert!(map.redeem("one", now).is_some());
        assert!(map.redeem("one", now).is_none());
        map.insert(
            "old".into(),
            test_ticket(now.checked_sub(Duration::from_secs(1)).unwrap()),
            now,
        );
        assert!(map.redeem("old", now).is_none());
        for i in 0..TICKET_MAP_CAP + 2 {
            map.insert(
                format!("t{i}"),
                test_ticket(now + Duration::from_secs(i as u64 + 1)),
                now,
            );
        }
        assert_eq!(map.by_token.len(), TICKET_MAP_CAP);
        assert!(map.redeem("t0", now).is_none());
        assert!(map.redeem("t2", now).is_some());

        let ip = IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40));
        let guards: Vec<_> = (0..WS_PER_PEER)
            .map(|_| take_slot(Some(ip)).unwrap())
            .collect();
        assert_eq!(take_slot(Some(ip)).err(), Some(AttachBusy::Peer));
        drop(guards);
        let _reacquired = take_slot(Some(ip)).unwrap();

        let cap = usize::try_from(MAX_PIPELINED_UPGRADE).unwrap();
        assert!(!combined_pipeline_too_large(cap - 1, 1, cap));
        assert!(combined_pipeline_too_large(cap, 1, cap));
        assert_eq!(
            turn_read_len(MAX_CLIENT_BUF, MAX_CLIENT_BUF - 1, CLIENT_READ_CHUNK),
            1
        );
        assert_eq!(
            turn_read_len(MAX_CLIENT_BUF, MAX_CLIENT_BUF, CLIENT_READ_CHUNK),
            0
        );

        let exact = drain_upgrade_prefix(&mut io::Cursor::new(vec![0xCD; 4]), 4).unwrap();
        assert_eq!(exact.len(), 4);
        assert!(matches!(
            drain_upgrade_prefix(&mut io::Cursor::new(vec![0u8; 5]), 4),
            Err(PrefixDrainError::TooLarge { len: 5, cap: 4 })
        ));
        assert!(matches!(
            read_ticket_body_from(&mut vec![b'x'; TICKET_BODY_LIMIT + 1].as_slice()),
            Err(TicketBodyError::TooLarge)
        ));

        assert_checkpoint_and_poll_matrix(now);
    }

    fn assert_checkpoint_and_poll_matrix(now: Instant) {
        let elapsed_since = now
            .checked_sub(CLOSE_GRACE + Duration::from_millis(5))
            .unwrap();
        let elapsed_down = CloseDown {
            since: elapsed_since,
            wait_echo: true,
            extend_on_progress: true,
        };
        let expired = StreamDeadline::Monotonic {
            closes_at: now.checked_sub(Duration::from_secs(1)).unwrap(),
        };
        let clocks = Clocks {
            monotonic: now,
            wall_ms: Some(1_000),
        };
        assert_eq!(
            close_checkpoint(StreamDeadline::Unbounded, None, clocks),
            CloseCheckpoint::Continue
        );
        assert_eq!(
            close_checkpoint(StreamDeadline::Unbounded, Some(&elapsed_down), clocks),
            CloseCheckpoint::CloseGrace
        );
        assert_eq!(
            close_checkpoint(expired, Some(&elapsed_down), clocks),
            CloseCheckpoint::ExpirePrincipal
        );
        assert_eq!(
            close_checkpoint(
                StreamDeadline::WallClock { expires_at_ms: 999 },
                None,
                clocks
            ),
            CloseCheckpoint::ExpirePrincipal
        );

        let mut latched = CloseDown {
            since: now,
            wait_echo: true,
            extend_on_progress: true,
        };
        apply_drain_close_latch(&mut latched, now + Duration::from_millis(100));
        assert!(!latched.extend_on_progress);

        let (ce, he, push) = session_poll_interest(SessionPollState {
            client_read: ClientReadPoll::Eof,
            client_out_bytes: 64,
            close_sent: true,
            herdr_outbound_pending: true,
            ..SessionPollState::default()
        });
        assert_eq!((ce, he, push), (PollFlags::OUT, PollFlags::OUT, true));
        let (_, he_hw, _) = session_poll_interest(SessionPollState {
            client_out_bytes: OUTPUT_HIGH_WATER,
            ..SessionPollState::default()
        });
        assert_eq!(he_hw, PollFlags::empty());

        let guard = SessionGuard::enter();
        wait_drained(Duration::from_millis(5));
        drop(guard);
        wait_drained(Duration::from_secs(1));
    }

    #[test]
    fn observe_rejects_input_and_interactive_session_relays_input_resize_and_close() {
        let (sock, _dir, obs_frames, obs_mock) =
            spawn_mock_herdr(false, |conn, f| drain_wire_frames(conn, f, false));
        let mut herdr =
            UpstreamAttach::Local(HerdrAttachStream::open(&sock, "t1", 80, 24).unwrap());
        let mut dec = WsDecoder::new(masked_frame(
            OP_TEXT,
            true,
            br#"{"type":"input","data":"ls\n"}"#,
            [1, 2, 3, 4],
        ))
        .unwrap();
        let (
            mut out,
            mut close_sent,
            mut closing,
            mut echoed,
            mut pending_ack,
            mut stall,
            mut fail,
        ) = (WsOut::default(), false, None, false, 0u64, None, None);
        let mut ctx = ClientEventCtx {
            out: &mut out,
            herdr: &mut herdr,
            close_sent: &mut close_sent,
            closing: &mut closing,
            client_echoed_close: &mut echoed,
            pending_ack: &mut pending_ack,
            ack_stall_since: &mut stall,
            protocol_failure: &mut fail,
            mode: AttachMode::Observe,
        };
        assert!(!ctx.drain(&mut dec));
        assert!(close_sent);
        assert_eq!(&out.bytes[2..4], &CLOSE_POLICY.to_be_bytes());
        drop(herdr);
        obs_mock.join().unwrap();
        assert!(
            obs_frames
                .lock()
                .unwrap()
                .iter()
                .all(|(ch, k, _)| !(*ch == 7 && *k == WIRE_DATA))
        );

        assert_interactive_session_relay();
    }

    fn run_ws_pair_test(
        browser: impl FnOnce(&mut TcpStream) + Send + 'static,
        server: impl FnOnce(TcpStream),
    ) {
        let ws_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = ws_l.local_addr().unwrap();
        let browser_t = std::thread::spawn(move || {
            let mut b = TcpStream::connect(ws_addr).unwrap();
            b.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            browser(&mut b);
        });
        let (srv_ws, _) = ws_l.accept().unwrap();
        srv_ws.set_nonblocking(true).unwrap();
        server(srv_ws);
        browser_t.join().unwrap();
    }

    fn assert_interactive_session_relay() {
        let (sock, _dir, int_frames, int_mock) = spawn_mock_herdr(true, |conn, frames| {
            conn.write_all(&wire_frame(7, WIRE_DATA, b"prompt"))
                .unwrap();
            conn.flush().unwrap();
            let mut sent_close = false;
            drain_wire_frames_with(conn, frames, |conn, ch, kind| {
                if ch == 7 && kind == WIRE_CLOSE {
                    return true;
                }
                if !sent_close && ch == 7 && kind == WIRE_RESIZE {
                    sent_close = true;
                    conn.write_all(&wire_frame(7, WIRE_CLOSE, b"done")).unwrap();
                    conn.flush().unwrap();
                }
                false
            });
        });
        let mut herdr = UpstreamAttach::Local(
            HerdrAttachStream::open_with_mode(&sock, "t1", 80, 24, true).unwrap(),
        );
        run_ws_pair_test(
            |b| {
                let (_, ready) = read_ws_frame(b);
                assert!(
                    std::str::from_utf8(&ready)
                        .unwrap()
                        .contains("\"interactive\"")
                );
                assert_eq!(read_ws_frame(b), (OP_BINARY, b"prompt".to_vec()));
                for (op, pl, m) in [
                    (
                        OP_TEXT,
                        &br#"{"type":"input","data":"hi"}"#[..],
                        [1, 2, 3, 4],
                    ),
                    (
                        OP_TEXT,
                        br#"{"type":"resize","cols":100,"rows":30}"#,
                        [2, 3, 4, 5],
                    ),
                ] {
                    b.write_all(&masked_frame(op, true, pl, m)).unwrap();
                }
                assert_eq!(read_ws_frame(b).0, OP_CLOSE);
                b.write_all(&masked_frame(
                    OP_CLOSE,
                    true,
                    &1000u16.to_be_bytes(),
                    [3, 4, 5, 6],
                ))
                .unwrap();
            },
            |srv_ws| {
                run_session_with_mode(
                    srv_ws,
                    &mut herdr,
                    Vec::new(),
                    SessionSpec {
                        address: "t1",
                        deadline: StreamDeadline::Unbounded,
                        mode: AttachMode::Interactive,
                        cols: DEFAULT_COLS,
                        rows: DEFAULT_ROWS,
                    },
                );
                drop(herdr);
            },
        );
        int_mock.join().unwrap();
        let logged = int_frames.lock().unwrap();
        assert!(
            logged
                .iter()
                .any(|(ch, k, p)| *ch == 7 && *k == WIRE_DATA && p == b"hi")
        );
        assert!(
            logged
                .iter()
                .any(|(ch, k, p)| *ch == 7 && *k == WIRE_RESIZE && p == &[100, 0, 30, 0])
        );
    }

    fn spawn_ticket_auth_mock(
        lbl: Value,
    ) -> (
        std::path::PathBuf,
        UdsScratch,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let dir = short_uds_sock_dir("tkt");
        let sock = dir.join("t.sock");
        let l = UnixListener::bind(&sock).unwrap();
        l.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let h = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                let Ok((mut s, _)) = l.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let mut line = String::new();
                let mut br = std::io::BufReader::new(s.try_clone().unwrap());
                if br.read_line(&mut line).is_err() || line.is_empty() {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if req["method"].as_str() == Some("hello") {
                    if respond_mock_herdr_attach(&mut s, false) {
                        while matches!(s.read(&mut [0u8; 256]), Ok(n) if n > 0) {}
                    }
                } else {
                    let resp = json!({"jsonrpc":"2.0","id":req["id"],"result":{"address":"t1","labels":lbl,"state":"live"}});
                    let _ = s.write_all(format!("{resp}\n").as_bytes());
                }
            }
        });
        (sock, dir, stop, h)
    }

    fn run_ticket_auth_case(
        token: Option<&str>,
        auth_hdr: Option<String>,
        labels: Option<Value>,
        body: &[u8],
        known_port: bool,
    ) -> String {
        let mock_state = labels.map(spawn_ticket_auth_mock);
        let server = crate::serve::transport::BoundServer::bind("127.0.0.1:0").unwrap();
        let port = server.address().port();
        let shared = Shared {
            web: std::env::temp_dir(),
            token: token.map(str::to_owned),
            port: known_port.then_some(port),
            hosts: crate::serve::server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Shared::pools_from_owner(None),
            agent_socket: mock_state.as_ref().map(|m| m.0.clone()),
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            gateway_bridge: None,
            device_cache: Arc::new(crate::serve::device_auth::DeviceAuthCache::new()),
            agent_leases: Arc::new(crate::serve::agent_lease::AgentLeaseStore::default()),
            test_devices: None,
            cookie_domain: None,
            peers: server.peers(),
        };
        let mut raw = TcpStream::connect(("127.0.0.1", port)).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let auth_line = auth_hdr
            .map(|v| format!("Authorization: {v}\r\n"))
            .unwrap_or_default();
        let req_wire = format!(
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{auth_line}\r\n",
            body.len()
        );
        raw.write_all(req_wire.as_bytes()).unwrap();
        raw.write_all(body).unwrap();
        handle_ticket(server.recv().unwrap(), "", "t1", &shared).unwrap();
        let mut out = String::new();
        let _ = raw.read_to_string(&mut out);
        drop((shared, server));
        if let Some((_, _, stop, h)) = mock_state {
            stop.store(true, Ordering::Relaxed);
            let _ = h.join();
        }
        out
    }

    #[test]
    fn ticket_authorization_matrix_viewer_403_observe_only_409_operator_200() {
        let master = "ticket-interactive-master-secret-0123456789";
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let (viewer, _) = crate::serve::auth_token::mint_viewer_token(master, now_s, 3600).unwrap();

        let r403 = run_ticket_auth_case(
            Some(master),
            Some(format!("Bearer {viewer}")),
            None,
            br#"{"mode":"interactive"}"#,
            true,
        );
        assert!(
            r403.starts_with("HTTP/1.1 403") && r403.contains("read-only"),
            "{r403}"
        );
        let r403_uid = run_ticket_auth_case(None, None, None, br#"{"mode":"interactive"}"#, false);
        assert!(r403_uid.starts_with("HTTP/1.1 403"), "{r403_uid}");
        let r409 = run_ticket_auth_case(
            None,
            None,
            Some(json!({"spawn.control":"observe_only"})),
            br#"{"mode":"interactive"}"#,
            true,
        );
        assert!(
            r409.starts_with("HTTP/1.1 409") && r409.contains("observe_only"),
            "{r409}"
        );
        let r200 = run_ticket_auth_case(
            None,
            None,
            Some(json!({})),
            br#"{"mode":"interactive"}"#,
            true,
        );
        assert!(
            r200.starts_with("HTTP/1.1 200") && r200.contains("\"interactive\""),
            "{r200}"
        );
    }

    fn write_mock_admin_json(sock: &mut TcpStream, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).unwrap();
        sock.write_all(body).unwrap();
    }

    fn spawn_mock_bridge_server(listener: TcpListener) -> std::thread::JoinHandle<()> {
        use spawn_node_proto::terminal_bridge::{ADMIN_RELAY_SUBPROTOCOL, RemoteRawSnapshot};
        std::thread::spawn(move || {
            for idx in 0..3 {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                if idx < 2 {
                    let snap = RemoteRawSnapshot {
                        local: "ext1".into(),
                        origin: spawn_core::tui::TerminalOrigin::External {},
                        state: spawn_core::tui::TerminalLiveState::Live { pid: Some(77) },
                        cols: 80,
                        rows: 24,
                        title: None,
                        raw_vt: Some("secret\x1b[?9001l".into()),
                        raw_text: None,
                        how: None,
                        complete: true,
                        why: None,
                        osc_status: None,
                        agent: None,
                        agent_status: spawn_core::port::AgentStatus::Unknown,
                        agent_phase: None,
                        turn: 1,
                        t3_json: None,
                    };
                    write_mock_admin_json(&mut sock, &serde_json::to_vec(&snap).unwrap());
                } else {
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {ADMIN_RELAY_SUBPROTOCOL}\r\nX-Herdr-Resize-Notifications: 1\r\n\r\n"
                    );
                    sock.write_all(resp.as_bytes()).unwrap();
                    sock.write_all(&wire_frame(1, WIRE_RESIZE, &[80, 0, 24, 0]))
                        .unwrap();
                    sock.write_all(&wire_frame(1, WIRE_DATA, b"hello remote"))
                        .unwrap();
                    sock.write_all(&wire_frame(1, WIRE_CLOSE, b"done")).unwrap();
                    let _ = sock.shutdown(Shutdown::Write);
                }
            }
        })
    }

    #[test]
    fn gateway_bridge_scope_attach_relay_and_observed_events() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = spawn_mock_bridge_server(listener);
        let client = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config::SecretString::new("bridge-client-scope-token-0123456789"),
        })
        .unwrap();
        assert_eq!(
            client
                .snapshot("orb", "ext1", DiscoveryScope::SpawnManagedOnly)
                .unwrap_err()
                .0,
            403
        );
        assert_eq!(
            client
                .snapshot("orb", "ext1", DiscoveryScope::All)
                .unwrap()
                .address(),
            "orb/ext1"
        );

        let mut upstream = UpstreamAttach::Remote(
            client
                .open_attach(
                    "orb",
                    "t1",
                    DiscoveryScope::SpawnManagedOnly,
                    80,
                    24,
                    AttachMode::Observe,
                )
                .unwrap(),
        );
        run_ws_pair_test(
            |b| {
                let (_, ready) = read_ws_frame(b);
                assert!(std::str::from_utf8(&ready).unwrap().contains("\"orb/t1\""));
                assert_eq!(read_ws_frame(b), (OP_BINARY, b"hello remote".to_vec()));
                assert_eq!(read_ws_frame(b).0, OP_CLOSE);
                b.write_all(&masked_frame(
                    OP_CLOSE,
                    true,
                    &1000u16.to_be_bytes(),
                    [1, 2, 3, 4],
                ))
                .unwrap();
            },
            |srv_ws| {
                run_session_with_mode(
                    srv_ws,
                    &mut upstream,
                    Vec::new(),
                    SessionSpec {
                        address: "orb/t1",
                        deadline: StreamDeadline::Unbounded,
                        mode: AttachMode::Observe,
                        cols: DEFAULT_COLS,
                        rows: DEFAULT_ROWS,
                    },
                );
                drop(upstream);
            },
        );
        server.join().unwrap();

        let lines = format_observed_pane_lines(&[spawn_postgres::ObservedEventRow {
            id: 1,
            recorded_at_ms: 3_661_000,
            execution_id: Some("exec_1".into()),
            source_event_id: Some("k-1".into()),
            kind: json!({"name": "agent.observed", "detail": {"event_kind": "tool_started", "summary": "Bash: test", "observed_at_ms": 3_661_000}}),
        }]);
        assert_eq!(lines, vec!["[01:01:01] Bash: test"]);
        assert_eq!(
            pane_json_payload(true, Some("n252/t60"), &lines, true)["source"],
            "observed"
        );
    }

    #[test]
    fn viewer_visibility_allows_t3_pa_and_identified_agents_only() {
        use std::collections::BTreeMap;
        let managed = TerminalOrigin::SpawnManaged {
            owner_session: "s1".into(),
            terminal_name: "t1".into(),
            workspace: None,
        };
        let ext = TerminalOrigin::External {};
        let empty = BTreeMap::new();
        let t3 = BTreeMap::from([("spawn.source".into(), "t3_code".into())]);
        let pa = BTreeMap::from([("spawn.source".into(), "pa_wal".into())]);
        let other = BTreeMap::from([("spawn.source".into(), "bash".into())]);
        assert!(super::super::is_viewer_visible_agent(
            &managed, None, &empty
        ));
        assert!(super::super::is_viewer_visible_agent(&ext, None, &t3));
        assert!(super::super::is_viewer_visible_agent(&ext, None, &pa));
        assert!(super::super::is_viewer_visible_agent(
            &ext,
            Some("claude"),
            &empty
        ));
        assert!(!super::super::is_viewer_visible_agent(&ext, None, &empty));
        assert!(!super::super::is_viewer_visible_agent(
            &ext,
            Some("  "),
            &other
        ));

        let base = RemoteRawSnapshot {
            local: "ext1".into(),
            origin: TerminalOrigin::External {},
            state: TerminalLiveState::Live { pid: Some(1) },
            cols: 80,
            rows: 24,
            title: None,
            raw_vt: None,
            raw_text: None,
            how: None,
            complete: true,
            why: None,
            osc_status: None,
            agent: None,
            agent_status: spawn_core::port::AgentStatus::Unknown,
            agent_phase: None,
            turn: 0,
            t3_json: None,
        };
        assert!(!super::super::is_viewer_visible_raw_snapshot(&base));
        assert!(super::super::is_viewer_visible_raw_snapshot(
            &RemoteRawSnapshot {
                how: Some("t3_code".into()),
                ..base.clone()
            }
        ));
        assert!(super::super::is_viewer_visible_raw_snapshot(
            &RemoteRawSnapshot {
                how: Some("pa_wal".into()),
                ..base.clone()
            }
        ));
        assert!(super::super::is_viewer_visible_raw_snapshot(
            &RemoteRawSnapshot {
                t3_json: Some("{}".into()),
                ..base.clone()
            }
        ));
        assert!(super::super::is_viewer_visible_raw_snapshot(
            &RemoteRawSnapshot {
                agent: Some("codex".into()),
                ..base
            }
        ));
    }

    #[test]
    fn ws_decoder_handles_many_small_pong_frames_linearly() {
        let count = 20_000usize;
        let frame = masked_frame(OP_PONG, true, b"", [1, 2, 3, 4]);
        assert_eq!(frame.len(), 6);
        let mut wire = Vec::with_capacity(count * frame.len());
        for _ in 0..count {
            wire.extend_from_slice(&frame);
        }
        assert!(wire.len() <= MAX_CLIENT_BUF);
        let total = wire.len();
        let mut dec = WsDecoder::new(wire).unwrap();
        for i in 0..count {
            assert_eq!(dec.next_event().unwrap(), Some(WsEvent::Pong(Vec::new())));
            if i == 0 {
                assert_eq!(dec.head, frame.len());
                assert_eq!(dec.buf.len(), total);
            }
        }
        assert_eq!(dec.buffer_len(), 0);
        assert!(dec.buf.is_empty());
        assert_eq!(dec.head, 0);
    }

    #[test]
    fn attach_slots_exempt_loopback_proxy_peers() {
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let guards: Vec<_> = (0..=WS_PER_PEER)
            .map(|_| take_slot(Some(loopback)).unwrap())
            .collect();
        assert!(lock(&ATTACH_SLOTS.peers).is_empty());
        drop(guards);

        let peer_a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let peer_b = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
        let guards_a: Vec<_> = (0..WS_PER_PEER)
            .map(|_| take_slot(Some(peer_a)).unwrap())
            .collect();
        assert_eq!(take_slot(Some(peer_a)).err(), Some(AttachBusy::Peer));
        let guard_b = take_slot(Some(peer_b)).unwrap();
        drop((guards_a, guard_b));
    }

    fn test_remote_stream(mode: AttachMode) -> RemoteAttachStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        drop(client);
        RemoteAttachStream {
            stream,
            eof: false,
            inbound: Vec::new(),
            outbound: VecDeque::new(),
            close_queued: false,
            mode,
        }
    }

    #[test]
    fn resize_dims_clamp_to_client_bounds() {
        assert_eq!(clamp_resize_dims(65535, 65535), (500, 200));
        assert_eq!(clamp_resize_dims(0, 0), (2, 2));
    }

    #[test]
    fn local_attach_outbound_queue_overflow_returns_error() {
        let (sock, _dir, _frames, mock) =
            spawn_mock_herdr(true, |conn, frames| drain_wire_frames(conn, frames, false));
        let mut stream = HerdrAttachStream::open_with_mode(&sock, "t1", 80, 24, true).unwrap();
        let chunk = vec![b'x'; MAX_INPUT_DATA_BYTES];
        let mut queued = 0usize;
        let error = loop {
            match stream.queue_input(&chunk) {
                Ok(()) => {
                    queued += 1;
                    assert!(queued < 64);
                }
                Err(error) => break error,
            }
        };
        assert!(queued >= 15);
        assert!(error.message.contains("outbound queue exceeded"), "{error}");
        assert!(stream.outbound_pending());
        drop(stream);
        mock.join().unwrap();
    }

    #[test]
    fn remote_attach_overflow_reports_error_and_closes_session_cleanly() {
        let max = REMOTE_ATTACH_MAX_OUTBOUND;
        let mut remote = test_remote_stream(AttachMode::Interactive);
        assert!(remote.queue_input(&vec![b'a'; max - 9]).is_ok());
        assert!(remote.queue_credit(7).is_err());
        assert!(remote.queue_resize(80, 24).is_err());
        assert!(remote.queue_input(b"x").is_err());
        assert!(remote.queue_close().is_err());
        assert!(!remote.close_queued);
        assert_eq!(remote.outbound.len(), max);
        remote.outbound.clear();
        assert!(remote.queue_close().is_ok());
        assert!(remote.close_queued);
        assert_eq!(remote.outbound.len(), 9);
        assert_eq!(remote.outbound[4], WIRE_CLOSE);

        let mut full = test_remote_stream(AttachMode::Interactive);
        assert!(full.queue_input(&vec![b'z'; max - 9]).is_ok());
        let mut upstream = UpstreamAttach::Remote(full);
        let mut dec = WsDecoder::new(masked_frame(
            OP_TEXT,
            true,
            br#"{"type":"input","data":"hi"}"#,
            [1, 2, 3, 4],
        ))
        .unwrap();
        let (
            mut out,
            mut close_sent,
            mut closing,
            mut echoed,
            mut pending_ack,
            mut stall,
            mut fail,
        ) = (WsOut::default(), false, None, false, 0u64, None, None);
        let mut ctx = ClientEventCtx {
            out: &mut out,
            herdr: &mut upstream,
            close_sent: &mut close_sent,
            closing: &mut closing,
            client_echoed_close: &mut echoed,
            pending_ack: &mut pending_ack,
            ack_stall_since: &mut stall,
            protocol_failure: &mut fail,
            mode: AttachMode::Interactive,
        };
        assert!(ctx.drain(&mut dec));
        assert!(close_sent);
        assert_eq!(&out.bytes[2..4], &CLOSE_INTERNAL.to_be_bytes());
    }

    #[test]
    fn t3_snapshot_preserves_authoritative_status_over_chat_prose() {
        let raw = RemoteRawSnapshot {
            local: "proc-t3-1".into(),
            origin: TerminalOrigin::External {},
            state: TerminalLiveState::Live { pid: Some(42) },
            cols: 120,
            rows: 40,
            title: Some("T3 Code · Debug".into()),
            raw_vt: None,
            raw_text: Some("❯\nAPI error: 429\nallow once (y/n)\n".into()),
            how: Some("t3_code".into()),
            complete: true,
            why: None,
            osc_status: None,
            agent: Some("agy".into()),
            agent_status: spawn_core::port::AgentStatus::Working,
            agent_phase: None,
            turn: 0,
            t3_json: Some(r#"{"messages":[]}"#.into()),
        };
        let snap = GatewayBridgeClient::raw_snapshot_to_tui("n252", raw);
        assert_eq!(snap.agent_status(), spawn_core::port::AgentStatus::Working);
        assert!(!snap.blocker_visible());
    }

    #[test]
    fn raw_snapshot_to_tui_serializes_agent_phase_when_present_and_omits_when_none() {
        let make =
            |raw_vt: Option<&str>, phase: Option<spawn_core::tui::AgentPhase>| RemoteRawSnapshot {
                local: "t1".into(),
                origin: TerminalOrigin::External {},
                state: TerminalLiveState::Live { pid: Some(7) },
                cols: 80,
                rows: 24,
                title: Some("Claude".into()),
                raw_vt: raw_vt.map(str::to_string),
                raw_text: Some("ready\n".into()),
                how: None,
                complete: true,
                why: None,
                osc_status: None,
                agent: Some("claude".into()),
                agent_status: spawn_core::port::AgentStatus::Idle,
                agent_phase: phase,
                turn: 1,
                t3_json: None,
            };
        let styled_some = GatewayBridgeClient::raw_snapshot_to_tui(
            "n252",
            make(
                Some("ok"),
                Some(spawn_core::tui::AgentPhase::WaitingApproval),
            ),
        );
        let styled_json = serde_json::to_value(&styled_some).expect("serialize styled");
        assert_eq!(styled_json["agent_phase"], "waiting_approval");
        assert_eq!(
            styled_some.agent_phase(),
            Some(spawn_core::tui::AgentPhase::WaitingApproval)
        );

        let plain_some = GatewayBridgeClient::raw_snapshot_to_tui(
            "n252",
            make(None, Some(spawn_core::tui::AgentPhase::Working)),
        );
        let plain_json = serde_json::to_value(&plain_some).expect("serialize plain");
        assert_eq!(plain_json["agent_phase"], "working");

        let plain_none = GatewayBridgeClient::raw_snapshot_to_tui("n252", make(None, None));
        let none_json = serde_json::to_value(&plain_none).expect("serialize none");
        assert!(none_json.get("agent_phase").is_none());
        assert_eq!(plain_none.agent_phase(), None);

        let roundtrip: TuiSnapshot =
            serde_json::from_value(styled_json).expect("roundtrip with agent_phase");
        assert_eq!(
            roundtrip.agent_phase(),
            Some(spawn_core::tui::AgentPhase::WaitingApproval)
        );
    }
}

#[cfg(test)]
#[path = "attach_ticket_tests.rs"]
mod attach_ticket_tests;
