//! WebSocket observe attach for agent terminals (issue #452, PR 2A).
//!
//! This module is the **observe-only backend** of the web terminal work: it
//! bridges a browser WebSocket (RFC 6455, sync codec in this file) to one
//! passive `terminal.attach(observe: true)` stream on the herdr global socket
//! ([`HerdrAttachStream`]). There is no async runtime and no input path: the
//! browser may only send `{"type":"ack","bytes":n}` flow-control messages.
//!
//! Two routes share the session loop:
//!
//! * `POST /api/agents/<addr>/attach-ticket` — an authenticated, same-origin
//!   caller mints a short-lived (30 s), single-use, `ring`-random ticket. The
//!   ticket is presented on the WebSocket handshake as a
//!   `Sec-WebSocket-Protocol` entry (`spawn-attach-ticket-<token>`), so the
//!   long-lived upgrade never carries the bearer credential in a URL or
//!   header the browser cannot set. A ticket minted for a device principal
//!   stores that device token's hash and the redemption re-checks the device
//!   is still active (not revoked).
//! * `GET /api/agents/<addr>/attach` — the RFC 6455 upgrade. It redeems a
//!   ticket (preferred) or falls back to the usual bearer/cookie
//!   [`access`](super::access) authorization. Both paths enforce a strict
//!   single `Origin` naming `Host`, the agent visibility scope
//!   (`SpawnManagedOnly` for read-only viewers), and the principal's stream
//!   deadline.
//!
//! The ordered upgrade handoff is a two-phase acknowledged protocol with
//! [`super::transport::TransportAbort::begin_upgrade`]: the relay first moves
//! the connection into its `Upgrading` state (freezing client→bridge
//! forwarding, keeping bridge→client pumping with a fresh deadline check
//! before every write, and streaming-scanning the `101` for the expected
//! `Sec-WebSocket-Accept` plus the header terminator) and only then does the
//! handler call tiny_http's [`Request::upgrade`], which writes the `101`
//! through tiny_http's ordered writer (behind any earlier pipelined
//! response), flushes it, and returns the stream owning the request's reader
//! (including its 1 KiB header `BufReader`). Once the scanned header block
//! is fully flushed the relay grants an [`UpgradeOutcome::Granted`] lease
//! carrying the real client socket and the frozen client→bridge tail; the
//! handler drains the upgraded stream to EOF (ordered behind the relay's
//! shutdown of its bridge write side), appends the lease tail, and enters
//! the session loop on the live client socket.
//!
//! Admission (route validation, Origin/auth, address/visibility, the herdr
//! open and the capacity slot) runs on a bounded `serve-request` worker; only
//! the long-lived session runs on a dedicated `serve-attach` thread. A
//! process-wide [`SessionRegistry`] counts live session threads and the serve
//! shutdown path waits up to [`SHUTDOWN_DRAIN_WAIT`] for them to reach their
//! 1012 boundary close, so process exit is actually gated.
//!
//! Capacity is bounded independently of the ordinary stream slots because the
//! brief counts loopback peers too: at most [`WS_SLOTS`] sessions process-wide
//! and [`WS_PER_PEER`] per client IP. SIGTERM sets [`drain_all`]; every
//! session truncates its outbound queue to the current frame boundary, sends
//! WebSocket close `1012` there, and queues herdr `CLOSE`.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{self, Read as _, Write as _};
use std::net::IpAddr;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::sockopt;
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use tiny_http::{Header, Method, Request, Response};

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
use super::transport::{UpgradeOutcome, UpgradeRefused};
use super::{
    Shared, err, give_back_reader, json_response, not_allowed, now_ms, open_store,
    request_connection_upgrade, request_has_lazy_body, respond_terminal_json, respond_terminal_raw,
    session_id,
};

/// The only WebSocket subprotocol this server selects. The ticket rides as a
/// second, unselected protocol entry.
pub(super) const WS_SUBPROTOCOL: &str = "spawn-terminal.v1";

/// R8 P2-2: canonical parameterized route templates used for #444
/// server-error attribution. The serve boundary refines the thread-local
/// route to the CONCRETE terminal path (`/api/agents/term-alpha/attach`);
/// the attach handlers replace it with these templates at entry so 5xx
/// records aggregate per route shape instead of per terminal address.
pub(super) const ATTACH_TICKET_ROUTE: &str = "/api/agents/:address/attach-ticket";
pub(super) const ATTACH_STREAM_ROUTE: &str = "/api/agents/:address/attach";

/// Prefix of the per-connection ticket carried as a subprotocol entry.
const TICKET_PROTOCOL_PREFIX: &str = "spawn-attach-ticket-";

/// A minted ticket may be redeemed only within this window.
const TICKET_TTL: Duration = Duration::from_secs(30);

/// Maximum live tickets in the bounded map (oldest evicted past this).
const TICKET_MAP_CAP: usize = 256;

/// Maximum concurrent observe WebSocket sessions process-wide.
const WS_SLOTS: usize = 16;

/// Maximum concurrent observe sessions from one client IP (loopback counted).
const WS_PER_PEER: usize = 4;

/// Reads from the client socket per poll wake.
const CLIENT_READ_CHUNK: usize = 16 * 1024;

/// Maximum size of one inbound WebSocket frame payload. The interactive
/// `input` JSON envelope wraps up to [`MAX_INPUT_DATA_BYTES`] of UTF-8 data
/// plus a small JSON envelope, so the frame/message caps leave a margin; the
/// parsed `data` field itself is strictly bounded by the control parser.
const MAX_INBOUND_FRAME: usize = 64 * 1024 + 512;

/// Maximum reassembled inbound WebSocket message (ack frames are tiny; the
/// largest legal message is a max-size interactive `input` envelope).
const MAX_INBOUND_MESSAGE: usize = 64 * 1024 + 512;

/// Maximum UTF-8 byte length of one interactive browser `{"type":"input",
/// "data":"..."}` payload (matches the gateway's 64 KiB upstream WIRE_DATA cap).
const MAX_INPUT_DATA_BYTES: usize = 64 * 1024;

/// Interactive resize grid bounds enforced on browser `resize` frames.
const MIN_RESIZE_COLS: u16 = 2;
const MAX_RESIZE_COLS: u16 = 500;
const MIN_RESIZE_ROWS: u16 = 2;
const MAX_RESIZE_ROWS: u16 = 200;

/// Outbound terminal bytes are framed in chunks of this size.
const OUT_FRAME_CHUNK: usize = 16 * 1024;

/// Stop pulling more herdr frames while our unsent WS queue exceeds this.
const OUTPUT_HIGH_WATER: usize = 4 * 1024 * 1024;

/// Poll tick: also the drain/deadline responsiveness bound.
const TICK_MILLIS: u64 = 200;

/// How long a closing session waits for the browser's close echo before giving up.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Maximum bytes drained from a ticket POST body (the route takes no body).
const TICKET_BODY_LIMIT: usize = 4096;

/// Bound the ticket reader is held to while draining a body whose declared
/// length is within [`TICKET_BODY_LIMIT`]: a slow or trickling body must not
/// pin a bounded worker indefinitely. The real read cap is the 4097-byte
/// `take` in [`read_ticket_body_from`]; this deadline is bound on the
/// connection's transport abort as the work order prescribes.
const TICKET_BODY_READ_DEADLINE: Duration = Duration::from_secs(5);

/// Short deadline bound before refusing a ticket whose declared body length
/// already exceeds [`TICKET_BODY_LIMIT`]. Also used by the shared routed
/// early-refusal path in `serve.rs` (R5 P1-5).
pub(super) const TICKET_BODY_REFUSE_DEADLINE: Duration = Duration::from_millis(500);

/// Hard cap on the inbound decoder buffer. Reads are paused at the cap and a
/// push that would exceed it is a 1009 close: a peer that trickles an
/// unbounded frame must not grow the session memory without bound.
const MAX_CLIENT_BUF: usize = 128 * 1024;

/// R16-1 (Codex High CR R14 sole P2): total bytes discarded from a client
/// socket whose WebSocket decode direction was fatally aborted, while the
/// session drains the kernel receive queue before the orderly FIN close.
/// Without this drain, dropping the socket with unread bytes queued makes
/// Linux `tcp_close()` emit RST, which can wipe the just-flushed
/// `Close(1002)` / preserved `Data` + `Close(1000)` tail still in the peer's
/// receive buffer. The cap bounds memory/time for a peer that keeps flooding
/// garbage after the abort; the `CLOSE_GRACE` poll deadline bounds wall time.
const MAX_ABORT_DRAIN_BYTES: usize = 1024 * 1024;

/// Verdict of one bounded post-abort client drain read (R16-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortDrain {
    /// The client sent TCP FIN (`read == 0`) or the socket reported a fatal
    /// read error: the receive queue is at EOF and the socket can close
    /// orderly.
    Eof,
    /// No bytes are ready right now (`WouldBlock`/`Interrupted`) or the call's
    /// scratch slice was exhausted with more bytes possibly queued: the loop
    /// should `poll()` for `PollFlags::IN` and call again.
    Pending,
    /// The cumulative [`MAX_ABORT_DRAIN_BYTES`] discard cap was reached.
    Capped,
}

/// Discard up to `scratch.len()` bytes from an aborted client socket directly
/// into `scratch` — the bytes are NEVER fed to the WebSocket decoder (the
/// protocol direction is dead). At most [`MAX_ABORT_DRAIN_BYTES`] are
/// discarded cumulatively via `total_drained`. The session socket is
/// non-blocking (set at the transport admit), so a ready-less read returns
/// `WouldBlock` instead of stalling the loop.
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
                // A full requested slice means more bytes may be queued; a
                // short read with no EOF is also "more later" on a
                // non-blocking socket. The caller re-polls and re-drains.
                AbortDrain::Pending
            }
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => AbortDrain::Pending,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => AbortDrain::Pending,
        // A reset/timeout/other fatal socket error ends the drain: closing
        // the socket is the only remaining action and the session exit path
        // still flushes its terminal frame first.
        Err(_) => AbortDrain::Eof,
    }
}

/// R14 M4: the exact length to request from one `client.read` inside a
/// cap-aware read turn. Three independent limits apply:
///
/// * `decoder_remaining` — decoder buffer capacity left under
///   [`MAX_CLIENT_BUF`] (`MAX_CLIENT_BUF - decoder.buffer_len()`); reaching
///   zero is the distinct 1009 `CLOSE_TOO_BIG` protocol path;
/// * `turn_remaining` — per-turn byte budget left
///   (`MAX_CLIENT_BUF - bytes_read_this_turn`); reaching zero is a CLEAN
///   budget yield (`break 'read_turn`) so the outer deadline / draining latch /
///   flush / herdr poll get a turn, NOT a protocol error;
/// * `chunk_len` — the fixed [`CLIENT_READ_CHUNK`] scratch size.
///
/// Before R14 only the first and third limits were applied, so when a turn
/// had already read `MAX_CLIENT_BUF - 1` bytes with the decoder drained, the
/// next read could still request a full 16 KiB chunk and overshoot the
/// per-turn budget by up to `CLIENT_READ_CHUNK - 1`. The returned length is
/// always `<= turn_remaining`, so even a full-chunk short-read harness can
/// never accumulate past [`MAX_CLIENT_BUF`] in one turn.
fn turn_read_len(decoder_remaining: usize, bytes_read_this_turn: usize, chunk_len: usize) -> usize {
    let turn_remaining = MAX_CLIENT_BUF.saturating_sub(bytes_read_this_turn);
    decoder_remaining.min(turn_remaining).min(chunk_len)
}

/// Hard cap on queued outbound WebSocket bytes for one session, enforced on
/// EVERY enqueue (data chunks, pong, close). An enqueue past it cleanly closes
/// the session (1009) instead of stalling forever behind a dead client.
const MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;

/// Compact [`WsOut`] once at least this many bytes have been flushed from the
/// front of the queue (or the queue is at its hard cap): drop the sent prefix
/// and shift the frame-end offsets so a long-lived session does not retain the
/// byte history of every frame it ever sent.
const WS_COMPACT_AFTER_SENT: usize = 64 * 1024;

/// No valid ack while credit is outstanding, or zero flush write progress
/// while outbound bytes are queued, for this long → 1011 policy close.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Server-side WebSocket Ping cadence when the stream is idle so proxies
/// (e.g. Cloudflare ~100 s idle timeout) and NATs keep the session alive.
const WS_PING_INTERVAL: Duration = Duration::from_secs(25);

/// Maximum post-handshake bytes drained from the tiny_http upgraded stream
/// before the relay lease tail is appended. More means a desync/abuse and
/// the session is reset.
const MAX_PIPELINED_UPGRADE: u64 = 128 * 1024;

/// Wait for the relay's final upgrade outcome after `Request::upgrade` has
/// written the 101 (the relay itself bounds the ordered handoff to 10 s).
const UPGRADE_LEASE_WAIT: Duration = Duration::from_secs(5);

/// Main-thread shutdown wait for spawned attach session threads to finish
/// their 1012 boundary close and exit.
pub(super) const SHUTDOWN_DRAIN_WAIT: Duration = Duration::from_secs(3);

/// Claimed terminal size sent in the attach handshake when the core has not
/// yet supplied a real size (the core normally pushes the real size first).
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;

/// RFC 6455 WebSocket accept GUID.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// WebSocket close codes.
const CLOSE_NORMAL: u16 = 1000;
const CLOSE_PROTOCOL: u16 = 1002;
const CLOSE_BAD_UTF8: u16 = 1007;
const CLOSE_POLICY: u16 = 1008;
const CLOSE_TOO_BIG: u16 = 1009;
const CLOSE_INTERNAL: u16 = 1011;
const CLOSE_DRAIN: u16 = 1012;
const CLOSE_TRY_AGAIN: u16 = 1013;
const CLOSE_BAD_GATEWAY: u16 = 1014;

// WebSocket opcodes.
const OP_CONTINUATION: u8 = 0;
const OP_TEXT: u8 = 1;
const OP_BINARY: u8 = 2;
const OP_CLOSE: u8 = 8;
const OP_PING: u8 = 9;
const OP_PONG: u8 = 10;

/// Which attach route a parsed path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachRoute {
    /// `POST .../attach-ticket`: mint a redemption ticket.
    Ticket,
    /// `GET .../attach`: open the upgraded observe session.
    Stream,
}

/// Parse `/api/agents/<addr>/attach[-ticket]`, returning the route and the
/// still-percent-encoded address segment. A literal `/` in the segment is
/// rejected so a federated address must stay percent-encoded (`%2F`).
fn parse_attach_path(path: &str) -> Option<(AttachRoute, &str)> {
    let rest = path.strip_prefix("/api/agents/")?;
    if let Some(addr) = rest.strip_suffix("/attach-ticket")
        && !addr.is_empty()
        && !addr.contains('/')
    {
        return Some((AttachRoute::Ticket, addr));
    }
    if let Some(addr) = rest.strip_suffix("/attach")
        && !addr.is_empty()
        && !addr.contains('/')
    {
        return Some((AttachRoute::Stream, addr));
    }
    None
}

/// Whether a canonicalized path (query already split) is an attach route.
/// The receive loop no longer special-cases attach: both routes go through
/// the bounded worker queue and reach [`handle_route`] via
/// [`super::handle_api_request`].
pub(super) fn is_attach_path(path: &str) -> bool {
    parse_attach_path(path).is_some()
}

/// One admitted observe session's capacity guard. Dropping it returns the
/// slot to the global tables.
pub(super) struct AttachSlot {
    peer: Option<IpAddr>,
}

/// Process-wide and per-peer capacity counters for attach sessions.
struct AttachSlots {
    taken: AtomicUsize,
    peers: Mutex<HashMap<IpAddr, usize>>,
}

static ATTACH_SLOTS: LazyLock<AttachSlots> = LazyLock::new(|| AttachSlots {
    taken: AtomicUsize::new(0),
    peers: Mutex::new(HashMap::new()),
});

/// Why an attach session was refused capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachBusy {
    /// The process-wide [`WS_SLOTS`] cap is reached.
    All,
    /// The per-IP [`WS_PER_PEER`] cap is reached.
    Peer,
}

impl AttachSlots {
    fn take(&self, peer: Option<IpAddr>) -> Result<AttachSlot, AttachBusy> {
        if let Some(ip) = peer {
            // The peer check and increment are one critical section so two
            // connections from one IP cannot both pass the last slot.
            let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
            if *peers.get(&ip).unwrap_or(&0) >= WS_PER_PEER {
                return Err(AttachBusy::Peer);
            }
            if self
                .taken
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < WS_SLOTS).then_some(n + 1)
                })
                .is_err()
            {
                return Err(AttachBusy::All);
            }
            *peers.entry(ip).or_insert(0) += 1;
            Ok(AttachSlot { peer: Some(ip) })
        } else {
            self.taken
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < WS_SLOTS).then_some(n + 1)
                })
                .map_err(|_| AttachBusy::All)?;
            Ok(AttachSlot { peer: None })
        }
    }

    fn release(&self, peer: Option<IpAddr>) {
        self.taken.fetch_sub(1, Ordering::AcqRel);
        if let Some(ip) = peer {
            let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(count) = peers.get_mut(&ip) {
                *count -= 1;
                if *count == 0 {
                    peers.remove(&ip);
                }
            }
        }
    }
}

impl Drop for AttachSlot {
    fn drop(&mut self) {
        ATTACH_SLOTS.release(self.peer);
    }
}

/// Take one attach slot for `peer` (the real client IP, loopback included).
pub(super) fn take_slot(peer: Option<IpAddr>) -> Result<AttachSlot, AttachBusy> {
    ATTACH_SLOTS.take(peer)
}

/// Process-wide SIGTERM/SIGINT drain latch: once set, every session closes
/// with 1012 and detaches its herdr channel.
static DRAINING: AtomicBool = AtomicBool::new(false);

/// Ask all observe sessions to drain (called from the signal closure).
pub(super) fn drain_all() {
    DRAINING.store(true, Ordering::Release);
}

/// R14 M2: visible to the `serve` shed loop so a SIGTERM/drain latch while a
/// full unconfirmed shed queue is parked makes `BusyRefusals::shed` exit into
/// `ShedReaper::close_by` instead of waiting for a slot.
pub(super) fn draining() -> bool {
    DRAINING.load(Ordering::Acquire)
}

/// Process-wide count of live `serve-attach` session threads, with a
/// condvar the shutdown path waits on so process exit is gated on the
/// 1012 boundary closes landing (the signal closure runs on a detached
/// signal thread and cannot join them).
struct SessionRegistry {
    active: Mutex<usize>,
    changed: Condvar,
}

static SESSIONS: LazyLock<SessionRegistry> = LazyLock::new(|| SessionRegistry {
    active: Mutex::new(0),
    changed: Condvar::new(),
});

/// RAII marker for one spawned attach session thread: increments on entry,
/// decrements and notifies on drop.
struct SessionGuard;

impl SessionGuard {
    fn enter() -> Self {
        let mut active = SESSIONS
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *active = active.saturating_add(1);
        SESSIONS.changed.notify_all();
        Self
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut active = SESSIONS
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *active = active.saturating_sub(1);
        SESSIONS.changed.notify_all();
    }
}

/// Everything one `serve-attach` session owns for its lifetime, bundled so
/// the drop order is explicit and identical on normal return, every early
/// `return`, and panic unwind. Rust drops struct fields in declaration
/// order: the herdr attach stream is torn down FIRST (its `Drop` finishes
/// the blocking outbound tail and queues the wire CLOSE at a clean frame
/// boundary), the capacity [`AttachSlot`] is released SECOND, and the
/// process session-registry [`SessionGuard`] is released LAST — so
/// [`wait_drained`] only counts a session gone after the herdr CLOSE has
/// been emitted (R3 P1-6).
struct ActiveSession {
    herdr: UpstreamAttach,
    _slot: AttachSlot,
    _guard: SessionGuard,
}

/// Wait up to `timeout` for every spawned attach session thread to finish.
/// Called on the main serve receive thread during shutdown, immediately
/// after the worker queue is closed.
pub(super) fn wait_drained(timeout: Duration) {
    let active = SESSIONS
        .active
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let _ = SESSIONS
        .changed
        .wait_timeout_while(active, timeout, |count| *count > 0)
        .unwrap_or_else(PoisonError::into_inner);
}

/// Attach interaction mode, recorded in tickets so a mode cannot be silently
/// accepted by a ticket minted for another mode.
///
/// The wire vocabulary (`"observe"` | `"interactive"`) is shared with
/// `spawn-node-proto::terminal_bridge::BridgeAttachMode` and the gateway
/// loopback `mode` query; this closed ADT keeps every session match exhaustive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::serve) enum AttachMode {
    /// Passive `terminal.attach(observe: true)`: the browser may only send
    /// `ack` flow-control frames; `input`/`resize` close the WS with 1008.
    Observe,
    /// Bidirectional native interaction (`terminal.attach(observe: false)`):
    /// browser `input` (raw UTF-8 stdin) and `resize` frames are forwarded to
    /// the local herdr core or the remote gateway relay, ttyd-style.
    Interactive,
}

impl AttachMode {
    /// The exact JSON/query wire string for this mode.
    const fn wire(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::Interactive => "interactive",
        }
    }

    /// Parses the strict wire vocabulary.
    fn parse_wire(value: &str) -> Option<Self> {
        match value {
            "observe" => Some(Self::Observe),
            "interactive" => Some(Self::Interactive),
            _ => None,
        }
    }

    /// Whether this mode permits browser→terminal input/resize frames.
    const fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }
}

/// Strict body of `POST /api/agents/<addr>/attach-ticket`. The body is
/// optional: an empty body (or no body at all) mints an observe ticket, which
/// keeps every existing client and test working unchanged.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachTicketRequestBody {
    /// Optional requested mode; missing/null/empty means observe.
    #[serde(default)]
    mode: Option<String>,
}

/// Parse the optional ticket POST body into an [`AttachMode`].
///
/// An empty body or `{}` / `{"mode":"observe"}` yields [`AttachMode::Observe`];
/// `{"mode":"interactive"}` yields [`AttachMode::Interactive`]. A malformed
/// JSON body, a non-object body, or an unknown mode string is a 400.
fn parse_ticket_mode_body(body: &[u8]) -> Result<AttachMode, &'static str> {
    if body.is_empty() {
        return Ok(AttachMode::Observe);
    }
    // Require a JSON OBJECT before the strict envelope parse: serde's derived
    // struct visitor also accepts a sequence (tuple form), which would turn
    // `[]` into the default mode. The wire contract is an optional object.
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| "ticket body must be a JSON object with an optional \"mode\" string")?;
    if !value.is_object() {
        return Err("ticket body must be a JSON object");
    }
    let parsed: AttachTicketRequestBody = serde_json::from_value(value)
        .map_err(|_| "ticket body must be a JSON object with an optional \"mode\" string")?;
    match parsed.mode.as_deref() {
        None | Some("") => Ok(AttachMode::Observe),
        Some(raw) => {
            AttachMode::parse_wire(raw).ok_or("ticket mode must be \"observe\" or \"interactive\"")
        }
    }
}

/// Parse the initial grid hint from the attach WS query (`cols`/`rows`),
/// defaulting to 80x24 and clamping to the same generous bounds as the
/// gateway loopback parser. The browser computes the real full-viewport grid
/// and sends live `resize` frames (bounded 2..=500 / 2..=200) afterwards.
fn parse_attach_stream_dims(query: &str) -> (u16, u16) {
    let mut cols = DEFAULT_COLS;
    let mut rows = DEFAULT_ROWS;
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

/// One validated browser→server JSON control message on the
/// `spawn-terminal.v1` WebSocket.
#[derive(Debug, PartialEq, Eq)]
enum ClientControl {
    /// Flow-control acknowledgement of `bytes` consumed VT output.
    Ack(u64),
    /// Raw stdin text (validated UTF-8, non-empty, ≤ [`MAX_INPUT_DATA_BYTES`]).
    Input(String),
    /// Grid resize to `cols`/`rows` within the enforced bounds.
    Resize { cols: u16, rows: u16 },
}

/// Strictly parse one browser text frame and apply the session mode policy.
///
/// In [`AttachMode::Observe`] only `{"type":"ack","bytes":n}` is accepted;
/// well-formed `input`/`resize` shapes are rejected with a policy error so the
/// session closes 1008 (the contract: observe mode never forwards them). In
/// [`AttachMode::Interactive`] ack/input/resize are all accepted with their
/// bounds. Any malformed/unknown shape is likewise a 1008 policy violation,
/// preserving the historical strict-ack behavior.
fn parse_client_control(bytes: &[u8], mode: AttachMode) -> Result<ClientControl, &'static str> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| "control frame must be valid JSON")?;
    let object = value
        .as_object()
        .ok_or("control frame must be a JSON object")?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or("control frame missing string \"type\"")?;
    match kind {
        "ack" => {
            if object.len() != 2 {
                return Err("ack frame must contain exactly type and bytes");
            }
            let ack = object
                .get("bytes")
                .and_then(Value::as_u64)
                .ok_or("ack \"bytes\" must be a non-negative integer")?;
            Ok(ClientControl::Ack(ack))
        }
        "input" => {
            if !mode.is_interactive() {
                return Err("input frames are only accepted on an interactive ticket");
            }
            if object.len() != 2 {
                return Err("input frame must contain exactly type and data");
            }
            let data = object
                .get("data")
                .and_then(Value::as_str)
                .ok_or("input \"data\" must be a JSON string")?;
            if data.is_empty() {
                return Err("input \"data\" must be non-empty");
            }
            if data.len() > MAX_INPUT_DATA_BYTES {
                return Err("input \"data\" exceeds the 64 KiB UTF-8 limit");
            }
            Ok(ClientControl::Input(data.to_owned()))
        }
        "resize" => {
            if !mode.is_interactive() {
                return Err("resize frames are only accepted on an interactive ticket");
            }
            if object.len() != 3 {
                return Err("resize frame must contain exactly type, cols and rows");
            }
            let cols = object
                .get("cols")
                .and_then(Value::as_u64)
                .ok_or("resize \"cols\" must be an integer")?;
            let rows = object
                .get("rows")
                .and_then(Value::as_u64)
                .ok_or("resize \"rows\" must be an integer")?;
            if !(u64::from(MIN_RESIZE_COLS)..=u64::from(MAX_RESIZE_COLS)).contains(&cols)
                || !(u64::from(MIN_RESIZE_ROWS)..=u64::from(MAX_RESIZE_ROWS)).contains(&rows)
            {
                return Err("resize bounds are cols 2..=500 and rows 2..=200");
            }
            // The range check above guarantees these fit u16; try_from keeps
            // the truncation explicit for clippy and future bounds edits.
            let cols = u16::try_from(cols).map_err(|_| "resize cols out of u16 range")?;
            let rows = u16::try_from(rows).map_err(|_| "resize rows out of u16 range")?;
            Ok(ClientControl::Resize { cols, rows })
        }
        _ => Err("unknown control frame type"),
    }
}

/// A minted, single-use attach capability.
#[derive(Debug, Clone)]
struct Ticket {
    /// Canonical `scheme://host:port` Origin the POST was checked against.
    origin: String,
    /// Canonical decoded terminal address.
    address: String,
    mode: AttachMode,
    /// Visibility scope derived from the minting principal.
    visibility: DiscoveryScope,
    /// Principal-derived session deadline (enforced at the WS loop).
    deadline: StreamDeadline,
    /// For device principals, the sha256 of the raw device token, re-checked
    /// at redemption so revocation takes effect within the ticket TTL.
    device_hash: Option<String>,
    expires: Instant,
}

/// Bounded ticket store.
struct TicketMap {
    by_token: HashMap<String, Ticket>,
}

static TICKETS: LazyLock<Mutex<TicketMap>> = LazyLock::new(|| {
    Mutex::new(TicketMap {
        by_token: HashMap::new(),
    })
});

impl TicketMap {
    fn insert(&mut self, token: String, ticket: Ticket, now: Instant) {
        self.by_token.retain(|_, existing| existing.expires > now);
        if self.by_token.len() >= TICKET_MAP_CAP {
            // Evict the soonest-expiring ticket (deterministic under ties via
            // the token key, which `min_by_key` does not need).
            if let Some(oldest) = self
                .by_token
                .iter()
                .min_by_key(|(_, ticket)| ticket.expires)
                .map(|(token, _)| token.clone())
            {
                self.by_token.remove(&oldest);
            }
        }
        self.by_token.insert(token, ticket);
    }

    /// Clone the ticket without consuming it; an expired ticket is absent.
    /// Used for the full pre-redemption validation (Origin/address/mode/
    /// device revocation); [`TicketMap::redeem`] then performs the race-safe
    /// single-use removal.
    fn peek(&self, token: &str, now: Instant) -> Option<Ticket> {
        self.by_token
            .get(token)
            .filter(|ticket| ticket.expires > now)
            .cloned()
    }

    /// Remove and return the ticket; a removed ticket is never redeemable
    /// again, and an expired one is treated as absent.
    fn redeem(&mut self, token: &str, now: Instant) -> Option<Ticket> {
        let ticket = self.by_token.remove(token)?;
        (ticket.expires > now).then_some(ticket)
    }
}

/// Mint a 32-byte `ring`-random token as unpadded URL-safe base64 (43 chars).
/// The token is a capability; it is never logged.
fn mint_ticket_token() -> String {
    let mut bytes = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("ring SystemRandom fills a fixed 32-byte buffer");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Tokens minted by [`mint_ticket_token`] are exactly 43 URL-safe chars.
fn valid_ticket_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Collect every value of a request header (tiny_http exposes repeated
/// headers as separate entries).
fn header_values<'a>(request: &'a Request, name: &'static str) -> Vec<&'a str> {
    request
        .headers()
        .iter()
        .filter(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
        .collect()
}

/// Trim only RFC 7230 optional whitespace (spaces and horizontal tabs) from
/// both ends of a header token. Unlike [`str::trim`] this does not strip
/// CR/LF or other Unicode whitespace, so a malformed value carrying a
/// trailing control byte fails an exact token comparison instead of being
/// silently normalized.
///
/// Parity note (R4 P2-3): tiny_http 0.12 itself trims header values before
/// they reach this code — `Header::from_str` runs `value.trim()`
/// (`src/common.rs`, the `FromStr for Header` path) and the request parser
/// trims each raw header line with `line.as_str().trim()`
/// (`src/client.rs`) — so by the time `request.headers()` yields a value,
/// leading/trailing Unicode whitespace (including CR/LF) is already gone.
/// That pre-trim is broader than strict RFC 7230 OWS (which is only SP /
/// HTAB) on the *whole* header line and on the header value; within a
/// comma-separated token list (e.g. `Connection: keep-alive, upgrade`),
/// however, the whitespace around each comma token is NOT removed by
/// tiny_http's whole-value trim, so this function keeps the strict
/// `' '`/`'\t'` token trim and deliberately does not use `str::trim`: a
/// token carrying another Unicode whitespace or a control byte must not
/// compare equal to `upgrade`.
fn trim_ows(value: &str) -> &str {
    value.trim_matches(|c: char| c == ' ' || c == '\t')
}

/// The `Connection: upgrade` rule for the WebSocket handshake, mirroring
/// tiny_http 0.12's `headers.iter().find(|h| h.field.equiv("Connection"))`:
/// only the FIRST `Connection` header value is inspected. Within that one
/// value the comma-separated tokens are OWS-trimmed and compared
/// case-insensitively against `upgrade` (so `keep-alive, upgrade` passes,
/// while a second `Connection: upgrade` header after a first
/// `keep-alive` does not).
fn first_connection_is_upgrade(values: &[&str]) -> bool {
    let Some(first) = values.first() else {
        return false;
    };
    first
        .split(',')
        .any(|token| trim_ows(token).eq_ignore_ascii_case("upgrade"))
}

/// Parse an authority (`host[:port]`, or `[ipv6][:port]`) into a lowercase
/// host and an optional explicit port.
fn parse_authority(authority: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after_bracket) = rest.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        let port = match after_bracket {
            "" => None,
            tail => Some(tail.strip_prefix(':')?.parse::<u16>().ok()?),
        };
        // Keep the RFC 6454 bracket form on output: the canonical key must
        // stay an unambiguous authority (`[::1]:8080`, never `::1:8080`).
        let host = host.to_ascii_lowercase();
        return Some((format!("[{host}]"), port));
    }
    // A bare authority with more than one colon is an unbraced IPv6 literal.
    if authority.matches(':').count() > 1 {
        return None;
    }
    match authority.split_once(':') {
        Some((host, port)) => {
            if host.is_empty() || port.is_empty() {
                return None;
            }
            Some((host.to_ascii_lowercase(), Some(port.parse::<u16>().ok()?)))
        }
        None => Some((authority.to_ascii_lowercase(), None)),
    }
}

/// Canonicalize an `Origin` header value to `scheme://host:effective-port`,
/// applying the same default-port and scheme rules as
/// [`device_auth::origin_names_host`]. Returns `None` for opaque (`null`),
/// malformed, or path-bearing origins.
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
    // An Origin is scheme + authority only: no path, query, fragment or
    // userinfo.
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
    {
        return None;
    }
    let (host, explicit_port) = parse_authority(authority)?;
    let port = explicit_port.unwrap_or(default_port);
    if port == 0 {
        return None;
    }
    Some(format!("{scheme}://{host}:{port}"))
}

/// Strict same-origin key for an attach request: exactly one non-`null`
/// `Origin` and exactly one non-empty `Host` that names the Origin under the
/// shared parity rule, canonicalized for ticket comparison. Duplicate Host
/// headers are rejected (the first/last ambiguity must not be resolved by
/// guessing).
fn strict_origin_key(request: &Request) -> Option<String> {
    let origins = header_values(request, "Origin");
    if origins.len() != 1 {
        return None;
    }
    let raw_origin = origins[0];
    if raw_origin.trim().is_empty() || raw_origin.trim() == "null" {
        return None;
    }
    let hosts = header_values(request, "Host");
    if hosts.len() != 1 || hosts[0].trim().is_empty() {
        return None;
    }
    let host = hosts[0];
    let https_request = device_auth::is_https_request(request);
    if !device_auth::origin_names_host(Some(host), Some(raw_origin), https_request) {
        return None;
    }
    canonical_origin_key(raw_origin, https_request)
}

/// Compute the RFC 6455 `Sec-WebSocket-Accept` value.
fn websocket_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.trim().as_bytes());
    hasher.update(WS_GUID.as_bytes());
    STANDARD.encode(hasher.finalize())
}

/// RFC 7230 token character set: `!#$%&'*+-.^_`|~` plus digits/letters.
fn is_token_char(byte: u8) -> bool {
    matches!(
        byte,
        b'a'..=b'z'
            | b'A'..=b'Z'
            | b'0'..=b'9'
            | b'!'
            | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
    )
}

/// Strictly validate every comma token across the given
/// `Sec-WebSocket-Protocol` header values (repeated headers included).
/// OWS around commas is trimmed; an empty entry (e.g. `a,`) or a token
/// containing whitespace/separators/malformed bytes is rejected with a 400
/// instead of being silently filtered.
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

/// Collect and strictly validate all offered `Sec-WebSocket-Protocol`
/// entries across repeated headers.
fn strict_protocol_entries(request: &Request) -> Result<Vec<String>, (u16, &'static str)> {
    let values = header_values(request, "Sec-WebSocket-Protocol");
    strict_protocol_tokens(&values)
}

/// Validate the RFC 6455 upgrade headers. Returns the trimmed 16-byte key as
/// base64 text, or `(close/status code, static message)` for an HTTP error.
fn validate_upgrade(request: &Request) -> Result<String, (u16, &'static str)> {
    // RFC 6455 runs over HTTP/1.1; tiny_http parses the version and the
    // ordered upgrade writer assumes the 1.1 framing.
    if request.http_version() != &tiny_http::HTTPVersion(1, 1) {
        return Err((400, "HTTP/1.1 is required for the WebSocket upgrade"));
    }
    let upgrades = header_values(request, "Upgrade");
    if upgrades.len() != 1 || !trim_ows(upgrades[0]).eq_ignore_ascii_case("websocket") {
        return Err((400, "Upgrade: websocket is required"));
    }
    let connection_values = header_values(request, "Connection");
    if !first_connection_is_upgrade(&connection_values) {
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

/// Answer an attach route failure as JSON through tiny_http (the upgrade has
/// not been taken yet).
fn respond_json_error(request: Request, status: u16, message: &str) -> Result<(), String> {
    request
        .respond(json_response(status, &json!({ "error": message })))
        .map_err(|error| error.to_string())
}

/// Standard HTTP reason phrase for the statuses the attach routes emit on
/// early refusals (R5 P1-5 raw terminal heads need the literal reason).
fn http_reason_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// Route an early attach-route JSON refusal (R5 P1-5). When the request
/// arrived through the front-door relay with a still-lazy body and the relay
/// client is registered, emit the exact status/JSON body as a raw terminal
/// `Connection: close` response with the close sentinel (the relay Closing
/// FSM strips the marker and closes the wire in order) under the short refuse
/// deadline; otherwise fall back to the ordinary tiny_http JSON response,
/// which keeps keep-alive where the request body is already buffered/empty.
fn route_early_json(
    request: Request,
    client: Option<&super::transport::Client>,
    status: u16,
    message: &str,
) -> Result<(), String> {
    if let Some(client) = client
        && request_has_lazy_body(&request)
    {
        // R6 P2-5: this raw terminal path bypasses `json_response`'s #444
        // capture, so route server-error statuses through the shared entry
        // (the gate inside ignores 4xx).
        super::capture_server_error(status, message);
        let body = serde_json::to_vec(&json!({ "error": message }))
            .map_err(|error| format!("encode early refusal JSON: {error}"))?;
        return respond_terminal_raw(
            request,
            &client.abort,
            status,
            http_reason_phrase(status),
            &body,
            "application/json; charset=utf-8",
            &[],
            TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    respond_json_error(request, status, message)
}

/// Route a 405 method refusal, preserving the `Allow` header on BOTH paths:
/// the raw terminal path emits `Allow: <allow>` literally before the
/// `Content-Length`; the ordinary path uses [`not_allowed`] exactly as before.
fn route_method_not_allowed(
    request: Request,
    client: Option<&super::transport::Client>,
    allow: &'static str,
) -> Result<(), String> {
    if let Some(client) = client
        && request_has_lazy_body(&request)
    {
        let message = format!("method not allowed: this path takes {allow} only");
        let body = serde_json::to_vec(&json!({ "error": message }))
            .map_err(|error| format!("encode 405 refusal JSON: {error}"))?;
        return respond_terminal_raw(
            request,
            &client.abort,
            405,
            "Method Not Allowed",
            &body,
            "application/json; charset=utf-8",
            &[("Allow", allow)],
            TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    request
        .respond(not_allowed(allow))
        .map_err(|error| error.to_string())
}

/// Why a strict ticket body read was rejected.
#[derive(Debug)]
enum TicketBodyError {
    /// More than [`TICKET_BODY_LIMIT`] bytes arrived. This covers a declared
    /// length over the cap (caught earlier) and, crucially, a chunked body
    /// with no declared length that trickles past the cap.
    TooLarge,
    /// The underlying reader failed before the cap tripwire fired.
    ReadFailed(io::Error),
}

/// Read at most `TICKET_BODY_LIMIT + 1` body bytes from `reader`. The extra
/// byte is the tripwire: `Ok(body)` means the body fit the cap (the caller
/// discards it — the route takes no body); `Err(TicketBodyError::TooLarge)`
/// means the sender exceeded [`TICKET_BODY_LIMIT`]. The read is bounded by
/// `Read::take`, so a sender that keeps writing cannot grow memory or pin the
/// worker beyond the 4097-byte read.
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

/// R6 P1-2: exact Content-Length parity for a read ticket body. The ticket
/// route engages no chunked decoder and tiny_http's `Request::body_length()`
/// is the parsed first CL as `Option<usize>`; its CL reader delivers the
/// declared number of bytes, so the handler must accept ONLY an exact match
/// (the relay framing guard uses the same `body.len() != declared` contract
/// over its `u64` routing value). Fewer bytes is a truncated sender; more
/// is a reader/framing desync — both are a terminal 400.
fn ticket_body_length_matches(declared: usize, actual: usize) -> bool {
    declared == actual
}

const ADMIN_BRIDGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const ADMIN_BRIDGE_DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);
const ADMIN_BRIDGE_MAX_HTTP_BODY: usize = 512 * 1024;
const REMOTE_ATTACH_MAX_INBOUND: usize = 512 * 1024;
const REMOTE_ATTACH_MAX_FRAME_PAYLOAD: usize = 256 * 1024;
/// Outbound queue to the gateway admin relay must hold one max-size
/// interactive INPUT frame (64 KiB payload + 9-byte wire header) plus the
/// small control frames; the historical 64 KiB cap would have dropped it.
const REMOTE_ATTACH_MAX_OUTBOUND: usize = 128 * 1024;

#[derive(Clone)]
struct GatewayBridgeInner {
    addr: std::net::SocketAddr,
    token: crate::config::SecretString,
}

/// Loopback client talking to `spawn-node-gateway`'s `/internal/v1/terminals*`
/// endpoints so `spawn-serve` can inspect and observe terminals hosted on
/// remote outbound-connected `spawn-node` hosts.
#[derive(Clone)]
pub(crate) struct GatewayBridgeClient(Arc<GatewayBridgeInner>);

impl std::fmt::Debug for GatewayBridgeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayBridgeClient")
            .field("addr", &self.0.addr)
            .finish_non_exhaustive()
    }
}

impl GatewayBridgeClient {
    /// Parses `config.url` (`http://<loopback ip>:<port>`) and refuses any
    /// non-loopback or malformed address.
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
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let addr: std::net::SocketAddr = rest.parse().map_err(|_| shape())?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(shape());
        }
        Ok(Self(Arc::new(GatewayBridgeInner {
            addr,
            token: config.token,
        })))
    }

    /// Splits `"<node>/<local>"` only when both components pass strict
    /// bridge identifier validation.
    pub(crate) fn split_remote_address(address: &str) -> Option<(&str, &str)> {
        let (node, local) = address.split_once('/')?;
        if is_safe_node_name(node) && is_safe_local_terminal(local) {
            Some((node, local))
        } else {
            None
        }
    }

    fn scope_query(scope: DiscoveryScope) -> &'static str {
        match scope {
            DiscoveryScope::SpawnManagedOnly => "spawn_managed_only",
            DiscoveryScope::All => "all",
        }
    }

    fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        read_timeout: Duration,
    ) -> Result<Vec<u8>, (u16, String)> {
        let mut stream =
            std::net::TcpStream::connect_timeout(&self.0.addr, ADMIN_BRIDGE_CONNECT_TIMEOUT)
                .map_err(|err| (503, format!("terminal bridge connect: {err}")))?;
        let _ = stream.set_read_timeout(Some(read_timeout));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n",
            self.0.addr,
            self.0.token.expose_secret()
        );
        if let Some(bytes) = body {
            use std::fmt::Write as _;
            let _ = write!(
                head,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                bytes.len()
            );
        } else {
            head.push_str("Content-Length: 0\r\n");
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .map_err(|err| (503, format!("terminal bridge write: {err}")))?;
        if let Some(bytes) = body {
            stream
                .write_all(bytes)
                .map_err(|err| (503, format!("terminal bridge body write: {err}")))?;
        }
        stream
            .flush()
            .map_err(|err| (503, format!("terminal bridge flush: {err}")))?;

        let mut raw = Vec::new();
        let read = (&mut stream)
            .take(u64::try_from(ADMIN_BRIDGE_MAX_HTTP_BODY + 16 * 1024).unwrap_or(u64::MAX))
            .read_to_end(&mut raw)
            .map_err(|err| (502, format!("terminal bridge read: {err}")))?;
        let Some(sep) = raw[..read].windows(4).position(|w| w == b"\r\n\r\n") else {
            return Err((502, "terminal bridge truncated response head".to_string()));
        };
        let header_text = std::str::from_utf8(&raw[..sep])
            .map_err(|_| (502, "terminal bridge invalid response headers".to_string()))?;
        let status = header_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| (502, "terminal bridge invalid status line".to_string()))?;
        let mut content_length: Option<usize> = None;
        for line in header_text.lines().skip(1) {
            if let Some((name, val)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("Content-Length")
            {
                content_length = val.trim().parse::<usize>().ok();
            }
        }
        let payload = &raw[sep + 4..];
        if let Some(declared) = content_length
            && (declared > ADMIN_BRIDGE_MAX_HTTP_BODY || payload.len() != declared)
        {
            return Err((502, "terminal bridge body length mismatch".to_string()));
        }
        if status == 200 {
            return Ok(payload.to_vec());
        }
        let msg = serde_json::from_slice::<Value>(payload)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string))
            .unwrap_or_else(|| format!("terminal bridge returned HTTP {status}"));
        Err((status, msg))
    }

    /// Discovers remote node terminals visible under `scope`.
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
            .map_err(|err| (502, format!("decode remote terminal list: {err}")))?;
        let terminals = if include_exited {
            parsed.terminals
        } else {
            parsed
                .terminals
                .into_iter()
                .filter(|t| matches!(t.state, TerminalLiveState::Live { .. }))
                .collect()
        };
        Ok(terminals)
    }

    /// Captures and validates the raw bridge snapshot from a remote node terminal.
    pub(crate) fn fetch_raw_snapshot(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
    ) -> Result<RemoteRawSnapshot, (u16, String)> {
        if !is_safe_node_name(node) || !is_safe_local_terminal(local) {
            return Err((400, "invalid remote terminal address".to_string()));
        }
        let path = format!(
            "/internal/v1/terminals/{node}/{local}/snapshot?scope={}",
            Self::scope_query(scope)
        );
        let bytes = self.request_json("GET", &path, None, ADMIN_BRIDGE_DEFAULT_TIMEOUT)?;
        let raw: RemoteRawSnapshot = serde_json::from_slice(&bytes)
            .map_err(|err| (502, format!("decode remote snapshot: {err}")))?;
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

    /// Converts a validated [`RemoteRawSnapshot`] into an authenticated [`TuiSnapshot`].
    pub(crate) fn raw_snapshot_to_tui(node: &str, raw: RemoteRawSnapshot) -> TuiSnapshot {
        let canonical = format!("{node}/{}", raw.local);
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
                    resolve_remote_snapshot_observation(
                        &plain_lines.join("\n"),
                        osc_json.as_ref(),
                        raw.agent.as_deref(),
                        raw.agent_status,
                    )
                },
            );
        }
        let plain_text = raw.raw_text.as_deref().unwrap_or("");
        let obs = resolve_remote_snapshot_observation(
            plain_text,
            osc_json.as_ref(),
            raw.agent.as_deref(),
            raw.agent_status,
        );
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
            agent: obs.agent.as_deref(),
            agent_status: obs.agent_status,
            rule: obs.rule.as_deref(),
            blocker_visible: obs.blocker_visible,
        })
    }

    /// Captures and authenticates a [`TuiSnapshot`] from a remote node terminal.
    pub(crate) fn snapshot(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
    ) -> Result<TuiSnapshot, (u16, String)> {
        let raw = self.fetch_raw_snapshot(node, local, scope)?;
        Ok(Self::raw_snapshot_to_tui(node, raw))
    }

    /// Returns `true` when `{node}/{local}` reports no controllable input channel
    /// (`spawn.control=observe_only`, e.g. bare host processes).
    pub(crate) fn is_observe_only_remote(&self, node: &str, local: &str) -> bool {
        let canonical = format!("{node}/{local}");
        self.list_terminals(true, DiscoveryScope::All)
            .is_ok_and(|list| {
                list.into_iter().any(|t| {
                    t.address == canonical
                        && t.labels.get("spawn.control").map(String::as_str) == Some("observe_only")
                })
            })
    }

    /// Captures screen-derived remote events alongside resolved terminal origin.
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

    /// Captures screen-derived events for a remote node terminal.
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

    /// Captures remote terminal events fused with persisted `agent.observed` rows.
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
        let mut session_events = Vec::new();
        let mut control_events = Vec::new();
        let mut obs_engine: Option<String> = None;
        let mut persisted_count = 0usize;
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
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok());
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

    /// Finds the remote Spawn-managed terminal for a session/execution and
    /// captures its excerpted plain-text screen lines when available.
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
        let mut lines: Vec<String> = spawn_core::driver::excerpt_for(engine, &snap.plain_text())
            .lines()
            .map(str::to_string)
            .collect();
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        (Some(addr), lines)
    }

    /// Resolves `spawn_job_id` label (or `agent-*` local name) for `address`.
    pub(crate) fn remote_job_execution_id(
        &self,
        address: &str,
        local: &str,
        scope: DiscoveryScope,
    ) -> Option<String> {
        self.list_terminals(true, scope)
            .ok()
            .and_then(|list| {
                list.into_iter()
                    .find(|t| t.address == address)
                    .and_then(|t| t.labels.get(SPAWN_JOB_ID_LABEL).cloned())
            })
            .or_else(|| local.starts_with("agent-").then(|| local.to_string()))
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

    /// Executes an allowlisted [`TuiAction`] against a remote node terminal.
    pub(crate) fn execute(
        &self,
        node: &str,
        local: &str,
        action: &TuiAction,
    ) -> Result<TuiActionOutcome, (u16, String)> {
        if !is_safe_node_name(node) || !is_safe_local_terminal(local) {
            return Err((400, "invalid remote terminal address".to_string()));
        }
        let (command, timeout) = self.build_rpc_command(node, local, action)?;
        let req_body = serde_json::to_vec(&AdminRpcBody {
            scope: BridgeScope::All,
            command,
        })
        .map_err(|err| (500, format!("encode remote rpc body: {err}")))?;
        let path = format!("/internal/v1/terminals/{node}/{local}/rpc");
        let resp_bytes = self.request_json("POST", &path, Some(&req_body), timeout)?;
        let res: BridgeRpcResult = serde_json::from_slice(&resp_bytes)
            .map_err(|err| (502, format!("decode remote rpc result: {err}")))?;
        Self::decode_rpc_result(node, res)
    }

    fn build_rpc_command(
        &self,
        node: &str,
        local: &str,
        action: &TuiAction,
    ) -> Result<(BridgeRpcCommand, Duration), (u16, String)> {
        match action {
            TuiAction::SendText {
                text,
                policy,
                wait_timeout_ms,
            } => {
                self.verify_remote_guard(node, local, policy.expected_guard())?;
                let (force, only_if) = policy.to_herdr_params();
                let wait = wait_timeout_ms.map_or(ADMIN_BRIDGE_DEFAULT_TIMEOUT, |ms| {
                    Duration::from_millis(ms.min(120_000)) + Duration::from_secs(12)
                });
                Ok((
                    BridgeRpcCommand::Send {
                        text: text.clone(),
                        force,
                        only_if: only_if.map(str::to_string),
                        wait_timeout_ms: *wait_timeout_ms,
                    },
                    wait,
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
            TuiAction::Interrupt { timeout_ms } => {
                let ms = timeout_ms.unwrap_or(10_000);
                let wait = Duration::from_millis(ms.min(120_000)) + Duration::from_secs(12);
                Ok((
                    BridgeRpcCommand::Interrupt {
                        timeout_ms: *timeout_ms,
                    },
                    wait,
                ))
            }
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
                Duration::from_millis((*timeout_ms).min(120_000)) + Duration::from_secs(12),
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
        }
    }

    /// Upgrades to a live attach relay stream via gateway admin.
    ///
    /// `mode` is appended to the loopback query (`mode=observe|interactive`);
    /// the gateway fail-closes `scope=spawn_managed_only` + interactive with
    /// 403 and only forwards upstream DATA/RESIZE on an interactive relay.
    pub(in crate::serve) fn open_attach(
        &self,
        node: &str,
        local: &str,
        scope: DiscoveryScope,
        cols: u16,
        rows: u16,
        mode: AttachMode,
    ) -> Result<RemoteAttachStream, (u16, String)> {
        if !is_safe_node_name(node) || !is_safe_local_terminal(local) {
            return Err((400, "invalid remote terminal address".to_string()));
        }
        let mut stream =
            std::net::TcpStream::connect_timeout(&self.0.addr, ADMIN_BRIDGE_CONNECT_TIMEOUT)
                .map_err(|err| (503, format!("terminal attach relay connect: {err}")))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(ADMIN_BRIDGE_DEFAULT_TIMEOUT));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let path = format!(
            "/internal/v1/terminals/{node}/{local}/attach?scope={}&cols={cols}&rows={rows}&mode={}",
            Self::scope_query(scope),
            mode.wire(),
        );
        let head = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: Upgrade\r\nUpgrade: {ADMIN_RELAY_SUBPROTOCOL}\r\n\r\n",
            self.0.addr,
            self.0.token.expose_secret(),
        );
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|err| (503, format!("terminal attach relay write: {err}")))?;

        let (header_text, leftover) = read_upgrade_head(&mut stream)?;
        let status = header_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| (502, "terminal attach relay invalid status line".to_string()))?;
        if status != 101 {
            let mut err_body = leftover;
            let _ = (&mut stream).take(8192).read_to_end(&mut err_body);
            let msg = serde_json::from_slice::<Value>(&err_body)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .unwrap_or_else(|| format!("terminal attach relay returned HTTP {status}"));
            return Err((status, msg));
        }
        let upgrade_ok = header_text.lines().skip(1).any(|line| {
            line.split_once(':').is_some_and(|(name, val)| {
                name.trim().eq_ignore_ascii_case("Upgrade")
                    && val.trim().eq_ignore_ascii_case(ADMIN_RELAY_SUBPROTOCOL)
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
            .map_err(|err| (503, format!("terminal attach relay nonblocking: {err}")))?;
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
            .and_then(|r| {
                if name.is_empty() {
                    None
                } else {
                    r.strip_prefix(": ")
                }
            })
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
    Some((
        detail
            .get("engine")
            .and_then(Value::as_str)
            .map(str::to_string),
        FusedAgentEvent {
            canonical_key,
            timestamp_ms: detail
                .get("observed_at_ms")
                .and_then(Value::as_i64)
                .or(Some(row.recorded_at_ms)),
            fidelity,
            origins,
            kind,
            session_id: detail
                .get("native_session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            terminal_address: detail
                .get("terminal_address")
                .and_then(Value::as_str)
                .map(str::to_string),
        },
    ))
}

/// Match a Spawn-managed remote terminal for `/api/sessions/<id>/pane` by
/// owner session, execution/job id, terminal name, or agent workspace prefix.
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

/// Pane lines the RSI page shows.
const PANE_LINES: usize = 120;

/// The tail of a session's terminal, read from Herdr: a live peek at compute,
/// not storage. Capturing a pane changes nothing, so the API stays read-only.
/// It leaves the host masked unless the session's newest start is
/// positively Claude Code's (decision C2, N4: a failed lookup masks;
/// `spawn_core::driver::excerpt_for`).
/// `owner` names the session's agent when the session has no state yet (a
/// resident before its first event).
pub(super) fn pane_with_bridge(
    id: &str,
    owner: Option<&str>,
    gateway_bridge: Option<&GatewayBridgeClient>,
) -> Result<Value, String> {
    let store = open_store()?;
    let session = session_id(id)?;
    let latest = store.executions(&session).map_err(err)?.into_iter().next();
    let (exec_id, mut live, is_remote) = match latest {
        Some(ex) if ex.ended_at.is_none() => (ex.execution_id.as_str().to_string(), true, false),
        other => match store.latest_session_remote_execution(id).map_err(err)? {
            Some(rem) => {
                let active = rem
                    .strip_prefix("exec_")
                    .and_then(|j| store.remote_job(j).ok().flatten())
                    .is_some_and(|j| {
                        matches!(
                            j.state(),
                            spawn_postgres::RemoteJobState::Queued
                                | spawn_postgres::RemoteJobState::Leased
                                | spawn_postgres::RemoteJobState::ResultPending
                        )
                    });
                (rem, active, true)
            }
            None => match other {
                Some(ex) => (ex.execution_id.as_str().to_string(), false, false),
                None => return Ok(pane_json_payload(false, None, &[], false)),
            },
        },
    };
    let Some(agent) = store
        .state(&session)
        .map_err(err)?
        .map(|s| s.agent_id.to_string())
        .or_else(|| owner.map(str::to_string))
        .or_else(|| {
            is_remote.then(|| {
                id.strip_prefix("session_")
                    .map_or_else(|| id.to_string(), |s| format!("agent_{s}"))
            })
        })
    else {
        return Err(format!("{id} has no owner"));
    };
    let engine = store.latest_engine(&session).ok().flatten();
    let terminal_str = format!("spawn-{exec_id}");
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
        lines = spawn_core::driver::excerpt_for(engine.as_deref(), &raw)
            .lines()
            .map(str::to_string)
            .collect();
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
    }
    let mut matched_addr = None;
    if (live || is_remote)
        && lines.is_empty()
        && let Some(bridge) = gateway_bridge
    {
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
        let obs = open_store()
            .ok()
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
        "live": live,
        "terminal": terminal,
        "captured_at_ms": now_ms(),
        "text": lines.join("\n"),
        "source": if from_observed { "observed" } else { "pty" },
    })
}

/// Format persisted `agent.observed` rows as concise `[HH:MM:SS] <summary>` pane lines.
pub(crate) fn format_observed_pane_lines(rows: &[spawn_postgres::ObservedEventRow]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| {
            let detail = row.kind.get("detail")?.as_object()?;
            let body = detail
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    detail
                        .get("event_kind")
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
            .map_err(|err| (502, format!("terminal attach relay read: {err}")))?;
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

/// Non-blocking 9-byte `herdr-core` wire relay stream backed by the gateway's
/// `/internal/v1/terminals/<node>/<local>/attach` upgraded socket.
pub(in crate::serve) struct RemoteAttachStream {
    stream: std::net::TcpStream,
    eof: bool,
    inbound: Vec<u8>,
    outbound: VecDeque<u8>,
    close_queued: bool,
    /// Mirrors the `mode` query the gateway accepted: only interactive relays
    /// may queue upstream WIRE_DATA/WIRE_RESIZE (the gateway enforces the same
    /// rule server-side).
    mode: AttachMode,
}

impl RemoteAttachStream {
    fn queue_wire(&mut self, wire_type: u8, payload: &[u8]) {
        if self.outbound.len().saturating_add(9 + payload.len()) > REMOTE_ATTACH_MAX_OUTBOUND {
            return;
        }
        let Ok(len) = u32::try_from(payload.len()) else {
            return;
        };
        self.outbound.extend(&1u32.to_le_bytes());
        self.outbound.push_back(wire_type);
        self.outbound.extend(&len.to_le_bytes());
        self.outbound.extend(payload);
    }

    /// Queue raw stdin as a channel-1 `WIRE_DATA` frame; no-op on observe relays.
    fn queue_input_frame(&mut self, data: &[u8]) {
        if self.mode.is_interactive() {
            self.queue_wire(WIRE_DATA, data);
        }
    }

    /// Queue a `u16le cols, rows` `WIRE_RESIZE` frame; no-op on observe relays.
    fn queue_resize_frame(&mut self, cols: u16, rows: u16) {
        if !self.mode.is_interactive() {
            return;
        }
        let mut payload = [0_u8; 4];
        payload[0..2].copy_from_slice(&cols.to_le_bytes());
        payload[2..4].copy_from_slice(&rows.to_le_bytes());
        self.queue_wire(WIRE_RESIZE, &payload);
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
            return Err(GlobalHerdrError::new(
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
                    return Err(GlobalHerdrError::new(
                        GlobalErrorKind::Internal,
                        "invalid remote resize frame length",
                    ));
                }
                let cols = u16::from_le_bytes([payload[0], payload[1]]);
                let rows = u16::from_le_bytes([payload[2], payload[3]]);
                Ok(Some(HerdrAttachFrame::Resize { cols, rows }))
            }
            WIRE_CLOSE => {
                self.eof = true;
                Ok(Some(HerdrAttachFrame::Close(payload)))
            }
            _ => Err(GlobalHerdrError::new(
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
        self.queue_close();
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

trait AttachStreamOps: AsFd {
    fn eof(&self) -> bool;
    fn queue_credit(&mut self, bytes: u32);
    fn queue_close(&mut self);
    /// Forward raw browser stdin to the terminal (interactive sessions only;
    /// implementations self-gate on their opened mode).
    fn queue_input(&mut self, data: &[u8]);
    /// Forward a browser grid resize (interactive sessions only).
    fn queue_resize(&mut self, cols: u16, rows: u16);
    fn outbound_pending(&self) -> bool;
    fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError>;
    fn poll_frame(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError>;
}

impl AttachStreamOps for HerdrAttachStream {
    fn eof(&self) -> bool {
        self.eof()
    }
    fn queue_credit(&mut self, bytes: u32) {
        self.queue_credit(bytes);
    }
    fn queue_close(&mut self) {
        self.queue_close();
    }
    fn queue_input(&mut self, data: &[u8]) {
        // Disambiguate from the trait method: call the spawn-host inherent
        // method, which itself no-ops unless the stream opened interactive.
        HerdrAttachStream::queue_input(self, data);
    }
    fn queue_resize(&mut self, cols: u16, rows: u16) {
        HerdrAttachStream::queue_resize(self, cols, rows);
    }
    fn outbound_pending(&self) -> bool {
        self.outbound_pending()
    }
    fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError> {
        self.flush_outbound()
    }
    fn poll_frame(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        self.poll_frame()
    }
}

impl AttachStreamOps for RemoteAttachStream {
    fn eof(&self) -> bool {
        self.eof
    }
    fn queue_credit(&mut self, bytes: u32) {
        self.queue_wire(WIRE_CREDIT, &bytes.to_le_bytes());
    }
    fn queue_close(&mut self) {
        if !self.close_queued {
            self.close_queued = true;
            self.queue_wire(WIRE_CLOSE, &[]);
        }
    }
    fn queue_input(&mut self, data: &[u8]) {
        self.queue_input_frame(data);
    }
    fn queue_resize(&mut self, cols: u16, rows: u16) {
        self.queue_resize_frame(cols, rows);
    }
    fn outbound_pending(&self) -> bool {
        !self.outbound.is_empty()
    }
    fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError> {
        while !self.outbound.is_empty() {
            let (slice, _) = self.outbound.as_slices();
            match self.stream.write(slice) {
                Ok(0) => {
                    return Err(GlobalHerdrError::new(
                        GlobalErrorKind::Unavailable,
                        "remote attach relay closed on write",
                    ));
                }
                Ok(n) => {
                    self.outbound.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) => {
                    return Err(GlobalHerdrError::new(
                        GlobalErrorKind::Unavailable,
                        format!("remote attach relay write: {err}"),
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
                        return Err(GlobalHerdrError::new(
                            GlobalErrorKind::Internal,
                            "remote attach inbound buffer exceeded cap",
                        ));
                    }
                    self.inbound.extend_from_slice(&buf[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    return Err(GlobalHerdrError::new(
                        GlobalErrorKind::Unavailable,
                        format!("remote attach relay read: {err}"),
                    ));
                }
            }
        }
        self.take_buffered_frame()
    }
}

enum UpstreamAttach {
    Local(HerdrAttachStream),
    Remote(RemoteAttachStream),
}

impl AsFd for UpstreamAttach {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Local(s) => s.as_fd(),
            Self::Remote(s) => s.as_fd(),
        }
    }
}

impl AttachStreamOps for UpstreamAttach {
    fn eof(&self) -> bool {
        match self {
            Self::Local(s) => s.eof(),
            Self::Remote(s) => s.eof(),
        }
    }
    fn queue_credit(&mut self, bytes: u32) {
        match self {
            Self::Local(s) => s.queue_credit(bytes),
            Self::Remote(s) => s.queue_credit(bytes),
        }
    }
    fn queue_close(&mut self) {
        match self {
            Self::Local(s) => s.queue_close(),
            Self::Remote(s) => s.queue_close(),
        }
    }
    fn queue_input(&mut self, data: &[u8]) {
        match self {
            Self::Local(s) => s.queue_input(data),
            Self::Remote(s) => s.queue_input(data),
        }
    }
    fn queue_resize(&mut self, cols: u16, rows: u16) {
        match self {
            Self::Local(s) => s.queue_resize(cols, rows),
            Self::Remote(s) => s.queue_resize(cols, rows),
        }
    }
    fn outbound_pending(&self) -> bool {
        match self {
            Self::Local(s) => s.outbound_pending(),
            Self::Remote(s) => s.outbound_pending(),
        }
    }
    fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError> {
        match self {
            Self::Local(s) => s.flush_outbound(),
            Self::Remote(s) => s.flush_outbound(),
        }
    }
    fn poll_frame(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        match self {
            Self::Local(s) => s.poll_frame(),
            Self::Remote(s) => s.poll_frame(),
        }
    }
}

/// Ticket-mint gate for an interactive request: the caller has already passed
/// `AuthPrincipal::can_mutate`; this confirms the named terminal is reachable
/// and has a controllable input channel (not an `spawn.control=observe_only`
/// bare carrier), on either the local herdr core or the remote gateway bridge.
fn ensure_interactive_target(
    shared: &Shared,
    address: &str,
    visibility: DiscoveryScope,
) -> Result<(), (u16, String)> {
    let local_client =
        match SocketScope::resolve(shared.agent_socket.as_deref(), &shared.herdr_discovery)
            .map_err(super::agent_queue::agent_error_tuple)
            .and_then(|scope| {
                HerdrGlobalClient::client_for_address(&scope, address)
                    .map_err(super::agent_queue::agent_error_tuple)
            }) {
            Ok(client) => Some(client),
            Err(err) if matches!(err.0, 404 | 503) => None,
            Err(err) => return Err(err),
        };
    if let Some(client) = local_client {
        return client
            .check_interactive_allowed(address, visibility)
            .map_err(super::agent_queue::agent_error_tuple);
    }
    if let Some(bridge) = shared.gateway_bridge.as_ref()
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(address)
    {
        if bridge.is_observe_only_remote(node, local) {
            return Err((
                409,
                format!("observe_only: terminal {address} has no controllable input channel"),
            ));
        }
        // A metadata snapshot round trip validates node connectivity and the
        // visibility scope before the interactive ticket is minted.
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

/// Resolve the owning herdr client (or fall back to the gateway's remote node
/// bridge for `<node>/<local>` addresses when no local core holds it), apply the
/// visibility gate, and open the attach stream in the requested mode with the
/// browser-provided initial grid hint.
fn open_attach(
    shared: &Shared,
    address: &str,
    visibility: DiscoveryScope,
    mode: AttachMode,
    cols: u16,
    rows: u16,
) -> Result<UpstreamAttach, (u16, String)> {
    let local_err =
        match SocketScope::resolve(shared.agent_socket.as_deref(), &shared.herdr_discovery)
            .map_err(super::agent_queue::agent_error_tuple)
            .and_then(|scope| {
                HerdrGlobalClient::client_for_address(&scope, address)
                    .map_err(super::agent_queue::agent_error_tuple)
            }) {
            Ok(client) => match client
                .check_observe_allowed(address, visibility)
                .map_err(super::agent_queue::agent_error_tuple)
            {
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
                Err(err) => err,
            },
            Err(err) => err,
        };
    if !matches!(local_err.0, 404 | 503) {
        return Err(local_err);
    }
    if let Some(bridge) = shared.gateway_bridge.as_ref()
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(address)
    {
        return bridge
            .open_attach(node, local, visibility, cols, rows, mode)
            .map(UpstreamAttach::Remote);
    }
    Err(local_err)
}

/// Entry point wired from [`super::handle_api_request`]. The intact
/// [`super::GuardedRequest`] bundle (Request + receive-loop in-flight guard)
/// travels across this boundary (R10 F4): the Ticket branch answers and
/// releases it inside `GuardedRequest::handle`; the Stream branch moves the
/// whole bundle into `handle_stream` and ultimately the `serve-attach`
/// thread / [`super::GuardedUpgrade`].
pub(super) fn handle_route(
    guarded: super::GuardedRequest,
    path: &str,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    let Some((route, raw_addr)) = parse_attach_path(path) else {
        return guarded.handle(|request| respond_json_error(request, 404, "unknown attach route"));
    };
    match route {
        AttachRoute::Ticket => {
            guarded.handle(|request| handle_ticket(request, query, raw_addr, shared))
        }
        AttachRoute::Stream => handle_stream(guarded, query, raw_addr, shared),
    }
}

/// `POST /api/agents/<addr>/attach-ticket`: authenticate, authorize, check the
/// terminal is observable, and mint a single-use ticket. Admission order is
/// strict: method, strict Origin, Authoritative access — only then is the
/// request body inspected.
///
/// R4 WI-2 replaces the R3 `TransportAbort::bound` + `Connection: close`
/// response-header machinery. tiny_http 0.12 silently drops `Connection`
/// response headers (it owns framing), so the R3 close signal never reached
/// the client; and a second `Bound` ask on an already-bound `Connection::Open`
/// made the relay reset the socket before the refusal flushed. Instead:
///
/// * an unconditional `abort_at` deadline arms the relay's own deadline sweep
///   (it fires even while the connection has an empty outbound queue);
/// * terminal refusals are written RAW through `into_writer` by
///   [`super::respond_terminal_json`], which emits a real
///   `Connection: close` header and appends the relay's 45-byte close
///   sentinel; the relay `Closing` state strips the sentinel and closes the
///   real client socket in order;
/// * a fully read, in-cap body clears the deadline and the 200 ticket is an
///   ordinary keep-alive JSON response with only `Cache-Control: no-store`,
///   so the ticket POST can be reused (WI-1 test 1).
#[allow(clippy::too_many_lines)]
fn handle_ticket(
    mut request: Request,
    query: &str,
    raw_addr: &str,
    shared: &Shared,
) -> Result<(), String> {
    // R8 P2-2: attribute every worker-side 5xx (open_attach / capacity /
    // device-store failures) to the parameterized ticket template rather
    // than the concrete terminal address the serve boundary refined.
    spawn_core::server_error::set_current_route(Some(ATTACH_TICKET_ROUTE));
    // R5 P1-5: resolve the relay peer at the top (the lookup clones cheap
    // Arc-backed handles) so every early refusal can take the raw terminal
    // path when the request body is still lazy. Decision order below is
    // unchanged: method, strict Origin, authoritative access, registration.
    let transport_client = shared.peers.client(&request);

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
        Ok(principal) => principal,
        Err(reason) => return super::refuse_routed(request, reason, transport_client.as_ref()),
    };
    // The ticket POST is itself a request through the front-door relay; its
    // TransportAbort drives the read/refusal deadlines and the raw
    // terminal-close path. A request with no registered relay client is
    // answered 403 like the receive-loop past-the-listener case.
    let Some(transport_client) = transport_client else {
        return respond_json_error(request, 403, "attach connection is no longer registered");
    };
    let abort = &transport_client.abort;
    // R6 P1-2 (Codex R5 P1): the ticket route mints a one-time attach ticket
    // for a plain POST and never performs a WebSocket upgrade itself. A
    // `Connection: upgrade` request makes tiny_http select the raw source
    // reader (request.rs:175-189) and the relay latch its bridge-will-close
    // predicate; accepting it here would leave an unread upgrade-shaped body
    // and a protocol mismatch with the attach stream. Refuse with a terminal
    // raw 400 BEFORE any body read, exactly like the TE contract below.
    if request_connection_upgrade(&request) {
        return respond_terminal_json(
            request,
            abort,
            400,
            "Bad Request",
            "ticket request does not accept Connection: upgrade",
            TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    // R5 P1-6 contract change: the ticket route accepts Content-Length bodies
    // only. ANY Transfer-Encoding header is rejected fail-closed with a
    // terminal 411 (no chunked decoder is engaged on this route); the
    // relay's own framing automaton independently validates chunk wire syntax
    // for smuggle defense across every route.
    if !header_values(&request, "Transfer-Encoding").is_empty() {
        return respond_terminal_json(
            request,
            abort,
            411,
            "Length Required",
            "ticket request does not accept Transfer-Encoding; send Content-Length",
            TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    let body_length = request.body_length();
    // Mode requested by the optional JSON body; defaults to observe so every
    // old client (empty body / no body) keeps minting the identical ticket.
    let mut ticket_mode = AttachMode::Observe;
    if body_length.is_some_and(|length| length > TICKET_BODY_LIMIT) {
        // Declared oversize: terminal 413 immediately, unread. The raw
        // response carries a literal `Connection: close` and the relay
        // tears the client connection down after the bytes flush.
        return respond_terminal_json(
            request,
            abort,
            413,
            "Payload Too Large",
            "ticket request body is too large",
            TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    if body_length.is_some_and(|length| length > 0) {
        // Non-empty declared length (1..=4096; TE already rejected). Arm
        // the tokenized 5 s read deadline ONLY when tiny_http has not
        // already buffered the body (a small CL without Expect:
        // 100-continue is a Cursor and cannot stall); the RAII guard sends
        // ClearAbortAt with its own token when this block exits — including
        // the terminal-return arms, where BeginTerminalClose also clears the
        // whole deadline vector.
        let _read_guard = request_has_lazy_body(&request)
            .then(|| abort.arm_abort_at(Instant::now() + TICKET_BODY_READ_DEADLINE));
        let body = match read_ticket_body_from(request.as_reader()) {
            Ok(body) => body,
            Err(TicketBodyError::ReadFailed(error)) => {
                eprintln!("serve-attach: ticket body read: {error}");
                return respond_terminal_json(
                    request,
                    abort,
                    400,
                    "Bad Request",
                    "ticket request body could not be read",
                    TICKET_BODY_REFUSE_DEADLINE,
                );
            }
            Err(TicketBodyError::TooLarge) => {
                // Lying sender past the cap (declared length was in-cap but
                // the reader tripwire fired): terminal 413.
                return respond_terminal_json(
                    request,
                    abort,
                    413,
                    "Payload Too Large",
                    "ticket request body is too large",
                    TICKET_BODY_REFUSE_DEADLINE,
                );
            }
        };
        if body_length.is_some_and(|declared| !ticket_body_length_matches(declared, body.len())) {
            // R6 P1-2: the bytes actually read must match the declared
            // Content-Length EXACTLY. Fewer means a truncated sender; more
            // means the reader/framing disagreed with the declaration (a
            // desync/smuggle shape). Either way refuse terminally rather
            // than minting a ticket for a malformed request.
            return respond_terminal_json(
                request,
                abort,
                400,
                "Bad Request",
                "ticket request body length does not match Content-Length",
                TICKET_BODY_REFUSE_DEADLINE,
            );
        }
        ticket_mode = match parse_ticket_mode_body(&body) {
            Ok(mode) => mode,
            Err(message) => {
                return respond_terminal_json(
                    request,
                    abort,
                    400,
                    "Bad Request",
                    message,
                    TICKET_BODY_REFUSE_DEADLINE,
                );
            }
        };
        // The guard drops here, releasing the read deadline BEFORE any
        // decode/open/mint work so a slow herdr cannot sever a connection
        // whose request was fully read. The 200 below is keep-alive.
    }
    let Some(address) = super::decode_agent_address(raw_addr) else {
        return respond_json_error(request, 400, "invalid terminal address");
    };
    let visibility = super::agent_visibility(&principal);
    let address_text = address.as_str().to_owned();
    if ticket_mode.is_interactive() {
        // Mutation-grade authorization: viewers (read-only sv1 tokens and
        // device viewers) may only observe. The backend session re-checks the
        // ticket-bound mode; this is the early 403 at mint time.
        if !principal.can_mutate() {
            return respond_json_error(
                request,
                403,
                "forbidden: read-only credentials cannot open an interactive terminal",
            );
        }
        // The target must expose a controllable PTY channel: bare
        // `spawn.control=observe_only` carriers (e.g. raw proc-* hosts) are
        // refused 409, and an unreachable target surfaces its bridge error.
        if let Err((status, message)) = ensure_interactive_target(shared, &address_text, visibility)
        {
            return respond_json_error(request, status, &message);
        }
    }
    // The historical observability probe: open a passive stream and drop it
    // immediately so ticket minting only succeeds when the terminal is
    // reachable and the visibility gate passes. The real stream opens in
    // handle_stream with the ticket's mode and the browser grid hint.
    if let Err((status, message)) = open_attach(
        shared,
        &address_text,
        visibility,
        AttachMode::Observe,
        DEFAULT_COLS,
        DEFAULT_ROWS,
    ) {
        return respond_json_error(request, status, &message);
    }
    // The device hash is derived from the presented credential so redemption
    // can re-check revocation without storing the credential itself.
    let device_hash = if principal.device_id().is_some() {
        let raw = super::presented_token(&request, query)
            .or_else(|| device_auth::extract_device_cookie(&request));
        match raw {
            Some(raw) => Some(super::auth_token::hash_device_token(raw)),
            None => {
                return respond_json_error(
                    request,
                    500,
                    "device principal without a present credential",
                );
            }
        }
    } else {
        None
    };
    let deadline = principal.stream_deadline(Instant::now());
    let token = mint_ticket_token();
    let now = Instant::now();
    TICKETS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            token.clone(),
            Ticket {
                origin,
                address: address_text,
                mode: ticket_mode,
                visibility,
                deadline,
                device_hash,
                expires: now + TICKET_TTL,
            },
            now,
        );
    let body = json!({
        "ticket": token,
        "subprotocol": WS_SUBPROTOCOL,
        "protocol": "spawn-attach-ticket",
        "mode": ticket_mode.wire(),
        "expires_in_secs": TICKET_TTL.as_secs(),
    });
    let no_store =
        Header::from_bytes("Cache-Control", "no-store").expect("static header value is valid");
    request
        .respond(json_response(200, &body).with_header(no_store))
        .map_err(|error| error.to_string())
}

/// `GET /api/agents/<addr>/attach`: validate the upgrade, authorize via ticket
/// or direct credential, hand off the raw socket, and run the WS session.
///
/// R10 F4: the whole [`super::GuardedRequest`] bundle (Request + its
/// receive-loop `InFlightGuard`) is owned here. Inspection borrows
/// `guarded.request()`; every early error before the session thread spawn
/// consumes the bundle through `GuardedRequest::handle`; the spawned
/// `serve-attach` thread receives the intact bundle via the recoverable
/// `request_slot`, so `handle_stream` returning `Ok(())` never drops the
/// in-flight guard early.
#[allow(clippy::too_many_lines)]
fn handle_stream(
    guarded: super::GuardedRequest,
    query: &str,
    raw_addr: &str,
    shared: &Shared,
) -> Result<(), String> {
    // R8 P2-2: attribute every worker-side 5xx (herdr open, attach slot,
    // ticket device-store) to the parameterized stream template rather
    // than the concrete terminal address the serve boundary refined. The
    // spawned session thread re-enters the same template via
    // [`run_attach_thread_captured`].
    spawn_core::server_error::set_current_route(Some(ATTACH_STREAM_ROUTE));
    // R5 P1-5: resolve the relay peer at the top so every early refusal can
    // take the raw terminal path for a lazy-body request. The lookup clones
    // Arc-backed handles; the owned `Client` is also moved into the session
    // thread below (a clone is kept for the rare thread-spawn failure arm).
    let request = guarded.request();
    let transport_client = shared.peers.client(request);
    if *request.method() != Method::Get {
        return guarded
            .handle(|request| route_method_not_allowed(request, transport_client.as_ref(), "GET"));
    }
    let key = match validate_upgrade(request) {
        Ok(key) => key,
        Err((status, message)) => {
            return guarded.handle(|request| {
                route_early_json(request, transport_client.as_ref(), status, message)
            });
        }
    };
    let Some(origin) = strict_origin_key(request) else {
        return guarded.handle(|request| {
            route_early_json(
                request,
                transport_client.as_ref(),
                403,
                "forbidden: a strict same-origin Origin is required",
            )
        });
    };
    let entries = match strict_protocol_entries(request) {
        Ok(entries) => entries,
        Err((status, message)) => {
            return guarded.handle(|request| {
                route_early_json(request, transport_client.as_ref(), status, message)
            });
        }
    };
    let main_offers = entries
        .iter()
        .filter(|entry| entry.as_str() == WS_SUBPROTOCOL)
        .count();
    if main_offers > 1 {
        return guarded.handle(|request| {
            route_early_json(
                request,
                transport_client.as_ref(),
                400,
                "at most one spawn-terminal.v1 protocol offer is allowed",
            )
        });
    }
    let selects_main = main_offers == 1;
    let ticket_tokens = entries
        .iter()
        .filter_map(|entry| entry.strip_prefix(TICKET_PROTOCOL_PREFIX))
        .collect::<Vec<_>>();
    if ticket_tokens.len() > 1 {
        return guarded.handle(|request| {
            route_early_json(
                request,
                transport_client.as_ref(),
                400,
                "at most one attach ticket protocol entry",
            )
        });
    }

    // Resolve (address, visibility, deadline) from either the ticket or the
    // direct credential. For a ticket the stored capability is PEEKED (not
    // consumed) and every binding is checked first; redemption happens only
    // after capacity is reserved, so a race loser gets a clean 401 and a
    // capacity refusal never burns a ticket.
    let (address_text, visibility, deadline, ticket_token, attach_mode) = if let Some(token) =
        ticket_tokens.first().copied()
    {
        if !valid_ticket_token(token) {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    401,
                    "attach ticket is malformed",
                )
            });
        }
        if !selects_main {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    400,
                    &format!("Sec-WebSocket-Protocol must offer {WS_SUBPROTOCOL}"),
                )
            });
        }
        let now = Instant::now();
        let ticket = TICKETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .peek(token, now);
        let Some(ticket) = ticket else {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    401,
                    "attach ticket is invalid or expired",
                )
            });
        };
        if ticket.origin != origin {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    403,
                    "attach ticket was minted for another Origin",
                )
            });
        }
        // The ticket's mode is the session's mode: an interactive ticket
        // (minted only after can_mutate + controllability checks) opens the
        // bidirectional stream; observe tickets keep the passive path.
        let ticket_mode = ticket.mode;
        let Some(ticket_address) = super::decode_agent_address(&ticket.address) else {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    400,
                    "ticket names an invalid terminal address",
                )
            });
        };
        if ticket_address.as_str() != ticket.address {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    400,
                    "ticket terminal address is not canonical",
                )
            });
        }
        // The URL address segment must name the exact canonical terminal
        // the ticket was minted for (P2-1): a ticket for t1 must not
        // authorize /api/agents/t2/attach.
        let Some(path_address) = super::decode_agent_address(raw_addr) else {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    400,
                    "invalid terminal address",
                )
            });
        };
        if path_address.as_str() != ticket.address {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    403,
                    "attach ticket is bound to a different terminal address",
                )
            });
        }
        if let Some(device_hash) = &ticket.device_hash {
            match device_auth::device_hash_still_active(shared, device_hash) {
                Ok(true) => {}
                Ok(false) => {
                    return guarded.handle(|request| {
                        route_early_json(
                            request,
                            transport_client.as_ref(),
                            401,
                            "the device credential behind this ticket was revoked",
                        )
                    });
                }
                Err(()) => {
                    return guarded.handle(|request| {
                        route_early_json(
                            request,
                            transport_client.as_ref(),
                            503,
                            "device store unavailable; try again",
                        )
                    });
                }
            }
        }
        (
            ticket.address,
            ticket.visibility,
            ticket.deadline,
            Some(token.to_owned()),
            ticket_mode,
        )
    } else {
        let principal = match super::access(request, query, shared, DeviceLookup::Authoritative) {
            Ok(principal) => principal,
            Err(reason) => {
                return guarded.handle(|request| {
                    super::refuse_routed(request, reason, transport_client.as_ref())
                });
            }
        };
        let Some(address) = super::decode_agent_address(raw_addr) else {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    transport_client.as_ref(),
                    400,
                    "invalid terminal address",
                )
            });
        };
        let visibility = super::agent_visibility(&principal);
        let deadline = principal.stream_deadline(Instant::now());
        // Direct bearer/cookie upgrades without a ticket keep the historical
        // observe-only behavior; the web UI always mints a mode-bearing ticket.
        (
            address.as_str().to_owned(),
            visibility,
            deadline,
            None,
            AttachMode::Observe,
        )
    };

    // Initial grid hint from the WS query (the viewport computes the real
    // full-viewport grid); defaults 80x24 when absent.
    let (initial_cols, initial_rows) = parse_attach_stream_dims(query);

    // Open the herdr/gateway stream on the worker so every failure is still
    // an ordinary JSON error before any session thread or capacity is taken.
    let herdr = match open_attach(
        shared,
        &address_text,
        visibility,
        attach_mode,
        initial_cols,
        initial_rows,
    ) {
        Ok(stream) => stream,
        Err((status, message)) => {
            return guarded.handle(|request| {
                route_early_json(request, transport_client.as_ref(), status, &message)
            });
        }
    };

    // The PeerTable maps the tiny_http bridge address to the real client and
    // its acknowledged relay handoff; the top-of-function lookup already
    // resolved it.
    let Some(transport_client) = transport_client else {
        return guarded.handle(|request| {
            respond_json_error(request, 403, "attach connection is no longer registered")
        });
    };

    // Capacity is reserved on the serve-request worker (503 JSON here); the
    // guard moves into the session thread and is released when the session
    // ends, which `wait_drained` can wait on during shutdown.
    let slot = match take_slot(Some(transport_client.peer.ip())) {
        Ok(slot) => slot,
        Err(AttachBusy::Peer) => {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    Some(&transport_client),
                    503,
                    "busy: too many observe sessions from this address",
                )
            });
        }
        Err(AttachBusy::All) => {
            return guarded.handle(|request| {
                route_early_json(
                    request,
                    Some(&transport_client),
                    503,
                    "busy: too many observe sessions at once",
                )
            });
        }
    };

    // Race-safe single-use redemption after every check and capacity
    // reservation; a concurrent redemption or expiry loses with a 401 and
    // the slot guard drops on this return.
    if let Some(token) = &ticket_token
        && TICKETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .redeem(token, Instant::now())
            .is_none()
    {
        return guarded.handle(|request| {
            route_early_json(
                request,
                Some(&transport_client),
                401,
                "attach ticket is invalid or already used",
            )
        });
    }

    // The SessionGuard is entered on THIS serve-request worker BEFORE the
    // thread is spawned: if spawn fails the guard (and the slot/herdr
    // captures) drop on this worker and the registry count stays balanced;
    // on success the guard moves into the thread and into ActiveSession,
    // whose field drop order releases herdr before the slot and the count
    // (R3 P1-6).
    let session_guard = SessionGuard::enter();
    // R10 F4: the WHOLE GuardedRequest bundle (Request + its receive-loop
    // InFlightGuard) travels into the spawned session thread through this
    // recoverable slot. When `handle_stream` returns Ok(()) the serve-request
    // worker no longer owns the guard, so the in-flight count stays held until
    // the serve-attach thread upgrades and drops its GuardedUpgrade. If thread
    // spawn fails the bundle is taken back and a 503 is answered on this
    // worker via `GuardedRequest::handle`.
    let request_slot = Arc::new(Mutex::new(Some(guarded)));
    let session_request = Arc::clone(&request_slot);
    // The closure owns its Client clone; the outer `transport_client` stays
    // available for the spawn-failure refusal below.
    let session_client = transport_client.clone();
    // R8 P2-2/P2-3: the session thread enters the canonical parameterized
    // route template (the worker's thread-local was refined to the concrete
    // address by `handle` and replaced by the template at `handle_stream`
    // entry; thread-locals do not cross `thread::spawn`) and runs the whole
    // session inside the catch_unwind + capture_panic boundary.
    let spawned = std::thread::Builder::new()
        .name("serve-attach".to_owned())
        .spawn(move || {
            run_attach_thread_captured(ATTACH_STREAM_ROUTE, move || {
                let guarded = session_request
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .expect("handle_stream placed the GuardedRequest before spawning");
                let session = ActiveSession {
                    herdr,
                    _slot: slot,
                    _guard: session_guard,
                };
                run_attach_thread(
                    guarded,
                    &session_client,
                    session,
                    &key,
                    selects_main,
                    &address_text,
                    deadline,
                    attach_mode,
                    initial_cols,
                    initial_rows,
                );
            });
        });
    if let Err(error) = spawned {
        eprintln!("serve: no thread for an attach session: {error}");
        if let Some(guarded) = request_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = guarded.handle(|request| {
                route_early_json(
                    request,
                    Some(&transport_client),
                    503,
                    "could not start the observe session",
                )
            });
        }
    }
    Ok(())
}

/// Pure cap predicate for the combined upgrade pipeline: the pre-upgrade
/// prefix drained from tiny_http's upgraded reader plus the relay-leased
/// frozen tail must not exceed `max_pipeline` (production passes
/// [`MAX_PIPELINED_UPGRADE`] == [`MAX_CLIENT_BUF`] = 128 KiB). Uses
/// saturating addition so a pathological length cannot overflow in debug
/// builds; lengths come from bounded reads anyway.
fn combined_pipeline_too_large(
    prefix_len: usize,
    trailing_len: usize,
    max_pipeline: usize,
) -> bool {
    prefix_len.saturating_add(trailing_len) > max_pipeline
}

/// R8 P2-3: panic boundary for the spawned `serve-attach` session thread,
/// mirroring [`super::handle_captured`] on the serve-request worker. The
/// RAII `RequestScope` marks this thread as inside a captured request (so
/// the installed panic hook stores the note but does not forward the raw
/// payload to the previous stderr hook) and attributes records to the
/// canonical parameterized `route`. `catch_unwind` turns a session panic
/// into a redacted `server_error` spool record (status 500) plus one
/// redacted stderr line instead of a silent thread death. The body owns
/// the [`Request`] and [`ActiveSession`], so an unwind drops them in order
/// (the herdr stream, then the capacity slot, then the registry guard).
/// The boundary never re-panics.
fn run_attach_thread_captured<F>(route: &str, body: F)
where
    F: FnOnce(),
{
    let _route_scope = spawn_core::server_error::enter_request_scope(route);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    if let Err(payload) = outcome {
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

/// R12 F5: per-`Sec-WebSocket-Key` deterministic handoff barrier for the
/// `r10_t5` route test. The map is keyed by the exact WebSocket key the
/// spawned `serve-attach` thread receives (the test sends a unique valid
/// 16-byte base64 key), so parallel attach tests using the standard RFC key
/// never share a barrier. Each entry is a bounded two-phase state machine:
///
/// - `entered`: the attach thread reached the point immediately before the
///   explicit `drop(upgraded)` — the ordered 101 was pumped and the prefix
///   drain finished, while the [`super::GuardedUpgrade`] (and its in-flight
///   guard) is still alive. The test waits on this after `handle_route`
///   returns, proving `tracker.count(ID) == 1` deterministically instead of
///   sampling a racy observer thread.
/// - `released`: the test releases the attach thread into `drop(upgraded)`;
///   the test then waits for the in-flight count to reach 0.
///
/// Both sides wait with a 10 s bound: a regression fails the test loudly in
/// 10 s instead of hanging the suite, and the guard's [`Drop`] always marks
/// `released` and wakes the attach thread so a test panic never parks it.
/// Compiled out of production builds entirely.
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

/// RAII handle for an installed [`PREFIX_DRAIN_BARRIERS`] entry. Dropping it
/// removes the map entry and releases any parked attach thread.
#[cfg(test)]
pub(super) struct PrefixDrainBarrierGuard {
    key: String,
    barrier: Arc<PrefixDrainBarrier>,
}

#[cfg(test)]
impl PrefixDrainBarrierGuard {
    /// Test side: block until the serve-attach thread signals it reached the
    /// pre-`drop(upgraded)` point. Returns `false` on the 10 s bound so the
    /// caller can assert loudly instead of hanging.
    pub(super) fn wait_entered(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .barrier
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while !state.entered {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (locked, _) = self
                .barrier
                .cond
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = locked;
        }
        true
    }

    /// Test side: release the attach thread to proceed to `drop(upgraded)`.
    pub(super) fn release(&self) {
        let mut state = self
            .barrier
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.released = true;
        self.barrier.cond.notify_all();
    }
}

#[cfg(test)]
impl Drop for PrefixDrainBarrierGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = PREFIX_DRAIN_BARRIERS.lock() {
            map.remove(&self.key);
        }
        // Panic/early-return safety: never leave the attach thread parked.
        let mut state = self
            .barrier
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.released = true;
        self.barrier.cond.notify_all();
    }
}

/// Install the bounded prefix-drain barrier for `key` (the exact
/// `Sec-WebSocket-Key` header value the attach thread receives). The returned
/// guard must stay alive until the handoff assertions finish.
#[cfg(test)]
pub(super) fn test_install_prefix_drain_barrier(key: &str) -> PrefixDrainBarrierGuard {
    let barrier = Arc::new(PrefixDrainBarrier {
        state: Mutex::new(PrefixDrainBarrierState::default()),
        cond: Condvar::new(),
    });
    PREFIX_DRAIN_BARRIERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.to_owned(), Arc::clone(&barrier));
    PrefixDrainBarrierGuard {
        key: key.to_owned(),
        barrier,
    }
}

/// Attach-thread side of the R12 F5 barrier: signal `entered` at the
/// pre-`drop(upgraded)` point and park until the test releases (bounded to
/// 10 s; a timeout logs and proceeds so the session thread never hangs).
/// No-op when no test installed a barrier for this key.
#[cfg(test)]
fn prefix_drain_barrier_handoff(key: &str) {
    let Some(barrier) = PREFIX_DRAIN_BARRIERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(key)
        .cloned()
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut state = barrier.state.lock().unwrap_or_else(PoisonError::into_inner);
    state.entered = true;
    barrier.cond.notify_all();
    while !state.released {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            eprintln!(
                "serve-attach: R12 prefix-drain barrier release timed out for key {key:?}; proceeding"
            );
            break;
        }
        let (locked, _) = barrier
            .cond
            .wait_timeout(state, remaining)
            .unwrap_or_else(PoisonError::into_inner);
        state = locked;
    }
}

/// R13 F5: outcome of the bounded pipelined-prefix drain. A partial prefix
/// followed by an I/O error is a hard failure: the caller must reset the
/// leased client instead of splicing the incomplete bytes onto the relay
/// tail and entering the session loop.
#[derive(Debug)]
enum PrefixDrainError {
    /// More than `max_pipeline` bytes arrived. The reader was capped at
    /// `max_pipeline + 1`, so the collected length carries the overflow
    /// witness (`len > cap`).
    TooLarge { len: usize, cap: u64 },
    /// The underlying reader failed mid-drain; any collected prefix is
    /// incomplete and must never be spliced into the lease tail.
    Io(io::Error),
}

/// Drain the upgrade prefix from `reader`, bounded to `max_pipeline` bytes.
///
/// Reads through [`io::Read::take`] with a limit of `max_pipeline + 1` so
/// an over-cap prefix is detectable by length while the overflow byte is
/// still collected as a witness. Any read error is surfaced as
/// [`PrefixDrainError::Io`] even when some bytes were already read.
fn drain_upgrade_prefix(
    reader: &mut dyn io::Read,
    max_pipeline: u64,
) -> Result<Vec<u8>, PrefixDrainError> {
    let mut prefix = Vec::new();
    match io::Read::take(reader, max_pipeline + 1).read_to_end(&mut prefix) {
        Ok(_read) if prefix.len() as u64 > max_pipeline => Err(PrefixDrainError::TooLarge {
            len: prefix.len(),
            cap: max_pipeline,
        }),
        Ok(_read) => Ok(prefix),
        Err(error) => Err(PrefixDrainError::Io(error)),
    }
}

/// The spawned `serve-attach` session thread: ordered two-phase upgrade
/// handoff through the relay with a per-handoff CSPRNG grant nonce, bounded
/// pipeline-prefix drain, then the RFC 6455 session loop. The `ActiveSession`
/// owns the herdr stream, the capacity slot and the registry guard and drops
/// them in that order when this function returns (or unwinds).
///
/// R10 F4: the originating [`super::GuardedRequest`] bundle carries the
/// receive-loop in-flight guard into this thread. The 101 upgrade wraps it in
/// [`super::GuardedUpgrade`] (stream field first, guard second); the explicit
/// `drop(upgraded)` immediately after the prefix drain releases tiny_http's
/// upgraded reader/writer and then the count, BEFORE the long-lived
/// `run_session` on the leased relay socket. Every early return drops
/// `upgraded` in the same structural order.
#[allow(clippy::too_many_arguments)]
fn run_attach_thread(
    guarded: super::GuardedRequest,
    transport_client: &super::transport::Client,
    mut session: ActiveSession,
    key: &str,
    selects_main: bool,
    address: &str,
    deadline: StreamDeadline,
    mode: AttachMode,
    initial_cols: u16,
    initial_rows: u16,
) {
    // Bind the principal deadline to the relay connection so the ordered 101
    // pump honours it too; run_session re-checks with fresh clocks before
    // every client flush after the lease.
    transport_client.abort.bound(deadline);

    let accept = websocket_accept(key);
    // R3 P1-1: the relay mints the fresh 128-bit grant nonce; the caller no
    // longer supplies the accept needle. The nonce is the secret marker of
    // the internal grant header the relay's filter strips from the 101.
    let (nonce, done_rx) = match transport_client.abort.begin_upgrade() {
        Ok(pair) => pair,
        Err(UpgradeRefused::Draining) => {
            guarded.handle(|request| {
                let _ = respond_json_error(
                    request,
                    503,
                    "server is draining; reconnect to resume observe",
                );
            });
            return;
        }
        Err(UpgradeRefused::Severed | UpgradeRefused::Missing) => {
            guarded.handle(|request| {
                let _ =
                    respond_json_error(request, 502, "transport could not hand over the client");
            });
            return;
        }
    };

    // The 101 goes through tiny_http (not a hand-written socket write): its
    // ordered writer places it behind any earlier pipelined response and
    // raw_print emits the exact upgrade headers and flushes. `upgrade`
    // extracts the request reader/writer, so the Request Drop no longer
    // synthesizes a 500. The in-flight guard moves into GuardedUpgrade.
    let accept_header = Header::from_bytes("Sec-WebSocket-Accept", accept.as_bytes())
        .expect("the accept value is valid ASCII header bytes");
    let mut response = Response::empty(101).with_header(accept_header);
    if selects_main {
        let protocol_header = Header::from_bytes("Sec-WebSocket-Protocol", WS_SUBPROTOCOL)
            .expect("the static subprotocol is valid header bytes");
        response = response.with_header(protocol_header);
    }
    // The grant marker is added LAST so the wire tail is
    // `…Sec-WebSocket-Protocol…\r\nX-Spawn-Upgrade-Grant: <nonce>\r\n\r\n`;
    // the relay filter strips this exact line (and emits the preceding CRLF)
    // before the block reaches the browser.
    let grant_header = Header::from_bytes("X-Spawn-Upgrade-Grant", nonce.as_bytes())
        .expect("the grant nonce is 32 lowercase hex chars and valid header bytes");
    response = response.with_header(grant_header);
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

    // Drain the ordered prefix held by tiny_http's header BufReader and the
    // bridge kernel until the relay shuts its bridge write side at grant
    // (EOF). Cap at MAX_PIPELINED_UPGRADE+1; more is a desync/abuse. R13 F5:
    // the extracted helper distinguishes overflow from a mid-drain I/O error;
    // either is a hard fail that resets the leased client below.
    let drain = drain_upgrade_prefix(upgraded.stream_mut(), MAX_PIPELINED_UPGRADE);
    // R10 F4: release tiny_http's upgraded SequentialWriter/reader (stream
    // field) and THEN the in-flight guard immediately after the drain, before
    // the pipeline cap checks and the long-lived run_session on the leased
    // socket. Explicit drop keeps the order visible and bounds the count
    // pin to the upgrade handoff.
    //
    // R12 F5: the deterministic test barrier parks this thread at the exact
    // pre-drop point so the route test can assert count==1 without a racy
    // observer, then releases it to perform the drop. Keyed by the unique
    // Sec-WebSocket-Key the test sends; bounded waits + guard Drop make a
    // regression fail loudly instead of hanging. Compiled out in non-test
    // builds; the lookup is a single locked HashMap get.
    #[cfg(test)]
    prefix_drain_barrier_handoff(key);
    drop(upgraded);
    let max_pipeline = usize::try_from(MAX_PIPELINED_UPGRADE).expect("the pipeline cap is 128 KiB");
    // R13 F5: on ANY drain error — overflow OR a partial-prefix I/O failure —
    // reset the leased client and return immediately. The incomplete prefix
    // must never be spliced onto `lease.trailing` or fed to run_session.
    let mut prefix = match drain {
        Ok(prefix) => prefix,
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
    // R3 P1-4: enforce the COMBINED cap before concatenating the relay's
    // frozen client→bridge tail: prefix (tiny_http BufReader + bridge) plus
    // lease.trailing must fit MAX_PIPELINED_UPGRADE (= MAX_CLIENT_BUF).
    // Overflow is a desync/abuse: reset the leased client fail-closed.
    if combined_pipeline_too_large(prefix.len(), lease.trailing.len(), max_pipeline) {
        eprintln!("serve-attach: combined pipeline prefix exceeds {max_pipeline} bytes; resetting");
        reset_with_linger_zero(lease.client);
        return;
    }
    // Byte order: tiny_http BufReader ++ bridge kernel (drained above), then
    // the relay's frozen client→bridge tail, then live reads of the leased
    // socket inside run_session.
    prefix.extend_from_slice(&lease.trailing);

    run_session_with_mode(
        lease.client,
        &mut session.herdr,
        prefix,
        address,
        deadline,
        mode,
        initial_cols,
        initial_rows,
    );
    // `session` (ActiveSession) drops here on every return path: herdr's
    // boundary-safe Drop (finish partial outbound frame, queue ordered
    // CLOSE) runs first, then the AttachSlot release, then the SessionGuard
    // decrement that wait_drained gates on.
}

/// A decoded inbound WebSocket event relevant to the observe session.
#[derive(Debug, PartialEq, Eq)]
enum WsEvent {
    Text(Vec<u8>),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close { code: Option<u16> },
}

/// A protocol violation carrying the RFC close code to answer with.
#[derive(Debug)]
struct WsProtocolError {
    code: u16,
}

impl WsProtocolError {
    const fn new(code: u16) -> Self {
        Self { code }
    }
}

/// One parsed (possibly fragmented) frame before message reassembly.
enum ParsedFrame {
    Text(bool, Vec<u8>),
    Binary(bool, Vec<u8>),
    Continuation(bool, Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<u16>),
}

/// RFC 6455 §7.4.1 close codes a peer may put in a Close frame (the
/// status-only 1004/1005/1006 and the reserved 1015 are not wire codes).
/// 1012 (service restart), 1013 (try again later) and 1014 (bad gateway)
/// are accepted as valid peer codes too.
fn valid_close_code(code: u16) -> bool {
    matches!(
        code,
        1000 | 1001
            | 1002
            | 1003
            | 1007
            | 1008
            | 1009
            | 1010
            | 1011
            | CLOSE_DRAIN
            | CLOSE_TRY_AGAIN
            | CLOSE_BAD_GATEWAY
    ) || (3000..=4999).contains(&code)
}

/// Streaming RFC 6455 decoder for masked client frames.
#[derive(Debug)]
struct WsDecoder {
    buf: Vec<u8>,
    message: Vec<u8>,
    message_opcode: Option<u8>,
}

impl WsDecoder {
    /// Create a decoder primed with bytes already drained from the upgraded
    /// stream and the relay lease tail. A priming buffer over
    /// [`MAX_CLIENT_BUF`] is a 1009 protocol violation rather than an
    /// unbounded initial allocation (the session thread's combined pipeline
    /// cap makes this unreachable in production, but the constructor is
    /// fail-closed on its own).
    fn new(initial: Vec<u8>) -> Result<Self, WsProtocolError> {
        if initial.len() > MAX_CLIENT_BUF {
            return Err(WsProtocolError::new(CLOSE_TOO_BIG));
        }
        Ok(Self {
            buf: initial,
            message: Vec::new(),
            message_opcode: None,
        })
    }

    /// Bytes currently held for frame parsing (the read loop pauses at the
    /// cap until events are parsed and consumed).
    fn buffer_len(&self) -> usize {
        self.buf.len()
    }

    /// R15-3: discard all decoder state after a fatal protocol error. A parse
    /// error is returned BEFORE the offending frame is consumed from `buf`
    /// (the error arm leaves the bad bytes and any trailing garbage in
    /// place); once the abort path has armed the terminal Close the session
    /// must never parse those bytes again, so clearing the buffer, the
    /// in-progress fragmented message and its opcode releases the wedged
    /// state and keeps the abort path one-way.
    fn clear(&mut self) {
        self.buf.clear();
        self.message.clear();
        self.message_opcode = None;
    }

    /// Append freshly read bytes. A buffer that would exceed
    /// [`MAX_CLIENT_BUF`] is a protocol violation answered with 1009: a peer
    /// that trickles an unbounded frame must not grow session memory.
    fn push(&mut self, bytes: &[u8]) -> Result<(), WsProtocolError> {
        if self.buf.len().saturating_add(bytes.len()) > MAX_CLIENT_BUF {
            return Err(WsProtocolError::new(CLOSE_TOO_BIG));
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    /// Return the next complete message/control event, or a protocol error.
    fn next_event(&mut self) -> Result<Option<WsEvent>, WsProtocolError> {
        loop {
            let Some(frame) = self.parse_frame()? else {
                return Ok(None);
            };
            match frame {
                ParsedFrame::Text(fin, payload) => {
                    if self.message_opcode.is_some() {
                        return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                    }
                    if payload.len() > MAX_INBOUND_MESSAGE {
                        return Err(WsProtocolError::new(CLOSE_TOO_BIG));
                    }
                    if fin {
                        self.message_opcode = None;
                        if std::str::from_utf8(&payload).is_err() {
                            return Err(WsProtocolError::new(CLOSE_BAD_UTF8));
                        }
                        return Ok(Some(WsEvent::Text(payload)));
                    }
                    self.message_opcode = Some(OP_TEXT);
                    self.message = payload;
                }
                ParsedFrame::Binary(fin, payload) => {
                    if self.message_opcode.is_some() {
                        return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                    }
                    if payload.len() > MAX_INBOUND_MESSAGE {
                        return Err(WsProtocolError::new(CLOSE_TOO_BIG));
                    }
                    if fin {
                        self.message_opcode = None;
                        return Ok(Some(WsEvent::Binary(payload)));
                    }
                    self.message_opcode = Some(OP_BINARY);
                    self.message = payload;
                }
                ParsedFrame::Continuation(fin, payload) => {
                    let Some(opcode) = self.message_opcode else {
                        return Err(WsProtocolError::new(CLOSE_PROTOCOL));
                    };
                    if self.message.len().saturating_add(payload.len()) > MAX_INBOUND_MESSAGE {
                        return Err(WsProtocolError::new(CLOSE_TOO_BIG));
                    }
                    self.message.extend_from_slice(&payload);
                    if fin {
                        let data = std::mem::take(&mut self.message);
                        self.message_opcode = None;
                        if opcode == OP_TEXT {
                            if std::str::from_utf8(&data).is_err() {
                                return Err(WsProtocolError::new(CLOSE_BAD_UTF8));
                            }
                            return Ok(Some(WsEvent::Text(data)));
                        }
                        return Ok(Some(WsEvent::Binary(data)));
                    }
                }
                ParsedFrame::Ping(payload) => return Ok(Some(WsEvent::Ping(payload))),
                ParsedFrame::Pong(payload) => return Ok(Some(WsEvent::Pong(payload))),
                ParsedFrame::Close(code) => return Ok(Some(WsEvent::Close { code })),
            }
        }
    }

    /// Parse one frame from the front of `buf`, consuming it on success.
    fn parse_frame(&mut self) -> Result<Option<ParsedFrame>, WsProtocolError> {
        if self.buf.len() < 2 {
            return Ok(None);
        }
        let first = self.buf[0];
        let second = self.buf[1];
        let fin = first & 0x80 != 0;
        let opcode = first & 0x0F;
        // No extension is negotiated: any RSV bit is a protocol error (1002).
        if first & 0x70 != 0 {
            return Err(WsProtocolError::new(CLOSE_PROTOCOL));
        }
        let masked = second & 0x80 != 0;
        let length_bits = second & 0x7F;

        let mut header_len = 2_usize;
        let payload_len = if length_bits == 126 {
            if self.buf.len() < 4 {
                return Ok(None);
            }
            header_len = 4;
            let declared = u16::from_be_bytes([self.buf[2], self.buf[3]]);
            // RFC 6455 §5.2: the length MUST use the minimal encoding.
            if declared < 126 {
                return Err(WsProtocolError::new(CLOSE_PROTOCOL));
            }
            usize::from(declared)
        } else if length_bits == 127 {
            if self.buf.len() < 10 {
                return Ok(None);
            }
            header_len = 10;
            let raw = u64::from_be_bytes([
                self.buf[2],
                self.buf[3],
                self.buf[4],
                self.buf[5],
                self.buf[6],
                self.buf[7],
                self.buf[8],
                self.buf[9],
            ]);
            if raw < 65_536 {
                return Err(WsProtocolError::new(CLOSE_PROTOCOL));
            }
            usize::try_from(raw).unwrap_or(usize::MAX)
        } else {
            usize::from(length_bits)
        };

        if payload_len > MAX_INBOUND_FRAME {
            return Err(WsProtocolError::new(CLOSE_TOO_BIG));
        }
        // Client→server frames are always masked (RFC 6455 §5.1).
        if !masked {
            return Err(WsProtocolError::new(CLOSE_PROTOCOL));
        }
        let mask_len = 4_usize;
        let frame_len = header_len + mask_len + payload_len;
        if self.buf.len() < frame_len {
            return Ok(None);
        }
        let mask = [
            self.buf[header_len],
            self.buf[header_len + 1],
            self.buf[header_len + 2],
            self.buf[header_len + 3],
        ];
        let payload_start = header_len + mask_len;
        let mut payload = self.buf[payload_start..payload_start + payload_len].to_vec();
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        self.buf.drain(..frame_len);

        match opcode {
            OP_TEXT => Ok(Some(ParsedFrame::Text(fin, payload))),
            OP_BINARY => Ok(Some(ParsedFrame::Binary(fin, payload))),
            OP_CONTINUATION => Ok(Some(ParsedFrame::Continuation(fin, payload))),
            OP_PING | OP_PONG | OP_CLOSE => {
                // Control frames must be unfragmented and ≤ 125 bytes.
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
                            // The reason is UTF-8 (RFC 6455 §5.5.1); a bad
                            // encoding is a 1007, distinct from a bad code.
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

/// Encode one server→client WebSocket frame (unmasked).
fn encode_frame(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(2 + payload.len() + 8);
    frame.push(if fin { 0x80 } else { 0 } | opcode);
    let length = payload.len();
    match u64::try_from(length) {
        Ok(n) if n <= 125 => {
            frame.push(u8::try_from(n).expect("n <= 125"));
        }
        Ok(n) if u16::try_from(n).is_ok() => {
            frame.push(126);
            frame.extend_from_slice(
                &u16::try_from(n)
                    .expect("the guard proved n fits u16")
                    .to_be_bytes(),
            );
        }
        Ok(n) => {
            frame.push(127);
            frame.extend_from_slice(&n.to_be_bytes());
        }
        Err(_) => {
            // `usize` cannot exceed `u64` on any supported target.
            frame.push(127);
            frame.extend_from_slice(&u64::MAX.to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    frame
}

/// Outcome of a deadline-aware [`WsOut::flush`].
#[derive(Debug)]
enum FlushError {
    /// The session deadline had passed at a loop top before a write (or the
    /// deadline was already expired on entry): the caller resets the client.
    Expired,
    /// The client socket returned a non-`WouldBlock` I/O error.
    Io(io::Error),
}

/// Outbound WebSocket byte queue with partial-write tracking, per-frame
/// boundary records and a hard byte cap.
#[derive(Default)]
struct WsOut {
    bytes: Vec<u8>,
    sent: usize,
    /// Absolute end offset in [`WsOut::bytes`] of each enqueued frame.
    frame_ends: Vec<usize>,
    /// R4 WI-4: after [`WsOut::compact`] resets `sent` to 0, the retained
    /// bytes may start in the MIDDLE of a partially written frame (the
    /// compact drained the already-written prefix up to a mid-frame cursor).
    /// In that state `sent == 0` is NOT a frame boundary, so
    /// [`WsOut::truncate_to_current_frame`] must keep the partial frame's
    /// unsent tail instead of clearing the whole queue and splicing a Close
    /// frame into the middle of a data frame (which would desync the WS
    /// stream and hide the 1009). False whenever the cursor is at a genuine
    /// boundary or the queue is empty/full-cleared.
    mid_frame_at_zero: bool,
}

impl WsOut {
    /// Encode and append one frame. Returns `false` and queues nothing when
    /// the hard [`MAX_OUTBOUND_BYTES`] cap on *unsent* bytes would be
    /// exceeded; the session then disconnects with 1009 instead of stalling.
    fn push_frame(&mut self, opcode: u8, fin: bool, payload: &[u8]) -> bool {
        let frame = encode_frame(opcode, fin, payload);
        if self.pending_bytes().saturating_add(frame.len()) > MAX_OUTBOUND_BYTES {
            return false;
        }
        self.bytes.extend_from_slice(&frame);
        self.frame_ends.push(self.bytes.len());
        true
    }

    fn push_text_json(&mut self, value: &Value) -> bool {
        self.push_frame(OP_TEXT, true, value.to_string().as_bytes())
    }

    /// Cap-gated Close encoder; production terminal closes all go through
    /// the cap-exempt [`WsOut::push_terminal_close`], so this stays for the
    /// boundary/cap unit test.
    #[cfg(test)]
    fn push_close(&mut self, code: u16, reason: &[u8]) -> bool {
        let mut payload = Vec::with_capacity(2 + reason.len().min(123));
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(&close_reason_bytes(reason));
        self.push_frame(OP_CLOSE, true, &payload)
    }

    /// Enqueue a terminal Close frame EXEMPT from the
    /// [`MAX_OUTBOUND_BYTES`] data cap. A terminal close is at most ~129
    /// bytes and must never be suppressed because the queue is already at
    /// the cap behind a stalled client: callers flush it with the
    /// deadline-aware [`WsOut::flush`] and then tear the session down.
    fn push_terminal_close(&mut self, code: u16, reason: &[u8]) {
        let mut payload = Vec::with_capacity(2 + reason.len().min(123));
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(&close_reason_bytes(reason));
        let frame = encode_frame(OP_CLOSE, true, &payload);
        self.bytes.extend_from_slice(&frame);
        self.frame_ends.push(self.bytes.len());
    }

    /// Drop the already-flushed prefix of `bytes` and shift every frame-end
    /// offset by the removed amount, dropping boundaries that fell inside
    /// the removed prefix. The write cursor resets to 0. Called from
    /// [`WsOut::flush`] once at least [`WS_COMPACT_AFTER_SENT`] bytes have
    /// been written or the queue is at its hard cap, so a long-lived
    /// backlogged session cannot retain the byte history of every frame it
    /// ever sent (queue stays ~4.06 MiB).
    fn compact(&mut self) {
        let sent = self.sent;
        if sent == 0 {
            return;
        }
        // Decide boundary status against the PRE-drain offsets: the cursor
        // is at a frame boundary when it has consumed the whole queue or
        // exactly lands on a recorded frame end. A cursor strictly inside a
        // frame means the retained prefix starts mid-frame after the drain.
        let ended_on_boundary =
            sent >= self.bytes.len() || self.frame_ends.binary_search(&sent).is_ok();
        self.bytes.drain(..sent);
        for end in &mut self.frame_ends {
            *end = end.saturating_sub(sent);
        }
        self.frame_ends.retain(|&end| end > 0);
        self.sent = 0;
        // Compute on the RETAINED bytes: a non-empty remainder with the
        // cursor having stopped inside a frame is the mid-frame-at-zero
        // state the truncate path must preserve.
        self.mid_frame_at_zero = !ended_on_boundary && !self.bytes.is_empty();
    }

    /// Compact when the flush progress/cap rule asks for it.
    fn compact_if_needed(&mut self) {
        if self.sent >= WS_COMPACT_AFTER_SENT || self.bytes.len() > MAX_OUTBOUND_BYTES {
            self.compact();
        }
    }

    fn push_pong(&mut self, payload: &[u8]) -> bool {
        self.push_frame(OP_PONG, true, payload)
    }

    fn push_ping(&mut self, payload: &[u8]) -> bool {
        self.push_frame(OP_PING, true, payload)
    }

    /// Send terminal output as one binary message, fragmented at
    /// [`OUT_FRAME_CHUNK`]. Returns `false` if any chunk hit the hard cap;
    /// earlier chunks of the same fragmented message may already be queued.
    fn push_binary_message(&mut self, data: &[u8]) -> bool {
        if data.is_empty() {
            return self.push_frame(OP_BINARY, true, &[]);
        }
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + OUT_FRAME_CHUNK).min(data.len());
            let chunk = &data[offset..end];
            let fin = end == data.len();
            let opcode = if offset == 0 {
                OP_BINARY
            } else {
                OP_CONTINUATION
            };
            if !self.push_frame(opcode, fin, chunk) {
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

    /// Write as much queued data as the non-blocking socket accepts. The
    /// deadline is checked at the top of every loop iteration, immediately
    /// before each `write`; an expired deadline returns
    /// [`FlushError::Expired`] without another write. A `WouldBlock` leaves
    /// the remainder queued (after a compaction pass) and returns the number
    /// of bytes written by this call for stall-progress tracking.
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
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.compact_if_needed();
                    return Ok(written_total);
                }
                Err(error) => return Err(FlushError::Io(error)),
            }
        }
        self.bytes.clear();
        self.sent = 0;
        self.frame_ends.clear();
        self.mid_frame_at_zero = false;
        Ok(written_total)
    }

    /// Truncate the queue at the frame boundary relevant to the write
    /// cursor. When the cursor is exactly on a boundary (including `sent ==
    /// 0` at a genuine frame start — but NOT `sent == 0` after a mid-frame
    /// compaction, recorded by [`WsOut::mid_frame_at_zero`]) the ENTIRE
    /// queue is cleared: a draining session must not send an unsent whole
    /// frame ahead of its terminal Close. When the cursor is strictly inside
    /// a frame, keep that frame's unsent tail (`bytes[sent..end]`, or
    /// `bytes[0..end]` in the compacted mid-frame state) so a partially
    /// written frame is finished by the next flush, and drop every later
    /// whole frame. Called by [`begin_close`] before appending the terminal
    /// Close.
    fn truncate_to_current_frame(&mut self) {
        let at_boundary = if self.sent == 0 {
            !self.mid_frame_at_zero
        } else {
            self.frame_ends.binary_search(&self.sent).is_ok()
        };
        if at_boundary {
            self.bytes.clear();
            self.sent = 0;
            self.frame_ends.clear();
            self.mid_frame_at_zero = false;
            return;
        }
        let end = if self.sent == 0 {
            // Compacted mid-frame state: the first recorded end is the end
            // of the partial frame's retained tail.
            self.frame_ends.first().copied()
        } else {
            self.frame_ends
                .iter()
                .copied()
                .find(|&frame_end| frame_end > self.sent)
        };
        let Some(end) = end else {
            // No boundary beyond the cursor: leave the unsent tail intact.
            return;
        };
        let kept = self.bytes[self.sent..end].to_vec();
        self.bytes = kept;
        self.sent = 0;
        self.frame_ends = vec![self.bytes.len()];
        // The retained bytes are the unsent tail of a frame whose head was
        // already written: cursor zero is again mid-frame for any later
        // truncate/flush accounting.
        self.mid_frame_at_zero = true;
    }
}

/// Bound a close reason to 123 bytes on a UTF-8 boundary; non-UTF-8 reasons
/// become a fixed safe message.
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

/// Parse the only accepted browser message on the historical observe path:
/// exactly `{"type":"ack","bytes":n}` with a non-negative integer `n`.
/// Range validation against pending credit is the caller's.
///
/// Production session handling now goes through [`parse_client_control`]
/// (which also covers interactive input/resize); this strict helper remains
/// for its dedicated unit table.
#[cfg(test)]
fn parse_ack(bytes: &[u8]) -> Option<u64> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let object = value.as_object()?;
    if object.len() != 2 {
        return None;
    }
    if object.get("type")?.as_str() != Some("ack") {
        return None;
    }
    object.get("bytes")?.as_u64()
}

/// State of a close handshake we initiated.
struct CloseDown {
    /// Anchor for the `CLOSE_GRACE` backstop. For a progress-extended
    /// preservation close this is refreshed to the latest successful flush
    /// that wrote bytes (R8 P1-1), so it measures time since the last write
    /// progress rather than since the Close was queued.
    since: Instant,
    /// Whether we still expect the client's close echo before exiting.
    wait_echo: bool,
    /// R8 P1-1: when true, every positive `WsOut::flush` refreshes `since`,
    /// letting a slow but actively draining reader exceed the fixed 2 s
    /// grace without losing queued terminal frames. False for abortive
    /// truncation closes, which keep the strict `CLOSE_GRACE` cap. The
    /// SIGTERM drain latch flips a live preservation close back to false so
    /// process shutdown stays bounded.
    extend_on_progress: bool,
}

/// How [`begin_close`] treats frames already queued in [`WsOut`].
///
/// R7 P1-2: a graceful terminal event from the herdr side (a Herdr
/// `Close` frame or a clean herdr EOF) means every complete frame already
/// queued — including the final `Data("final output")` — is legitimate
/// output the browser must receive BEFORE the 1000 Close, so those paths
/// use [`CloseQueue::PreserveQueued`]. The same preservation applies to a
/// plain client TCP FIN drain (R7 P2-3): the browser may still be draining
/// a large final payload when it half-closes its write side.
///
/// The failure/stall arms (protocol error, backpressure watchdog, overflow,
/// write failure) keep the historical truncation: a partially written frame
/// tail is finished and later whole frames are dropped so the terminal Close
/// is the last coherent frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseQueue {
    /// Keep all complete queued frames; append the terminal Close after them.
    PreserveQueued,
    /// Truncate to the current frame boundary before appending the Close.
    TruncateToCurrentFrame,
}

/// Queue a terminal close frame once. `close_sent`/`closing` are the
/// session's state. With [`CloseQueue::TruncateToCurrentFrame`] the queue is
/// first truncated at the current frame boundary (finish a partially written
/// frame's tail, drop later whole frames); with
/// [`CloseQueue::PreserveQueued`] every already-complete queued frame is
/// retained and the Close is appended after them. The Close goes through the
/// cap-exempt [`WsOut::push_terminal_close`] path so a stalled 4 MiB queue
/// can never suppress the terminal frame.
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
        // R8 P1-1: preservation closes drain a possibly large queued tail and
        // may extend the grace on write progress; truncation/abort closes
        // keep the strict 2 s cap.
        extend_on_progress: queue == CloseQueue::PreserveQueued,
    });
}

/// R8 P1-1: whether the close-grace backstop has elapsed at `now`. The
/// anchor is [`CloseDown::since`]; for progress-extended preservation closes
/// the flush path refreshes it on every positive write, so this measures
/// time since the last write progress (or close initiation when no write has
/// happened yet). Abortive closes never refresh the anchor and fire at the
/// fixed [`CLOSE_GRACE`].
fn close_grace_elapsed(down: &CloseDown, now: Instant) -> bool {
    down.since
        .checked_add(CLOSE_GRACE)
        .is_some_and(|deadline| deadline.saturating_duration_since(now).is_zero())
}

/// R10 F3 (Codex R9 P2): the single exit verdict at every session
/// checkpoint. The principal stream deadline takes precedence over the
/// close-grace backstop: when BOTH have elapsed the session must go through
/// [`expire_session`] (`SO_LINGER=0` RST) instead of an ordinary `drop(client)`
/// (clean FIN), so a deadline-expired socket never lingers with a graceful
/// close. When only the close grace has elapsed the ordinary close exit is
/// correct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseCheckpoint {
    /// Neither bound has fired: continue the loop.
    Continue,
    /// The principal deadline expired (possibly alongside the close grace):
    /// reset with `SO_LINGER=0`.
    ExpirePrincipal,
    /// Only the close-grace backstop elapsed: ordinary close exit.
    CloseGrace,
}

/// Evaluate the loop-top / pre-flush / post-poll checkpoint with FRESH clocks.
/// The principal deadline is checked FIRST so double-expiry routes to
/// [`CloseCheckpoint::ExpirePrincipal`].
fn close_checkpoint(
    deadline: StreamDeadline,
    closing: Option<&CloseDown>,
    clocks: Clocks,
) -> CloseCheckpoint {
    if stream_window(deadline, clocks) == StreamWindow::Expired {
        return CloseCheckpoint::ExpirePrincipal;
    }
    if closing.is_some_and(|down| close_grace_elapsed(down, clocks.monotonic)) {
        return CloseCheckpoint::CloseGrace;
    }
    CloseCheckpoint::Continue
}

/// R8 P1-1: apply the SIGTERM drain latch to an in-flight close. A
/// progress-extended preservation close is converted into a bounded close:
/// write progress no longer moves the grace anchor and the 2 s backstop
/// restarts at the latch instant, so process shutdown still finishes within
/// [`CLOSE_GRACE`].
fn apply_drain_close_latch(down: &mut CloseDown, now: Instant) {
    down.extend_on_progress = false;
    down.since = now;
}

/// R9 P1-1/P2-1: account for one successful [`WsOut::flush`] write against
/// an in-flight close. A positive write renews the close-grace anchor ONLY
/// while the grace has not already elapsed at `flush_now` — a flush that
/// completes after the 2 s backstop expired must not resurrect the session
/// (the loop's pre-flush grace check is the primary bound; this guard keeps
/// the renewal itself honest). Once the flush has drained the whole queue
/// (`out_flushed` == [`WsOut::is_flushed`]), progress extension is disarmed:
/// later writes (e.g. Pong frames queued by a client that keeps pinging
/// after the server Close) must not keep moving the anchor.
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

/// Whether the principal's stream deadline has passed, evaluated against a
/// FRESH clock reading (never a frozen `Instant` captured at session start).
fn deadline_expired(deadline: StreamDeadline) -> bool {
    stream_window(deadline, Clocks::now()) == StreamWindow::Expired
}

/// Shared deadline-expiry teardown for every [`WsOut::flush`] `Expired` arm:
/// detach the herdr stream with a best-effort WIRE_CLOSE and reset the WS
/// socket with `SO_LINGER=0` so no half-written frame reaches the browser.
/// The [`ActiveSession`] drop still runs the blocking tail/Drop fallback after
/// `run_session` returns.
fn expire_session<S: AttachStreamOps>(client: std::net::TcpStream, herdr: &mut S) {
    eprintln!("serve-attach: session deadline expired; resetting client");
    herdr.queue_close();
    let _ = herdr.flush_outbound();
    reset_with_linger_zero(client);
}

/// Poll timeout: the 200 ms tick, shortened by the principal deadline (its
/// remaining window is recomputed from fresh clocks on every tick) and the
/// close grace.
fn poll_timeout(deadline: StreamDeadline, closing: Option<&CloseDown>, now: Instant) -> Timespec {
    let mut wait = Duration::from_millis(TICK_MILLIS);
    match stream_window(deadline, Clocks::now()) {
        StreamWindow::Unbounded => {}
        StreamWindow::Remaining(remaining) => wait = wait.min(remaining),
        StreamWindow::Expired => wait = Duration::ZERO,
    }
    if let Some(down) = closing {
        let grace_end = down.since.checked_add(CLOSE_GRACE).unwrap_or(down.since);
        wait = wait.min(grace_end.saturating_duration_since(now));
    }
    Timespec::try_from(wait).expect("a poll wait of at most 200 ms fits Timespec")
}

/// Close the client with `SO_LINGER=0`: unflushed bytes are dropped and the
/// connection is reset, used when the principal deadline expires.
fn reset_with_linger_zero(client: std::net::TcpStream) {
    let _ = sockopt::set_socket_linger(&client, Some(Duration::ZERO));
    drop(client);
}

/// Update the zero-write-progress stall anchor after a flush attempt.
fn note_write_progress(written: usize, pending: usize, since: &mut Option<Instant>, now: Instant) {
    if pending == 0 {
        *since = None;
    } else if written > 0 || since.is_none() {
        // Any write progress restarts the 30 s window; a zero-write flush
        // with no anchor yet starts it.
        *since = Some(now);
    }
}

/// R6 P2-2/P2-3: compute the `poll` interest masks for one session
/// iteration as a pure function so the mask matrix is table-tested without
/// sockets.
///
/// * The CLIENT fd always stays in the fd set. Its `IN` interest is dropped
///   once the client has half-closed its write side (`client_read_eof`; a
///   FIN after which no more request bytes can arrive), while `OUT` is
///   requested whenever the browser-facing WS queue has pending bytes.
/// * The HERDR fd is only pushed when it has at least one interest. Its `IN`
///   (pull more terminal frames) is gated on the same conditions as the pull
///   block — no close in flight, the herdr stream not at EOF, and the
///   browser queue below [`OUTPUT_HIGH_WATER`] (backpressure) — and its
///   `OUT` is requested whenever a close/credit frame is queued for the
///   herdr socket. A dead herdr is never polled.
///
/// `client_out_bytes` is `WsOut::pending_bytes()` and drives both the
/// client `OUT` arm (`> 0`) and the herdr `IN` backpressure arm
/// (`< OUTPUT_HIGH_WATER`).
/// Client-side read readiness state for [`session_poll_interest`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ClientReadPoll {
    /// Client write side is open (or post-abort receive drain is still under
    /// [`MAX_ABORT_DRAIN_BYTES`]), so client `IN` stays requested.
    #[default]
    Active,
    /// Client write side reached EOF (TCP FIN seen).
    Eof,
    /// R16-1: post-abort discard drain hit [`MAX_ABORT_DRAIN_BYTES`]; `IN`
    /// interest is dropped while `OUT` keeps draining any queued Close tail.
    AbortDrainCapped,
}

/// Herdr upstream stream lifecycle for [`session_poll_interest`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum HerdrLinkPoll {
    /// Herdr stream is open and readable.
    #[default]
    Live,
    /// Herdr attach stream observed clean EOF (no more `IN`).
    Eof,
    /// Herdr outbound socket failed and the side is detached (never polled).
    Dead,
}

/// Inputs to [`session_poll_interest`], grouped so the pure mask matrix stays
/// table-testable without a long bool parameter list.
#[derive(Debug, Clone, Copy, Default)]
struct SessionPollState {
    client_read: ClientReadPoll,
    /// [`WsOut::pending_bytes`] at the top of the iteration.
    client_out_bytes: usize,
    /// A WS close has been sent (our own or an echoed client close).
    close_sent: bool,
    herdr_link: HerdrLinkPoll,
    /// A CLOSE/credit frame is queued for the herdr socket.
    herdr_outbound_pending: bool,
}

/// Compute the poll interest masks for one session iteration (R6 P2-2/P2-3).
///
/// Returns `(client_events, herdr_events, push_herdr)`:
///
/// * the client fd carries `IN` unless the client already half-closed its
///   write side OR the R16-1 post-abort discard drain hit its 1 MiB cap
///   (after a fatal protocol error the decode direction is dead but the
///   receive queue is still drained via `drain_aborted_client` while `IN`
///   stays active, so unread bytes and the peer FIN are consumed before the
///   orderly FIN close — preventing a Linux RST that would wipe the
///   terminal Close tail); it carries `OUT` whenever the browser queue has
///   pending bytes (the terminal Close tail must keep draining in all cases);
/// * the herdr fd carries `IN` only while no close is in flight, the stream
///   is live (not EOF/dead), and the browser queue is below
///   [`OUTPUT_HIGH_WATER`] (backpressure) — and its `OUT` is requested
///   whenever a close/credit frame is queued for the herdr socket. A dead
///   herdr is never polled.
fn session_poll_interest(state: SessionPollState) -> (PollFlags, PollFlags, bool) {
    let SessionPollState {
        client_read,
        client_out_bytes,
        close_sent,
        herdr_link,
        herdr_outbound_pending,
    } = state;
    let client_events = (if client_read == ClientReadPoll::Active {
        PollFlags::IN
    } else {
        PollFlags::empty()
    }) | if client_out_bytes > 0 {
        PollFlags::OUT
    } else {
        PollFlags::empty()
    };
    let herdr_in =
        !close_sent && herdr_link == HerdrLinkPoll::Live && client_out_bytes < OUTPUT_HIGH_WATER;
    let herdr_events = if herdr_link == HerdrLinkPoll::Dead {
        PollFlags::empty()
    } else {
        (if herdr_in {
            PollFlags::IN
        } else {
            PollFlags::empty()
        }) | if herdr_outbound_pending {
            PollFlags::OUT
        } else {
            PollFlags::empty()
        }
    };
    let push_herdr = !herdr_events.is_empty();
    (client_events, herdr_events, push_herdr)
}

/// R13 F4: the mutable session state touched while draining decoded client
/// events and running the cap-aware client read turn. Bundling the mutable
/// references lets the read loop drain ALL complete decoder events
/// immediately after every chunk (and once before the first live read)
/// without duplicating the event match or holding overlapping borrows.
struct ClientEventCtx<'a, S: AttachStreamOps> {
    out: &'a mut WsOut,
    herdr: &'a mut S,
    close_sent: &'a mut bool,
    closing: &'a mut Option<CloseDown>,
    client_echoed_close: &'a mut bool,
    pending_ack: &'a mut u64,
    ack_stall_since: &'a mut Option<Instant>,
    protocol_failure: &'a mut Option<WsProtocolError>,
    herdr_dead: &'a mut bool,
    /// Session mode governing which browser text frames are legal.
    mode: AttachMode,
}

impl<S: AttachStreamOps> ClientEventCtx<'_, S> {
    /// Handle one decoded inbound event. Returns `true` when a protocol
    /// failure was recorded (the caller must stop the read/drain turn and
    /// run the terminal close path).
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
                        let credit = u32::try_from(ack).expect("guard proved u32");
                        self.herdr.queue_credit(credit);
                        // A valid ack is progress: restart the ack stall
                        // window, or clear it once fully acked.
                        *self.ack_stall_since = if *self.pending_ack == 0 {
                            None
                        } else {
                            Some(Instant::now())
                        };
                    }
                    Ok(ClientControl::Input(text)) => {
                        // The parser only accepts input in Interactive mode and
                        // has bounded the UTF-8 payload; forward the raw bytes
                        // to the local herdr channel or the remote gateway relay.
                        self.herdr.queue_input(text.as_bytes());
                    }
                    Ok(ClientControl::Resize { cols, rows }) => {
                        self.herdr.queue_resize(cols, rows);
                    }
                    _ => {
                        // Malformed/unknown frame, an out-of-range ack, or an
                        // input/resize frame on an Observe ticket: strict 1008
                        // policy close (the contract keeps observe sessions
                        // read-only at the WS layer as well as the upstream).
                        self.herdr.queue_close();
                        begin_close(
                            self.out,
                            self.close_sent,
                            self.closing,
                            CLOSE_POLICY,
                            b"unsupported or invalid attach control frame",
                            Instant::now(),
                            CloseQueue::TruncateToCurrentFrame,
                        );
                    }
                }
            }
            WsEvent::Binary(_) => {
                if !*self.close_sent {
                    self.herdr.queue_close();
                    begin_close(
                        self.out,
                        self.close_sent,
                        self.closing,
                        CLOSE_POLICY,
                        b"binary frames are not accepted on the attach session",
                        Instant::now(),
                        CloseQueue::TruncateToCurrentFrame,
                    );
                }
            }
            WsEvent::Ping(payload) => {
                // R9 P1-1: after the terminal Close is queued we must not
                // answer further client Pings. A Pong queued here would be a
                // positive flush write that (under the R8 renewal rule) kept
                // moving the close-grace anchor indefinitely while a client
                // spammed Pings and never echoed the Close. Post-Close Pings
                // are discarded, mirroring the Text arm's `close_sent` gate.
                if *self.close_sent {
                    return false;
                }
                if !self.out.push_pong(&payload) {
                    *self.protocol_failure = Some(WsProtocolError::new(CLOSE_TOO_BIG));
                    return true;
                }
            }
            WsEvent::Pong(_) => {}
            WsEvent::Close { code } => {
                *self.client_echoed_close = true;
                self.herdr.queue_close();
                if !*self.close_sent {
                    *self.close_sent = true;
                    // Echo the client's close code with no reason; the
                    // terminal frame is cap-exempt so a backed-up queue
                    // cannot swallow the handshake echo.
                    self.out
                        .push_terminal_close(code.unwrap_or(CLOSE_NORMAL), &[]);
                    *self.closing = Some(CloseDown {
                        since: Instant::now(),
                        wait_echo: false,
                        // R8 P1-1: the browser's own Close echo is appended
                        // behind already-queued output frames; an actively
                        // draining slow reader may extend the grace until
                        // they flush.
                        extend_on_progress: true,
                    });
                }
            }
        }
        self.protocol_failure.is_some()
    }

    /// Drain every complete event currently held by `decoder`. Returns
    /// `true` if a protocol failure was recorded (including a decoder parse
    /// error); the caller must break its read loop and take the failure
    /// close path.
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

    /// R6 P2-3 / R13 F4: the client's write side reached EOF (Ok(0) read).
    /// Mark the half-close, detach the herdr direction with a queued CLOSE
    /// and best-effort flush it now; the decoder drain still runs over bytes
    /// read in the same batch (a WS Close may be piggy-backed on the FIN).
    fn on_client_half_close(&mut self) {
        self.herdr.queue_close();
        if !*self.herdr_dead && self.herdr.flush_outbound().is_err() {
            eprintln!("serve-attach: herdr outbound flush on client half-close failed");
            *self.herdr_dead = true;
        }
    }
}

/// Run one passive observe session until the client or herdr side ends it.
///
/// Retained as the historical entry point for the existing session tests;
/// production uses [`run_session_with_mode`] with the ticket-bound mode and
/// the browser's initial grid hint.
#[cfg(test)]
fn run_session<S: AttachStreamOps>(
    client: std::net::TcpStream,
    herdr: &mut S,
    trailing: Vec<u8>,
    address: &str,
    deadline: StreamDeadline,
) {
    run_session_with_mode(
        client,
        herdr,
        trailing,
        address,
        deadline,
        AttachMode::Observe,
        DEFAULT_COLS,
        DEFAULT_ROWS,
    );
}

/// Run one attach session (observe or native interactive) until the client or
/// herdr side ends it.
#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments)] // socket + upstream + grid/mode describe one session
fn run_session_with_mode<S: AttachStreamOps>(
    mut client: std::net::TcpStream,
    herdr: &mut S,
    trailing: Vec<u8>,
    address: &str,
    deadline: StreamDeadline,
    mode: AttachMode,
    initial_cols: u16,
    initial_rows: u16,
) {
    // `trailing` is the combined pre-upgrade prefix plus the relay's leased
    // trailing bytes; `run_attach_thread` enforces their sum <=
    // MAX_CLIENT_BUF before reaching here, so the constructor cap is
    // unreachable in production — but handle it fail-closed regardless.
    let mut decoder = match WsDecoder::new(trailing) {
        Ok(decoder) => decoder,
        Err(error) => {
            eprintln!("serve-attach: initial pipeline exceeds decoder cap: {error:?}");
            reset_with_linger_zero(client);
            return;
        }
    };
    let mut out = WsOut::default();
    let mut read_chunk = [0_u8; CLIENT_READ_CHUNK];
    // Bytes forwarded to the browser but not yet acknowledged.
    let mut pending_ack: u64 = 0;
    let mut ready_sent = false;
    // Grid reported in the ready/size frames. Interactive sessions start from
    // the browser-computed full-viewport hint and track upstream RESIZE
    // frames; observe sessions are driven by the core's real grid.
    let mut grid_cols = initial_cols;
    let mut grid_rows = initial_rows;
    let mut closing: Option<CloseDown> = None;
    let mut close_sent = false;
    let mut client_echoed_close = false;
    let mut drain_started = false;
    // R6 P2-3: the real client half-closed its WRITE side (TCP FIN toward
    // the relay/session). The client may still read our echo/Close, so the
    // session drains the browser-facing tail instead of returning at once.
    let mut client_read_eof = false;
    // R15-3: a fatal client WS parse error has armed the terminal close.
    // The client decode/live-read block is skipped for every later iteration
    // (`client_protocol_aborted` latch); the R16-1 teardown below instead
    // drains the unread kernel receive queue to EOF before the orderly exit
    // so a Linux RST cannot wipe the flushed Close tail.
    let mut client_protocol_aborted = false;
    // R16-1: once the terminal Close tail is flushed after an abort, shut the
    // client WRITE side down once (queues our TCP FIN immediately behind the
    // Close bytes), then discard remaining client bytes via
    // `drain_aborted_client` until the peer FIN (`client_read_eof`) or the
    // 1 MiB cap (`client_abort_drain_capped`).
    let mut client_write_shutdown = false;
    let mut abort_drained_bytes: usize = 0;
    let mut client_abort_drain_capped = false;
    // Stall watchdogs (P1-3): anchors for the two 30 s no-progress windows.
    let mut ack_stall_since: Option<Instant> = None;
    let mut write_stall_since: Option<Instant> = None;
    let mut protocol_failure: Option<WsProtocolError> = None;
    let mut last_ws_activity = Instant::now();
    // R5 P2-2: once the herdr outbound socket fails, stop polling/flushing/
    // pulling it and drive an ordered 1011 close to the browser instead of
    // returning immediately and dropping the queued WS tail/close frame.
    let mut herdr_dead = false;

    loop {
        let now = Instant::now();

        // SIGTERM latch: detach herdr and ask the browser to reconnect.
        if !drain_started && draining() {
            drain_started = true;
            herdr.queue_close();
            // begin_close performs the boundary truncation itself and is a
            // no-op when a terminal close is already queued; in that case we
            // must NOT truncate (or otherwise touch) the existing close.
            if !close_sent {
                begin_close(
                    &mut out,
                    &mut close_sent,
                    &mut closing,
                    CLOSE_DRAIN,
                    b"server draining",
                    now,
                    CloseQueue::TruncateToCurrentFrame,
                );
            } else if let Some(down) = closing.as_mut()
                && down.extend_on_progress
            {
                // R8 P1-1: shutdown is a hard bounded teardown even when a
                // preservation close was still draining a slow reader: stop
                // extending the grace on write progress and restart the 2 s
                // backstop from this latch.
                apply_drain_close_latch(down, now);
            }
        }

        // Stall watchdogs: an outstanding ack with no valid ack for 30 s, or
        // queued outbound bytes with zero flush write progress for 30 s, ends
        // the session with 1011 rather than stalling forever.
        if !close_sent {
            if pending_ack > 0 {
                let since = ack_stall_since.get_or_insert(now);
                if now.duration_since(*since) >= STALL_TIMEOUT {
                    eprintln!("serve-attach: ack stall for {STALL_TIMEOUT:?}; closing 1011");
                    herdr.queue_close();
                    begin_close(
                        &mut out,
                        &mut close_sent,
                        &mut closing,
                        CLOSE_INTERNAL,
                        b"observe ack stall",
                        now,
                        CloseQueue::TruncateToCurrentFrame,
                    );
                }
            } else {
                ack_stall_since = None;
            }
            if !close_sent && out.pending_bytes() > 0 {
                let since = write_stall_since.get_or_insert(now);
                if now.duration_since(*since) >= STALL_TIMEOUT {
                    eprintln!("serve-attach: write stall for {STALL_TIMEOUT:?}; closing 1011");
                    herdr.queue_close();
                    begin_close(
                        &mut out,
                        &mut close_sent,
                        &mut closing,
                        CLOSE_INTERNAL,
                        b"observe write stall",
                        now,
                        CloseQueue::TruncateToCurrentFrame,
                    );
                }
            } else if out.pending_bytes() == 0 {
                write_stall_since = None;
            }
        }
        if !close_sent
            && !client_read_eof
            && !client_protocol_aborted
            && out.is_flushed()
            && now.duration_since(last_ws_activity) >= WS_PING_INTERVAL
        {
            let _ = out.push_ping(&[]);
            last_ws_activity = now;
        }

        // Push queued outbound bytes before waiting. `WsOut::flush` checks
        // the deadline at every loop top immediately before a write and
        // returns FlushError::Expired; the teardown detaches herdr and
        // resets the socket with linger zero.
        // R9 P1-1/P2-1: bound a closing session against a grace that
        // expired while the previous poll/flush cycle ran. Checked with a
        // FRESH clock immediately before every flush so a post-expiry flush
        // (including Pong bytes queued by post-Close client Pings) can
        // neither write nor renew the anchor.
        // R10 F3: the unified checkpoint gives the principal deadline
        // precedence over the close grace (double expiry -> expire_session
        // with SO_LINGER=0 RST, not an ordinary clean drop).
        match close_checkpoint(deadline, closing.as_ref(), Clocks::now()) {
            CloseCheckpoint::ExpirePrincipal => {
                expire_session(client, herdr);
                return;
            }
            CloseCheckpoint::CloseGrace => return,
            CloseCheckpoint::Continue => {}
        }
        match out.flush(&mut client, deadline) {
            Ok(written) => {
                let flush_now = Instant::now();
                if written > 0 {
                    last_ws_activity = flush_now;
                }
                note_write_progress(
                    written,
                    out.pending_bytes(),
                    &mut write_stall_since,
                    flush_now,
                );
                // R8 P1-1 / R9 P1-1: progress-anchor renewal goes through the
                // pure helper, which refuses to renew after grace expiry and
                // disarms extension once the queue is fully drained.
                if let Some(down) = closing.as_mut() {
                    note_close_write_progress(down, written, out.is_flushed(), flush_now);
                }
            }
            Err(FlushError::Expired) => {
                expire_session(client, herdr);
                return;
            }
            Err(FlushError::Io(error)) => {
                eprintln!("serve-attach: websocket write: {error}");
                return;
            }
        }
        if !herdr_dead && let Err(error) = herdr.flush_outbound() {
            // R5 P2-2: a failed herdr outbound write must not abort the
            // session mid-queue. Mark the side dead, detach it, and arm
            // an ordered 1011 close (unless a close is already in
            // flight); the loop keeps flushing `out` so the partial
            // tail and the close frame reach the browser before exit.
            eprintln!("serve-attach: herdr outbound write: {error}");
            herdr_dead = true;
            herdr.queue_close();
            if closing.is_none() {
                begin_close(
                    &mut out,
                    &mut close_sent,
                    &mut closing,
                    CLOSE_INTERNAL,
                    b"herdr outbound write failed",
                    Instant::now(),
                    CloseQueue::TruncateToCurrentFrame,
                );
            }
        }

        // A close we initiated ends once its frame is flushed and the echo
        // arrived (or the grace expires); a client-initiated close with no
        // wait exits as soon as our echo is flushed. The grace/principal
        // verdict is evaluated against a FRESH clock (R8 P1-1; R10 F3 adds
        // principal precedence so double expiry resets with linger zero).
        match close_checkpoint(deadline, closing.as_ref(), Clocks::now()) {
            CloseCheckpoint::ExpirePrincipal => {
                expire_session(client, herdr);
                return;
            }
            CloseCheckpoint::CloseGrace => return,
            CloseCheckpoint::Continue => {
                if let Some(down) = closing.as_ref()
                    && out.is_flushed()
                    && (!down.wait_echo || client_echoed_close)
                {
                    if !client_protocol_aborted {
                        return;
                    }
                    // R16-1 (Codex CR R14 sole P2): fatal-abort orderly
                    // teardown. The terminal Close — the fresh 1002 or the
                    // preserved in-flight 1000 — is fully flushed. Queue our
                    // TCP FIN immediately behind it, then discard the aborted
                    // client's unread receive queue to EOF (or the 1 MiB cap)
                    // so the final `drop(client)` is a clean FIN close rather
                    // than a Linux RST that could wipe the Close tail still in
                    // the peer's receive buffer.
                    if !client_write_shutdown {
                        let _ = client.shutdown(std::net::Shutdown::Write);
                        client_write_shutdown = true;
                    }
                    if !client_read_eof && !client_abort_drain_capped {
                        match drain_aborted_client(
                            &mut client,
                            &mut read_chunk,
                            &mut abort_drained_bytes,
                        ) {
                            AbortDrain::Eof => client_read_eof = true,
                            AbortDrain::Capped => client_abort_drain_capped = true,
                            AbortDrain::Pending => {}
                        }
                    }
                    if client_read_eof || client_abort_drain_capped {
                        return;
                    }
                    // Drain still pending (WouldBlock or a full scratch
                    // slice): fall through to `poll()` with client IN active;
                    // the post-poll abort-drain arm consumes the rest. Wall
                    // time is bounded by the 2 s CLOSE_GRACE and the principal
                    // deadline via `poll_timeout`/checkpoints.
                }
            }
        }

        // R6 P2-2/P2-3: interest masks come from the pure table-tested
        // helper. The client fd is always polled; the herdr fd is omitted
        // entirely when dead or when it has no interest (a closing/EOF/
        // backpressured herdr with no outbound frame would otherwise wake
        // every 200 ms tick with a meaningless IN).
        let client_read = if client_read_eof {
            ClientReadPoll::Eof
        } else if client_abort_drain_capped {
            ClientReadPoll::AbortDrainCapped
        } else {
            ClientReadPoll::Active
        };
        let herdr_link = if herdr_dead {
            HerdrLinkPoll::Dead
        } else if herdr.eof() {
            HerdrLinkPoll::Eof
        } else {
            HerdrLinkPoll::Live
        };
        let (client_events, herdr_events, push_herdr) = session_poll_interest(SessionPollState {
            client_read,
            client_out_bytes: out.pending_bytes(),
            close_sent,
            herdr_link,
            herdr_outbound_pending: herdr.outbound_pending(),
        });

        // Scope the PollFd borrows so the streams can be read mutably after.
        let revents = {
            let mut fds = vec![PollFd::new(&client, client_events)];
            if push_herdr {
                fds.push(PollFd::new(herdr, herdr_events));
            }
            // R9 P2-1: the close-grace remaining window must be computed
            // from a FRESH clock at the poll call, not the loop-entry `now`
            // captured before the top-of-loop flush and herdr drain.
            let timeout = poll_timeout(deadline, closing.as_ref(), Instant::now());
            match poll(&mut fds[..], Some(&timeout)) {
                Ok(_) => Ok((fds[0].revents(), fds.get(1).map(PollFd::revents))),
                Err(error) => Err(error),
            }
        };
        let (client_rev, _herdr_rev) = match revents {
            Ok(revents) => revents,
            Err(Errno::INTR) => continue,
            Err(error) => {
                eprintln!("serve-attach: poll: {error}");
                return;
            }
        };

        // Service writability immediately after the wait; the deadline is
        // re-checked inside the flush loop against a fresh clock.
        // R9 P1-1/P2-1: the poll wait (up to TICK_MILLIS, or the close
        // grace remainder) may have crossed CLOSE_GRACE; re-check with a
        // fresh clock before this flush so a post-expiry tail/Pong write
        // cannot slip through and renew the anchor.
        // R10 F3: unified verdict with principal-deadline precedence.
        match close_checkpoint(deadline, closing.as_ref(), Clocks::now()) {
            CloseCheckpoint::ExpirePrincipal => {
                expire_session(client, herdr);
                return;
            }
            CloseCheckpoint::CloseGrace => return,
            CloseCheckpoint::Continue => {}
        }
        match out.flush(&mut client, deadline) {
            Ok(written) => {
                let flush_now = Instant::now();
                if written > 0 {
                    last_ws_activity = flush_now;
                }
                note_write_progress(
                    written,
                    out.pending_bytes(),
                    &mut write_stall_since,
                    flush_now,
                );
                // R8 P1-1 / R9 P1-1: same helper-governed renewal as the
                // loop-top flush (expiry guard + drain disarm).
                if let Some(down) = closing.as_mut() {
                    note_close_write_progress(down, written, out.is_flushed(), flush_now);
                }
            }
            Err(FlushError::Expired) => {
                expire_session(client, herdr);
                return;
            }
            Err(FlushError::Io(error)) => {
                eprintln!("serve-attach: websocket write after poll: {error}");
                return;
            }
        }
        if !herdr_dead && let Err(error) = herdr.flush_outbound() {
            // R5 P2-2: same dead-side handling as the loop-top arm:
            // keep draining `out` through the ordered close instead of
            // returning with queued browser bytes stranded.
            eprintln!("serve-attach: herdr outbound write after poll: {error}");
            herdr_dead = true;
            herdr.queue_close();
            if closing.is_none() {
                begin_close(
                    &mut out,
                    &mut close_sent,
                    &mut closing,
                    CLOSE_INTERNAL,
                    b"herdr outbound write failed",
                    Instant::now(),
                    CloseQueue::TruncateToCurrentFrame,
                );
            }
        }

        // R13 F4: bundle the session state touched by event handling so the
        // decoder is drained BEFORE the first live read and immediately after
        // every read chunk. The previous shape read up to 16 KiB into the
        // decoder first and only then drained events; a legal prefix near
        // MAX_CLIENT_BUF (e.g. ~1040 masked 120-byte Pings = 131040 bytes,
        // leaving 32 bytes) left no room for the next valid frame, so
        // `decoder.push` tripped the 128 KiB cap and the session answered
        // 1009 even though every frame was well-formed and the control
        // frames should have been answered.
        // R15-3: the whole client decode/live-read/final-sweep turn is one
        // abortable region. After a fatal parse error the failure block below
        // flips `client_protocol_aborted`; on every later iteration this
        // region is skipped (and the poll mask drops client IN), so the
        // wedged decoder and the unread client socket are never touched again.
        if !client_protocol_aborted {
            let mut event_ctx = ClientEventCtx {
                out: &mut out,
                herdr,
                close_sent: &mut close_sent,
                closing: &mut closing,
                client_echoed_close: &mut client_echoed_close,
                pending_ack: &mut pending_ack,
                ack_stall_since: &mut ack_stall_since,
                protocol_failure: &mut protocol_failure,
                herdr_dead: &mut herdr_dead,
                mode,
            };

            // 1) Drain every complete event already buffered (the upgrade prefix
            // / leased trailing bytes) BEFORE issuing any live read.
            let mut turn_failed = event_ctx.drain(&mut decoder);

            // 2) Cap-aware live read turn. Each read length is bounded by the
            // decoder's remaining capacity; the per-turn byte budget
            // (MAX_CLIENT_BUF) makes a continuous control-frame stream yield to
            // the outer deadline / draining latch / flush / herdr poll.
            let mut bytes_read_this_turn: usize = 0;
            if !turn_failed
                && !client_read_eof
                && client_rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
            {
                'read_turn: loop {
                    if event_ctx.protocol_failure.is_some() {
                        turn_failed = true;
                        break;
                    }
                    let remaining = MAX_CLIENT_BUF.saturating_sub(decoder.buffer_len());
                    if remaining == 0 {
                        // The pre-read and per-chunk drains reclaim decoder space
                        // after every complete event; reaching zero here means a
                        // single event exceeds the cap or the decoder is wedged —
                        // fail 1009 instead of overflowing the buffer. This is
                        // DISTINCT from the per-turn budget yield below: the
                        // decoder cap is a protocol violation, the turn budget is
                        // a scheduling yield.
                        *event_ctx.protocol_failure = Some(WsProtocolError::new(CLOSE_TOO_BIG));
                        turn_failed = true;
                        break;
                    }
                    // R14 M4: the per-turn byte budget is checked BEFORE the read
                    // and included in the requested length. A turn that has spent
                    // its 128 KiB budget yields cleanly here even though the
                    // decoder still has capacity; without this bound a final
                    // near-cap short-read accumulation could request a full
                    // 16 KiB chunk and overshoot the turn total by up to
                    // `CLIENT_READ_CHUNK - 1`.
                    let turn_remaining = MAX_CLIENT_BUF.saturating_sub(bytes_read_this_turn);
                    if turn_remaining == 0 {
                        break 'read_turn;
                    }
                    let read_len = turn_read_len(remaining, bytes_read_this_turn, read_chunk.len());
                    match client.read(&mut read_chunk[..read_len]) {
                        Ok(0) => {
                            // First FIN: mark the half-close, detach the herdr
                            // direction with a queued CLOSE and best-effort flush
                            // it now. We do NOT return here: the drain sweep
                            // below still processes a WS Close frame piggy-backed
                            // on the FIN, and the half-close tail block flushes
                            // the echo before exit.
                            client_read_eof = true;
                            event_ctx.on_client_half_close();
                            break;
                        }
                        Ok(read) => {
                            bytes_read_this_turn += read;
                            if let Err(error) = decoder.push(&read_chunk[..read]) {
                                *event_ctx.protocol_failure = Some(error);
                                turn_failed = true;
                                break;
                            }
                            // Drain ALL complete events before reading again:
                            // answer Pings / act on Close / reclaim decoder
                            // capacity immediately.
                            if event_ctx.drain(&mut decoder) {
                                turn_failed = true;
                                break;
                            }
                            if bytes_read_this_turn >= MAX_CLIENT_BUF {
                                break 'read_turn;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            eprintln!("serve-attach: client read: {error}");
                            return;
                        }
                    }
                }
            }

            if bytes_read_this_turn > 0 {
                last_ws_activity = Instant::now();
            }

            // 3) Final sweep for any complete event completed after the last
            // drain (each push already drains; this also covers the budget-break
            // and zero-new-read paths). The drain's protocol-failure side effect
            // (`*protocol_failure = Some(error)`) is what the terminal path
            // consumes; the R14 dead `turn_failed = true` store was rejected by
            // the Rust 1.95 `unused_assignments` lint in CI (R15-1).
            if !turn_failed {
                let _ = event_ctx.drain(&mut decoder);
            }
            // `event_ctx`'s mutable borrows of the session locals end at this
            // last use (NLL); the terminal close path below takes those locals
            // directly. An explicit `drop(event_ctx)` is a no-op (the context
            // holds only references) and is rejected by clippy::drop_non_drop.
        } else if !client_read_eof
            && !client_abort_drain_capped
            && client_rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
        {
            // R16-1 (Codex CR R14 sole P2): after a fatal abort the decode
            // region is dead, but the kernel receive queue may still hold
            // unread malformed bytes and/or the peer FIN — especially when
            // the bad input spans multiple 16 KiB reads or arrives without an
            // immediate FIN. Discard them straight into the scratch (never the
            // decoder) so the eventual socket drop is an orderly FIN close
            // instead of a Linux RST that could wipe the flushed Close tail.
            // This arm runs even while `out` is still flushing the terminal
            // frame; `poll` level-triggering plus the 200 ms tick keeps it
            // busy-spin-free and the CLOSE_GRACE/deadline bounds wall time.
            match drain_aborted_client(&mut client, &mut read_chunk, &mut abort_drained_bytes) {
                AbortDrain::Eof => client_read_eof = true,
                AbortDrain::Capped => client_abort_drain_capped = true,
                AbortDrain::Pending => {}
            }
        } // R16-1: end of the post-poll post-abort receive drain arm.

        if let Some(error) = protocol_failure.take() {
            // R15-3: arm the one-way client abort before the close machinery:
            // skip all further client decoding/reads (the guard above plus the
            // poll mask) and discard the decoder's unconsumed bad frame and
            // any trailing garbage (a parse error is returned before the frame
            // is consumed from `buf`).
            client_protocol_aborted = true;
            decoder.clear();
            herdr.queue_close();
            begin_close(
                &mut out,
                &mut close_sent,
                &mut closing,
                error.code,
                b"websocket protocol error",
                Instant::now(),
                CloseQueue::TruncateToCurrentFrame,
            );
            // A fresh protocol-error close has `wait_echo = true` armed by
            // begin_close; but malformed bytes can also arrive AFTER a Close
            // was already in flight (e.g. the herdr side sent 1000 first with
            // `wait_echo == true`). In that case begin_close is a no-op and
            // the existing CloseDown would keep waiting for an echo that a
            // malformed peer will never send, pinning the session to the 2 s
            // CLOSE_GRACE (the R15-3 busy-spin finding). Clear the echo wait
            // unconditionally so the session exits as soon as the terminal
            // Close is flushed.
            if let Some(down) = closing.as_mut() {
                down.wait_echo = false;
            }
        }

        if client_read_eof {
            // R6 P2-3: the client half-closed its write side. The herdr
            // close was queued/flushed from the read arm, and the decoder
            // event loop above has already processed any WS Close frame that
            // arrived in the same read (pushing its echo and arming
            // `wait_echo = false`). Do NOT strand the browser-facing tail or
            // the Close echo: if the WS output is already fully flushed we
            // can exit cleanly; otherwise make sure a CloseDown exists with
            // `wait_echo = false` (no echo can arrive after a FIN) and
            // continue the loop so the loop-top flush writes the queued
            // bytes. Exit then happens via the flushed/closing check at the
            // top of the next iteration, an EPIPE flush error, the 2 s
            // CLOSE_GRACE backstop, or the session deadline.
            if out.is_flushed() {
                // R10 F3: on the half-close flushed exit the principal
                // deadline still takes precedence: an expired deadline
                // resets with SO_LINGER=0 (RST) instead of an ordinary
                // clean FIN drop.
                if deadline_expired(deadline) {
                    expire_session(client, herdr);
                    return;
                }
                // R16-1: make the orderly write-side FIN explicit before the
                // ordinary drop. This is the exit used when the post-abort
                // drain observed the peer FIN in the post-poll arm after the
                // terminal Close tail was flushed (the loop-top checkpoint
                // may already have issued this shutdown and latched the flag);
                // for a plain client half-close it is the same clean FIN the
                // drop would have sent, just ordered immediately after the
                // last flushed byte. This arm returns at once, so the flag is
                // not latched here (the checkpoint arm owns the cross-iteration
                // latch).
                if !client_write_shutdown {
                    let _ = client.shutdown(std::net::Shutdown::Write);
                }
                return;
            }
            if let Some(down) = closing.as_mut() {
                down.wait_echo = false;
            } else {
                begin_close(
                    &mut out,
                    &mut close_sent,
                    &mut closing,
                    CLOSE_NORMAL,
                    b"client closed read side",
                    Instant::now(),
                    // R7 P2-3: a plain TCP FIN must not truncate a large
                    // final payload the browser is still draining; keep every
                    // complete queued frame and append the 1000 after them.
                    CloseQueue::PreserveQueued,
                );
                if let Some(down) = closing.as_mut() {
                    down.wait_echo = false;
                }
            }
            continue;
        }

        // Pull herdr frames unless herdr is dead (R5 P2-2), we are closing,
        // or our WS queue is backed up.
        if !herdr_dead && !close_sent && out.pending_bytes() < OUTPUT_HIGH_WATER {
            let mut outbound_overflow = false;
            'pull: loop {
                match herdr.poll_frame() {
                    Ok(Some(frame)) => match frame {
                        HerdrAttachFrame::Resize { cols, rows } => {
                            grid_cols = cols;
                            grid_rows = rows;
                            let queued = if ready_sent {
                                out.push_text_json(&json!({
                                    "type": "size",
                                    "cols": cols,
                                    "rows": rows,
                                }))
                            } else {
                                let ready = json!({
                                    "type": "ready",
                                    "mode": mode.wire(),
                                    "address": address,
                                    "cols": cols,
                                    "rows": rows,
                                });
                                ready_sent = true;
                                out.push_text_json(&ready)
                            };
                            if !queued {
                                outbound_overflow = true;
                                break 'pull;
                            }
                        }
                        HerdrAttachFrame::Data(bytes) => {
                            if !ready_sent {
                                // Defensive: the observe core guarantees the real
                                // size RESIZE first; an interactive core (or a
                                // mock) may send first paint without one, so
                                // announce the session's initial grid hint.
                                let ready = json!({
                                    "type": "ready",
                                    "mode": mode.wire(),
                                    "address": address,
                                    "cols": grid_cols,
                                    "rows": grid_rows,
                                });
                                ready_sent = true;
                                if !out.push_text_json(&ready) {
                                    outbound_overflow = true;
                                    break 'pull;
                                }
                            }
                            let was_unacked = pending_ack == 0;
                            pending_ack = pending_ack
                                .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                            if was_unacked {
                                ack_stall_since = Some(Instant::now());
                            }
                            if !out.push_binary_message(&bytes) {
                                outbound_overflow = true;
                                break 'pull;
                            }
                        }
                        HerdrAttachFrame::Close(reason) => {
                            herdr.queue_close();
                            begin_close(
                                &mut out,
                                &mut close_sent,
                                &mut closing,
                                CLOSE_NORMAL,
                                &close_reason_bytes(&reason),
                                Instant::now(),
                                // R7 P1-2: the herdr Close is a graceful
                                // terminal event; complete frames already
                                // queued (e.g. the final Data output) must
                                // reach the browser before the 1000 Close.
                                CloseQueue::PreserveQueued,
                            );
                            break;
                        }
                    },
                    Ok(None) => {
                        if herdr.eof() {
                            herdr.queue_close();
                            begin_close(
                                &mut out,
                                &mut close_sent,
                                &mut closing,
                                CLOSE_NORMAL,
                                b"terminal connection closed",
                                Instant::now(),
                                // R7 P1-2: a clean herdr EOF is graceful;
                                // preserve queued complete output frames and
                                // order the 1000 Close after them.
                                CloseQueue::PreserveQueued,
                            );
                        }
                        break;
                    }
                    Err(error) => {
                        eprintln!("serve-attach: herdr frame: {error}");
                        herdr.queue_close();
                        begin_close(
                            &mut out,
                            &mut close_sent,
                            &mut closing,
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
                // R4 P2-2: the hard outbound cap is handled through the SAME
                // ordered close machinery as every other session close.
                // `begin_close` truncates the queue at the current frame
                // boundary (WI-4 keeps a partially written frame's tail,
                // including the mid-frame-after-compaction case), appends
                // the cap-exempt 1009 Close, and arms the closing grace.
                // The next loop-top flush writes the preserved tail and the
                // 1009; the grace/echo logic then ends the session, and a
                // deadline Expired flush goes through `expire_session`.
                eprintln!(
                    "serve-attach: outbound queue exceeded {MAX_OUTBOUND_BYTES} bytes; disconnecting 1009"
                );
                herdr.queue_close();
                begin_close(
                    &mut out,
                    &mut close_sent,
                    &mut closing,
                    CLOSE_TOO_BIG,
                    b"outbound queue limit",
                    Instant::now(),
                    CloseQueue::TruncateToCurrentFrame,
                );
            }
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

    static MOCK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct MockScratch(std::path::PathBuf);
    impl MockScratch {
        fn create() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let root = std::fs::canonicalize("/tmp").unwrap_or_else(|_| std::env::temp_dir());
            for _ in 0..32 {
                let seq = MOCK_SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = root.join(format!("sp-att-{}-{seq}", std::process::id()));
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("create scratch {}: {e}", dir.display()),
                }
            }
            panic!("could not allocate scratch dir");
        }
    }
    impl std::ops::Deref for MockScratch {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for MockScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    type FrameLog = Arc<Mutex<Vec<(u32, u8, Vec<u8>)>>>;

    fn spawn_mock_herdr<F>(
        interactive: bool,
        after_reply: F,
    ) -> (
        std::path::PathBuf,
        MockScratch,
        FrameLog,
        std::thread::JoinHandle<()>,
    )
    where
        F: FnOnce(&mut UnixStream, &FrameLog) + Send + 'static,
    {
        let dir = MockScratch::create();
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
            conn.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
            )
            .unwrap();
            let mut hdr = [0u8; 9];
            conn.read_exact(&mut hdr).unwrap();
            let len = u32::from_le_bytes(hdr[5..9].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; len];
            conn.read_exact(&mut payload).unwrap();
            let attach: Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(attach["params"]["observe"], !interactive);
            let reply = format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"channel":7,"resize_notifications":{}}}}}"#,
                !interactive
            );
            conn.write_all(&wire_frame(0, WIRE_DATA, reply.as_bytes()))
                .unwrap();
            if !interactive {
                conn.write_all(&wire_frame(7, WIRE_RESIZE, &[80, 0, 24, 0]))
                    .unwrap();
            }
            conn.flush().unwrap();
            after_reply(&mut conn, &frames_t);
        });
        (sock, dir, frames, handle)
    }

    fn drain_wire_frames(conn: &mut UnixStream, frames: &FrameLog, stop_on_close: bool) {
        let mut pending = Vec::new();
        let mut buf = [0u8; 4096];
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
                let ch = u32::from_le_bytes(pending[0..4].try_into().unwrap());
                let kind = pending[4];
                let pl = pending[9..9 + len].to_vec();
                pending.drain(..9 + len);
                frames.lock().unwrap().push((ch, kind, pl));
                if stop_on_close && kind == WIRE_CLOSE {
                    return;
                }
            }
        }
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
        assert!(out.push_ping(&[]));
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
        let mut herdr = HerdrAttachStream::open(&sock, "t1", 80, 24).unwrap();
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
            mut dead,
        ) = (
            WsOut::default(),
            false,
            None,
            false,
            0u64,
            None,
            None,
            false,
        );
        let mut ctx = ClientEventCtx {
            out: &mut out,
            herdr: &mut herdr,
            close_sent: &mut close_sent,
            closing: &mut closing,
            client_echoed_close: &mut echoed,
            pending_ack: &mut pending_ack,
            ack_stall_since: &mut stall,
            protocol_failure: &mut fail,
            herdr_dead: &mut dead,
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

    fn assert_interactive_session_relay() {
        let (sock, _dir, int_frames, int_mock) = spawn_mock_herdr(true, |conn, frames| {
            conn.write_all(&wire_frame(7, WIRE_DATA, b"prompt"))
                .unwrap();
            conn.flush().unwrap();
            let mut pending = Vec::new();
            let mut buf = [0u8; 4096];
            let mut sent_close = false;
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
                    if ch == 7 && kind == WIRE_CLOSE {
                        return;
                    }
                    if !sent_close && ch == 7 && kind == WIRE_RESIZE {
                        sent_close = true;
                        conn.write_all(&wire_frame(7, WIRE_CLOSE, b"done")).unwrap();
                        conn.flush().unwrap();
                    }
                }
            }
        });
        let mut herdr = HerdrAttachStream::open_with_mode(&sock, "t1", 80, 24, true).unwrap();
        let ws_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = ws_l.local_addr().unwrap();
        let browser_t = std::thread::spawn(move || {
            let mut b = TcpStream::connect(ws_addr).unwrap();
            b.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (_, ready) = read_ws_frame(&mut b);
            assert!(
                std::str::from_utf8(&ready)
                    .unwrap()
                    .contains("\"interactive\"")
            );
            let (op, data) = read_ws_frame(&mut b);
            assert_eq!((op, data.as_slice()), (OP_BINARY, b"prompt".as_slice()));
            b.write_all(&masked_frame(
                OP_TEXT,
                true,
                br#"{"type":"input","data":"hi"}"#,
                [1, 2, 3, 4],
            ))
            .unwrap();
            b.write_all(&masked_frame(
                OP_TEXT,
                true,
                br#"{"type":"resize","cols":100,"rows":30}"#,
                [2, 3, 4, 5],
            ))
            .unwrap();
            let (op, _) = read_ws_frame(&mut b);
            assert_eq!(op, OP_CLOSE);
            b.write_all(&masked_frame(
                OP_CLOSE,
                true,
                &1000u16.to_be_bytes(),
                [3, 4, 5, 6],
            ))
            .unwrap();
        });
        let (srv_ws, _) = ws_l.accept().unwrap();
        srv_ws.set_nonblocking(true).unwrap();
        run_session_with_mode(
            srv_ws,
            &mut herdr,
            Vec::new(),
            "t1",
            StreamDeadline::Unbounded,
            AttachMode::Interactive,
            DEFAULT_COLS,
            DEFAULT_ROWS,
        );
        drop(herdr);
        browser_t.join().unwrap();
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
        MockScratch,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let dir = MockScratch::create();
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
                    let _ = s.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n");
                    let mut hdr = [0u8; 9];
                    if s.read_exact(&mut hdr).is_ok() {
                        let len = u32::from_le_bytes(hdr[5..9].try_into().unwrap()) as usize;
                        let mut pl = vec![0u8; len];
                        let _ = s.read_exact(&mut pl);
                        let _ = s.write_all(&wire_frame(0, WIRE_DATA, br#"{"jsonrpc":"2.0","id":1,"result":{"channel":7,"resize_notifications":true}}"#));
                        let _ = s.write_all(&wire_frame(7, WIRE_RESIZE, &[80, 0, 24, 0]));
                        let _ = s.flush();
                        let mut buf = [0u8; 256];
                        while let Ok(n) = s.read(&mut buf) {
                            if n == 0 {
                                break;
                            }
                        }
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
    ) -> String {
        let mock_state = labels.map(spawn_ticket_auth_mock);
        let server = crate::serve::transport::BoundServer::bind("127.0.0.1:0").unwrap();
        let port = server.address().port();
        let shared = Shared {
            web: std::env::temp_dir(),
            token: token.map(str::to_owned),
            port: Some(port),
            hosts: crate::serve::server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Shared::pools_from_owner(None),
            agent_socket: mock_state.as_ref().map(|m| m.0.clone()),
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            gateway_bridge: None,
            device_cache: Arc::new(crate::serve::device_auth::DeviceAuthCache::new()),
            test_devices: None,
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
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let (viewer, _) = crate::serve::auth_token::mint_viewer_token(master, now_s, 3600).unwrap();

        let r403 = run_ticket_auth_case(
            Some(master),
            Some(format!("Bearer {viewer}")),
            None,
            br#"{"mode":"interactive"}"#,
        );
        assert!(
            r403.starts_with("HTTP/1.1 403") && r403.contains("read-only"),
            "{r403}"
        );
        let r409 = run_ticket_auth_case(
            None,
            None,
            Some(json!({"spawn.control":"observe_only"})),
            br#"{"mode":"interactive"}"#,
        );
        assert!(
            r409.starts_with("HTTP/1.1 409") && r409.contains("observe_only"),
            "{r409}"
        );
        let r200 = run_ticket_auth_case(None, None, Some(json!({})), br#"{"mode":"interactive"}"#);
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
                        turn: 1,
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
        let ws_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = ws_l.local_addr().unwrap();
        let browser_t = std::thread::spawn(move || {
            let mut b = TcpStream::connect(ws_addr).unwrap();
            b.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (_, ready) = read_ws_frame(&mut b);
            assert!(std::str::from_utf8(&ready).unwrap().contains("\"orb/t1\""));
            let (op, vt) = read_ws_frame(&mut b);
            assert_eq!((op, vt.as_slice()), (OP_BINARY, b"hello remote".as_slice()));
            let (cop, _) = read_ws_frame(&mut b);
            assert_eq!(cop, OP_CLOSE);
            b.write_all(&masked_frame(
                OP_CLOSE,
                true,
                &1000u16.to_be_bytes(),
                [1, 2, 3, 4],
            ))
            .unwrap();
        });
        let (srv_ws, _) = ws_l.accept().unwrap();
        srv_ws.set_nonblocking(true).unwrap();
        run_session(
            srv_ws,
            &mut upstream,
            Vec::new(),
            "orb/t1",
            StreamDeadline::Unbounded,
        );
        drop(upstream);
        browser_t.join().unwrap();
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
}
