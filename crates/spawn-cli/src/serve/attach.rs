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
            interactive: mode.is_interactive(),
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
    interactive: bool,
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
        if self.interactive {
            self.queue_wire(WIRE_DATA, data);
        }
    }

    /// Queue a `u16le cols, rows` `WIRE_RESIZE` frame; no-op on observe relays.
    fn queue_resize_frame(&mut self, cols: u16, rows: u16) {
        if !self.interactive {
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
/// Inputs to [`session_poll_interest`], grouped so the pure mask matrix stays
/// table-testable without a long bool parameter list. The independent R6
/// P2-2/P2-3 session states (FIN, close sent, herdr EOF/dead, herdr outbound
/// pending) each map one-to-one to a mask arm in the table test; R15-3 added
/// the fatal client-protocol-abort state and R16-1 refines it into the
/// drain-cap latch so the post-abort receive queue keeps being polled/drained
/// until the peer FIN or the 1 MiB cap.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, Default)]
struct SessionPollState {
    /// The client's write side reached EOF (TCP FIN seen).
    client_read_eof: bool,
    /// R16-1: the post-abort discard drain reached
    /// [`MAX_ABORT_DRAIN_BYTES`]. `IN` interest is dropped (the session gives
    /// up draining and exits through the capped arm) while `OUT` stays
    /// whenever the terminal Close tail is still queued. While the drain is
    /// still active (`false`) client `IN` REMAINS requested so poll wakes on
    /// the remaining unread kernel bytes / peer FIN and they are consumed
    /// cleanly (no busy-spin: poll waits on the 200 ms tick / grace bound).
    client_abort_drain_capped: bool,
    /// [`WsOut::pending_bytes`] at the top of the iteration.
    client_out_bytes: usize,
    /// A WS close has been sent (our own or an echoed client close).
    close_sent: bool,
    /// The herdr attach stream observed clean EOF.
    herdr_eof: bool,
    /// The herdr outbound socket failed and the side is detached.
    herdr_dead: bool,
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
///   is not at EOF, and the browser queue is below [`OUTPUT_HIGH_WATER`]
///   (backpressure) — and its `OUT` is requested whenever a close/credit
///   frame is queued for the herdr socket. A dead herdr is never polled.
fn session_poll_interest(state: SessionPollState) -> (PollFlags, PollFlags, bool) {
    let SessionPollState {
        client_read_eof,
        client_abort_drain_capped,
        client_out_bytes,
        close_sent,
        herdr_eof,
        herdr_dead,
        herdr_outbound_pending,
    } = state;
    let client_events = (if client_read_eof || client_abort_drain_capped {
        PollFlags::empty()
    } else {
        PollFlags::IN
    }) | if client_out_bytes > 0 {
        PollFlags::OUT
    } else {
        PollFlags::empty()
    };
    let herdr_in = !close_sent && !herdr_eof && client_out_bytes < OUTPUT_HIGH_WATER;
    let herdr_events = (if herdr_in {
        PollFlags::IN
    } else {
        PollFlags::empty()
    }) | if herdr_outbound_pending {
        PollFlags::OUT
    } else {
        PollFlags::empty()
    };
    let push_herdr = !herdr_dead && !herdr_events.is_empty();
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
        let (client_events, herdr_events, push_herdr) = session_poll_interest(SessionPollState {
            client_read_eof,
            client_abort_drain_capped,
            client_out_bytes: out.pending_bytes(),
            close_sent,
            herdr_eof: herdr.eof(),
            herdr_dead,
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
    use std::net::Ipv4Addr;

    fn masked_frame(opcode: u8, fin: bool, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(2 + 4 + payload.len());
        frame.push(if fin { 0x80 } else { 0 } | opcode);
        let len = u8::try_from(payload.len()).expect("test payload <= 125");
        frame.push(0x80 | len);
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        frame
    }

    #[test]
    fn websocket_accept_matches_rfc_vector() {
        assert_eq!(
            websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn ticket_mode_body_strict_optional_object_contract() {
        // Empty / absent body and `{}` default to observe (every existing
        // client and the bodyless keep-alive test keep working).
        assert_eq!(parse_ticket_mode_body(&[]).unwrap(), AttachMode::Observe);
        assert_eq!(parse_ticket_mode_body(b"{}").unwrap(), AttachMode::Observe);
        assert_eq!(
            parse_ticket_mode_body(br#"{"mode":"observe"}"#).unwrap(),
            AttachMode::Observe
        );
        assert_eq!(
            parse_ticket_mode_body(br#"{"mode":""}"#).unwrap(),
            AttachMode::Observe
        );
        assert_eq!(
            parse_ticket_mode_body(br#"{"mode":"interactive"}"#).unwrap(),
            AttachMode::Interactive
        );
        // Whitespace padding up to the 4096 cap still parses (the CL-cap
        // keep-alive test sends exactly this shape).
        let mut padded = br#"{"mode":"observe"}"#.to_vec();
        padded.extend(std::iter::repeat_n(b' ', 4096 - padded.len()));
        assert_eq!(
            parse_ticket_mode_body(&padded).unwrap(),
            AttachMode::Observe
        );
        // Malformed JSON, non-objects, unknown fields and unknown modes are
        // a 400 (the R5 wire test used to send `x` / 4096 `z` bodies and
        // expect 200 before the #558 strict contract).
        assert!(parse_ticket_mode_body(b"x").is_err());
        assert!(parse_ticket_mode_body(b"zzzz").is_err());
        assert!(parse_ticket_mode_body(b"[]").is_err());
        assert!(parse_ticket_mode_body(b"\"observe\"").is_err());
        assert!(parse_ticket_mode_body(br#"{"mode":"bogus"}"#).is_err());
        assert!(parse_ticket_mode_body(br#"{"mode":"observe","extra":1}"#).is_err());
    }

    #[test]
    fn attach_path_parsing() {
        assert_eq!(
            parse_attach_path("/api/agents/t1/attach-ticket"),
            Some((AttachRoute::Ticket, "t1"))
        );
        assert_eq!(
            parse_attach_path("/api/agents/n252%2Ft1/attach"),
            Some((AttachRoute::Stream, "n252%2Ft1"))
        );
        assert_eq!(
            parse_attach_path("/api/agents/t1/attach"),
            Some((AttachRoute::Stream, "t1"))
        );
        assert_eq!(parse_attach_path("/api/agents/t1/snapshot"), None);
        assert_eq!(parse_attach_path("/api/agents//attach"), None);
        assert_eq!(parse_attach_path("/api/agents/t1/attach/extra"), None);
        assert_eq!(
            parse_attach_path("/api/agents/t1/attach-ticket/extra"),
            None
        );
        // The routing boundary (`handle` and `is_attach`) splits the query
        // before this predicate sees the canonical path; mirror that split.
        let target = "/api/agents/t1/attach?x=1";
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        assert!(is_attach_path(path));
        assert!(is_attach_path("/api/agents/t1/attach"));
        assert!(!is_attach_path("/api/stream"));
    }

    #[test]
    fn canonical_origin_key_rules() {
        assert_eq!(
            canonical_origin_key("http://127.0.0.1:8080", false).as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            canonical_origin_key("http://host", false).as_deref(),
            Some("http://host:80")
        );
        assert_eq!(
            canonical_origin_key("https://host:443", true).as_deref(),
            Some("https://host:443")
        );
        assert_eq!(
            canonical_origin_key("https://host", false).as_deref(),
            Some("https://host:443")
        );
        assert_eq!(canonical_origin_key("http://host", true), None);
        assert_eq!(canonical_origin_key("null", false), None);
        assert_eq!(canonical_origin_key("http://host/path", false), None);
        assert_eq!(canonical_origin_key("http://user@host", false), None);
        assert_eq!(
            canonical_origin_key("http://[::1]:8080", false).as_deref(),
            Some("http://[::1]:8080")
        );
        assert_eq!(
            canonical_origin_key("http://[::1]", false).as_deref(),
            Some("http://[::1]:80")
        );
    }

    #[test]
    fn ack_parsing_is_strict() {
        assert_eq!(parse_ack(b"{\"type\":\"ack\",\"bytes\":42}"), Some(42));
        assert_eq!(parse_ack(b"{\"type\":\"ack\",\"bytes\":0}"), Some(0));
        assert_eq!(parse_ack(b"{\"type\":\"ack\"}"), None);
        assert_eq!(parse_ack(b"{\"type\":\"ack\",\"bytes\":-1}"), None);
        assert_eq!(parse_ack(b"{\"type\":\"ack\",\"bytes\":1.5}"), None);
        assert_eq!(parse_ack(b"{\"type\":\"nack\",\"bytes\":1}"), None);
        assert_eq!(parse_ack(b"{\"type\":\"ack\",\"bytes\":1,\"x\":2}"), None);
        assert_eq!(parse_ack(b"not json"), None);
    }

    #[test]
    fn decoder_reads_masked_text_and_rejects_unmasked() {
        let mut decoder =
            WsDecoder::new(Vec::new()).expect("empty initial buffer is within MAX_CLIENT_BUF");
        decoder
            .push(&masked_frame(OP_TEXT, true, b"hello", [1, 2, 3, 4]))
            .expect("a small frame fits the decoder cap");
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text(b"hello".to_vec()))
        );
        assert_eq!(decoder.next_event().unwrap(), None);

        // Unmasked client frame → 1002 protocol error.
        let mut bad = WsDecoder::new(vec![0x81, 0x05, b'h', b'e', b'l', b'l', b'o'])
            .expect("small unmasked frame fits the decoder cap");
        let error = bad.next_event().unwrap_err();
        assert_eq!(error.code, CLOSE_PROTOCOL);
    }

    #[test]
    fn decoder_reassembles_fragments_and_pings() {
        let mut decoder =
            WsDecoder::new(Vec::new()).expect("empty initial buffer is within MAX_CLIENT_BUF");
        decoder
            .push(&masked_frame(OP_TEXT, false, b"ab", [9, 8, 7, 6]))
            .expect("fragment fits cap");
        decoder
            .push(&masked_frame(OP_CONTINUATION, true, b"cd", [5, 4, 3, 2]))
            .expect("fragment fits cap");
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text(b"abcd".to_vec()))
        );

        let mut ping =
            WsDecoder::new(Vec::new()).expect("empty initial buffer is within MAX_CLIENT_BUF");
        ping.push(&masked_frame(OP_PING, true, b"hi", [1, 1, 1, 1]))
            .expect("ping fits cap");
        assert_eq!(
            ping.next_event().unwrap(),
            Some(WsEvent::Ping(b"hi".to_vec()))
        );
    }

    #[test]
    fn decoder_rejects_rsv_bits_and_non_minimal_lengths() {
        // RSV1 set on a masked text frame → 1002.
        let rsv = vec![0x91, 0x85, 1, 2, 3, 4, b'h', b'e', b'l', b'l', b'o'];
        let mut decoder = WsDecoder::new(rsv).expect("RSV test buffer is tiny");
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_PROTOCOL);

        // 126 length encoding declaring 5 (< 126): non-minimal → 1002.
        let mut short126 =
            WsDecoder::new(vec![0x81, 0xFE, 0x00, 0x05]).expect("short 126 test buffer is tiny");
        assert_eq!(
            short126.next_event().unwrap_err().code,
            CLOSE_PROTOCOL,
            "126 with u16 < 126 must be rejected"
        );

        // 127 length encoding declaring 5 (< 65536): non-minimal → 1002.
        let mut short127 = WsDecoder::new(vec![0x81, 0xFF, 0, 0, 0, 0, 0, 0, 0, 5])
            .expect("short 127 test buffer is tiny");
        assert_eq!(
            short127.next_event().unwrap_err().code,
            CLOSE_PROTOCOL,
            "127 with u64 < 65536 must be rejected"
        );

        // A legal 126-length frame (126 bytes payload) still parses. The
        // shared `masked_frame` helper only emits the 7-bit length form, so
        // build the extended-length wire bytes explicitly.
        let payload = vec![b'x'; 126];
        let mask = [7_u8, 6, 5, 4];
        let mut frame = Vec::with_capacity(2 + 2 + 4 + payload.len());
        frame.push(0x80 | OP_BINARY); // FIN + binary
        frame.push(0x80 | 0x7e); // masked + 126 marker (0x7e)
        frame.extend_from_slice(&126_u16.to_be_bytes());
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        assert_eq!(frame[1] & 0x7F, 126, "test frame uses the 126 form");
        let mut ok =
            WsDecoder::new(Vec::new()).expect("empty initial buffer is within MAX_CLIENT_BUF");
        ok.push(&frame).expect("126-byte frame fits cap");
        assert_eq!(ok.next_event().unwrap(), Some(WsEvent::Binary(payload)));
    }

    #[test]
    fn decoder_validates_close_codes_and_reason_utf8() {
        // Disallowed close code 1004 → 1002.
        let bad_code = masked_frame(OP_CLOSE, true, &[0x03, 0xFC], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(bad_code).expect("close-code test frame is tiny");
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_PROTOCOL);

        // Status-only 1006 is not a valid wire close code → 1002.
        let code_1006 = masked_frame(OP_CLOSE, true, &[0x03, 0x8A], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(code_1006).expect("1006 test frame is tiny");
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_PROTOCOL);

        // Bad UTF-8 reason with a valid code → 1007.
        let bad_utf8 = masked_frame(OP_CLOSE, true, &[0x03, 0xE8, 0xFF, 0xFE], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(bad_utf8).expect("utf8 test frame is tiny");
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_BAD_UTF8);

        // Allowed codes and a UTF-8 reason pass.
        for code in [
            1000_u16,
            1001,
            1002,
            1003,
            1007,
            1008,
            1009,
            1010,
            1011,
            CLOSE_DRAIN,
            CLOSE_TRY_AGAIN,
            CLOSE_BAD_GATEWAY,
            3000,
            4999,
        ] {
            let mut payload = code.to_be_bytes().to_vec();
            payload.extend_from_slice(b"bye");
            let frame = masked_frame(OP_CLOSE, true, &payload, [4, 3, 2, 1]);
            let mut decoder = WsDecoder::new(frame).expect("close-code test frame is tiny");
            assert_eq!(
                decoder.next_event().unwrap(),
                Some(WsEvent::Close { code: Some(code) }),
                "close code {code} must be accepted"
            );
        }

        // Empty close payload is a valid close with no code.
        let empty = masked_frame(OP_CLOSE, true, &[], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(empty).expect("empty close frame is tiny");
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Close { code: None })
        );
    }

    #[test]
    fn decoder_buffer_cap_rejects_overflow() {
        let mut decoder =
            WsDecoder::new(Vec::new()).expect("empty initial buffer is within MAX_CLIENT_BUF");
        decoder
            .push(&vec![0_u8; MAX_CLIENT_BUF])
            .expect("exactly the cap is accepted");
        assert_eq!(decoder.buffer_len(), MAX_CLIENT_BUF);
        let error = decoder
            .push(&[0_u8])
            .expect_err("one byte over the cap is a protocol error");
        assert_eq!(error.code, CLOSE_TOO_BIG);
    }

    #[test]
    fn strict_protocol_tokens_table() {
        assert_eq!(
            strict_protocol_tokens(&["spawn-terminal.v1"]).unwrap(),
            vec!["spawn-terminal.v1"]
        );
        assert_eq!(
            strict_protocol_tokens(&["spawn-terminal.v1, spawn-attach-ticket-abc"]).unwrap(),
            vec!["spawn-terminal.v1", "spawn-attach-ticket-abc"]
        );
        // Whitespace around comma tokens is trimmed.
        assert_eq!(
            strict_protocol_tokens(&["a, b ,c"]).unwrap(),
            vec!["a", "b", "c"]
        );
        // Every RFC 7230 token character is accepted.
        assert!(strict_protocol_tokens(&["!#$%&'*+-.^_`|~09AZaz"]).is_ok());
        // Empty / malformed entries are rejected, never filtered.
        assert!(strict_protocol_tokens(&[""]).is_err());
        assert!(strict_protocol_tokens(&["a,,b"]).is_err());
        assert!(strict_protocol_tokens(&["a, ,b"]).is_err());
        assert!(strict_protocol_tokens(&["spawn terminal.v1"]).is_err());
        assert!(strict_protocol_tokens(&["a/b"]).is_err());
        assert!(strict_protocol_tokens(&["a(b)"]).is_err());
        assert!(strict_protocol_tokens(&["a;b"]).is_err());
        assert!(strict_protocol_tokens(&["a,b\u{0001}"]).is_err());
    }

    #[test]
    fn ws_out_enforces_cap_and_truncates_at_frame_boundary() {
        let mut out = WsOut::default();
        assert!(out.push_frame(OP_TEXT, true, b"frame-one"));
        assert!(out.push_frame(OP_TEXT, true, b"frame-two"));
        assert!(out.push_frame(OP_TEXT, true, b"frame-three"));
        assert_eq!(out.frame_ends.len(), 3);
        let first_end = out.frame_ends[0];
        let second_end = out.frame_ends[1];

        // A single frame larger than the hard cap is refused and queues nothing.
        let huge = vec![0_u8; MAX_OUTBOUND_BYTES];
        assert!(!out.push_frame(OP_BINARY, true, &huge));
        assert_eq!(out.frame_ends.len(), 3, "rejected frame adds no boundary");

        // Simulate the first frame fully written and three bytes of the
        // second frame written: truncation keeps the second frame's tail.
        out.sent = first_end + 3;
        out.truncate_to_current_frame();
        assert_eq!(out.sent, 0);
        assert_eq!(out.frame_ends, vec![out.bytes.len()]);
        assert_eq!(out.bytes.len(), second_end - (first_end + 3));

        // The drain Close is appended at the new boundary and fits the cap.
        assert!(out.push_close(CLOSE_DRAIN, b"server draining"));
        assert_eq!(out.frame_ends.len(), 2);
        assert_eq!(out.frame_ends[1], out.bytes.len());

        // Cursor exactly at a recorded boundary (end of frame one): R3
        // semantics CLEAR the whole queue — no unsent whole frame may sit
        // ahead of the terminal Close that begin_close appends.
        let mut at_boundary = WsOut::default();
        assert!(at_boundary.push_frame(OP_TEXT, true, b"one"));
        assert!(at_boundary.push_frame(OP_TEXT, true, b"two"));
        let end_first = at_boundary.frame_ends[0];
        at_boundary.sent = end_first;
        at_boundary.truncate_to_current_frame();
        assert_eq!(at_boundary.bytes.len(), 0);
        assert_eq!(at_boundary.sent, 0);
        assert!(at_boundary.frame_ends.is_empty());
        // The terminal close is then appended as the sole frame and is
        // cap-exempt via push_terminal_close.
        at_boundary.push_terminal_close(CLOSE_DRAIN, b"server draining");
        assert_eq!(at_boundary.frame_ends.len(), 1);
        assert_eq!(at_boundary.frame_ends[0], at_boundary.bytes.len());

        // Cursor at sent == 0 (nothing written): likewise a full clear even
        // though 0 is not itself a recorded frame end.
        let mut at_zero = WsOut::default();
        assert!(at_zero.push_frame(OP_TEXT, true, b"queued"));
        at_zero.truncate_to_current_frame();
        assert!(at_zero.bytes.is_empty());
        assert!(at_zero.frame_ends.is_empty());

        // Fully flushed queue truncates to empty.
        let mut flushed = WsOut::default();
        assert!(flushed.push_pong(b"hi"));
        flushed.sent = flushed.bytes.len();
        flushed.truncate_to_current_frame();
        assert!(flushed.bytes.is_empty());
        assert!(flushed.frame_ends.is_empty());
    }

    #[test]
    fn ws_out_compacts_after_sent_threshold() {
        // Four 20 KiB frames (~80 KiB queued, above WS_COMPACT_AFTER_SENT).
        let payload = vec![b'a'; 20 * 1024];
        let mut out = WsOut::default();
        for _ in 0..4 {
            assert!(out.push_frame(OP_BINARY, true, &payload));
        }
        assert!(out.bytes.len() > WS_COMPACT_AFTER_SENT);
        let sent = WS_COMPACT_AFTER_SENT;
        let expected_tail = out.bytes[sent..].to_vec();

        // Compact drops the flushed prefix and shifts every boundary offset.
        out.sent = sent;
        out.compact();
        assert_eq!(out.sent, 0);
        assert_eq!(out.bytes, expected_tail);
        for end in &out.frame_ends {
            assert!(*end > 0 && *end <= out.bytes.len(), "boundary {end} valid");
        }

        // The compacted remainder flushes whole over a loopback TCP pair and
        // the peer receives exactly the retained tail.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let mut peer = listener.accept().unwrap().0;
        client.set_nonblocking(true).unwrap();
        let written = out
            .flush(&mut client, StreamDeadline::Unbounded)
            .expect("unbounded deadline drains the compacted queue");
        assert_eq!(written, expected_tail.len());
        assert!(out.is_flushed());
        let mut received = vec![0_u8; expected_tail.len()];
        std::io::Read::read_exact(&mut peer, &mut received).unwrap();
        assert_eq!(received, expected_tail);
    }

    #[test]
    fn ws_out_flush_expired_deadline_returns_expired_and_writes_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let mut peer = listener.accept().unwrap().0;
        client.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();

        let mut out = WsOut::default();
        assert!(out.push_text_json(&serde_json::json!({"type": "ready"})));
        let queued_len = out.bytes.len();

        // A deadline one second in the past is Expired at the loop top,
        // before any write syscall.
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("the clock is at least one second past the epoch");
        let deadline = StreamDeadline::Monotonic { closes_at: past };
        match out.flush(&mut client, deadline) {
            Err(FlushError::Expired) => {}
            Ok(written) => panic!("expected Expired, got Ok({written})"),
            Err(FlushError::Io(error)) => panic!("expected Expired, got Io({error})"),
        }

        // The queue is untouched (no partial clear) and the peer has received
        // zero bytes (nonblocking read reports WouldBlock).
        assert_eq!(out.bytes.len(), queued_len);
        assert_eq!(out.sent, 0);
        let mut buf = [0_u8; 64];
        match std::io::Read::read(&mut peer, &mut buf) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Ok(0) => panic!("peer saw EOF; the client must not have written"),
            Ok(n) => panic!("peer read {n} bytes despite Expired"),
            Err(error) => panic!("unexpected peer read error: {error}"),
        }
    }

    #[test]
    fn ws_out_push_ping_encodes_control_frame_and_honors_cap() {
        let mut out = WsOut::default();
        assert!(out.push_ping(&[]));
        assert_eq!(out.bytes, vec![0x89, 0x00]);
        assert_eq!(out.frame_ends, vec![2]);

        let mut full = WsOut::default();
        assert!(full.push_frame(OP_BINARY, true, &vec![b'a'; MAX_OUTBOUND_BYTES - 10]));
        assert!(!full.push_ping(b"idle"));
    }

    /// R4 required test 6 (WI-4): a compaction that drains an already-written
    /// prefix from the MIDDLE of a frame leaves `sent == 0` but NOT at a
    /// boundary (`mid_frame_at_zero`). The terminal-close truncation must
    /// preserve that partial frame's unsent tail (so the peer can finish the
    /// frame) and drop the later whole frames, then append the 1009 Close.
    /// The reconstructed wire stream is byte-exact: the pre-compaction prefix
    /// plus the preserved tail rebuild the original 4096-byte binary frame,
    /// followed by the exact encoded Close (code 1009, reason
    /// "outbound queue limit").
    #[test]
    fn ws_out_compacted_mid_frame_truncate_preserves_tail_then_close_1009() {
        let mut out = WsOut::default();
        // Frame 0: one FIN binary frame with a 4096-byte payload (4100 wire
        // bytes). Frames 1/2 are later whole frames the close truncation
        // must shed.
        assert!(out.push_frame(OP_BINARY, true, &vec![b'q'; 4096]));
        let big_end = out.frame_ends[0];
        assert_eq!(big_end, 4 + 4096);
        assert!(out.push_frame(OP_TEXT, true, b"later-one"));
        assert!(out.push_frame(OP_TEXT, true, b"later-two"));
        let original = out.bytes.clone();

        // The write cursor stopped 100 bytes into the big frame (inside its
        // payload after the 4-byte header).
        let cursor = 100usize;
        assert!(cursor < big_end, "cursor is strictly inside the big frame");
        let preserved_tail = original[cursor..big_end].to_vec();
        assert_eq!(preserved_tail.len(), big_end - cursor);

        // compact() drains the written prefix and flags the mid-frame state.
        out.sent = cursor;
        out.compact();
        assert_eq!(out.sent, 0);
        assert!(
            out.mid_frame_at_zero,
            "compaction at a mid-frame cursor must set mid_frame_at_zero"
        );
        assert_eq!(out.bytes, original[cursor..]);
        assert_eq!(out.frame_ends[0], big_end - cursor);

        // begin_close performs truncate + cap-exempt terminal Close exactly
        // as the production close arms do.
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
        assert!(close_sent, "begin_close marks the close sent");
        assert!(closing.is_some(), "begin_close arms the close-down state");

        let close_payload = {
            let mut payload = Vec::with_capacity(2 + b"outbound queue limit".len());
            payload.extend_from_slice(&CLOSE_TOO_BIG.to_be_bytes());
            payload.extend_from_slice(b"outbound queue limit");
            payload
        };
        let expected_close = encode_frame(OP_CLOSE, true, &close_payload);
        let tail_len = preserved_tail.len();
        assert_eq!(out.frame_ends.len(), 2, "one retained tail + the Close");
        assert_eq!(&out.bytes[..tail_len], preserved_tail.as_slice());
        assert_eq!(&out.bytes[tail_len..], expected_close.as_slice());

        // Wire simulation over a loopback pair: the 100-byte prefix was
        // already handed to the socket before the stall; flush now writes
        // the preserved tail and the Close.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let mut peer = listener.accept().unwrap().0;
        client.set_nonblocking(true).unwrap();
        client
            .write_all(&original[..cursor])
            .expect("write the already-sent prefix");

        let written = out
            .flush(&mut client, StreamDeadline::Unbounded)
            .expect("unbounded flush writes the retained tail and Close");
        assert_eq!(written, tail_len + expected_close.len());

        let total = cursor + tail_len + expected_close.len();
        let mut received = vec![0_u8; total];
        std::io::Read::read_exact(&mut peer, &mut received).expect("peer reads the full stream");

        // Prefix + preserved tail reconstruct the original big frame exactly.
        assert_eq!(&received[..big_end], &original[..big_end]);
        // The stream ends with the exact Close frame.
        assert_eq!(&received[big_end..], expected_close.as_slice());
        assert_eq!(received[big_end], 0x88, "FIN + Close opcode");
        assert_eq!(
            received[big_end + 1],
            u8::try_from(close_payload.len()).expect("close payload is 23 bytes"),
            "unmasked short length byte"
        );
        let code = u16::from_be_bytes([received[big_end + 2], received[big_end + 3]]);
        assert_eq!(code, 1009, "Close code is 1009");
        assert_eq!(
            &received[big_end + 4..],
            b"outbound queue limit",
            "Close reason is the overflow message"
        );
    }

    /// R4 required test 8 (P2-2 + WI-4): pushing a ~4 MiB+ binary message
    /// through the 16 KiB fragmentation encoder hits the hard outbound cap
    /// and returns false with a near-cap queue. After a mid-frame compaction
    /// and the production overflow arm's `begin_close(CLOSE_TOO_BIG, …)`,
    /// the queue sheds every later chunk and shrinks to the first frame's
    /// tail plus the cap-exempt Close (< 64 KiB). Flushing over a loopback
    /// pair puts the reconstructed first chunk and an exact 1009 Close frame
    /// on the wire; no ~4 MiB backlog reaches the peer.
    #[test]
    fn ws_out_four_mib_overflow_begin_close_writes_1009() {
        let mut out = WsOut::default();
        let big = vec![b'x'; MAX_OUTBOUND_BYTES + 64 * 1024];
        assert!(
            !out.push_binary_message(&big),
            "the oversized push must be rejected by the cap"
        );
        let queued_before = out.bytes.len();
        // 255 full 16 KiB chunk frames (16388 wire bytes each) fit just under
        // the 4 MiB pending cap; the 256th crosses it.
        assert_eq!(out.frame_ends.len(), 255);
        assert!(
            queued_before >= MAX_OUTBOUND_BYTES - OUT_FRAME_CHUNK * 2,
            "rejected push leaves a near-cap queue: {queued_before}"
        );
        let original = out.bytes.clone();
        let first_end = out.frame_ends[0];
        assert_eq!(first_end, OUT_FRAME_CHUNK + 4);

        // Simulate 100 bytes of the first chunk frame written before a
        // compaction drained the prefix (the WI-4 mid-frame state).
        out.sent = 100;
        out.compact();
        assert!(out.mid_frame_at_zero);
        let retained_first_tail =
            out.bytes[..out.frame_ends.first().copied().expect("first end")].to_vec();
        assert_eq!(retained_first_tail.len(), first_end - 100);

        // The exact production overflow-arm call.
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
        assert!(close_sent);
        assert!(
            out.bytes.len() < 64 * 1024,
            "truncation must shrink the queue below 64 KiB, got {}",
            out.bytes.len()
        );
        assert_eq!(out.frame_ends.len(), 2, "first-frame tail + Close");

        let close_payload = {
            let mut payload = Vec::with_capacity(2 + b"outbound queue limit".len());
            payload.extend_from_slice(&CLOSE_TOO_BIG.to_be_bytes());
            payload.extend_from_slice(b"outbound queue limit");
            payload
        };
        let expected_close = encode_frame(OP_CLOSE, true, &close_payload);
        let tail_len = first_end - 100;
        assert_eq!(&out.bytes[..tail_len], retained_first_tail.as_slice());
        assert_eq!(&out.bytes[tail_len..], expected_close.as_slice());

        // Wire flush with the already-sent prefix replayed first.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        let mut peer = listener.accept().unwrap().0;
        client.set_nonblocking(true).unwrap();
        client
            .write_all(&original[..100])
            .expect("write the already-sent prefix");

        let flushed = out
            .flush(&mut client, StreamDeadline::Unbounded)
            .expect("flush the truncated overflow queue");
        assert_eq!(flushed, tail_len + expected_close.len());

        let total = 100 + tail_len + expected_close.len();
        let mut received = vec![0_u8; total];
        std::io::Read::read_exact(&mut peer, &mut received).expect("peer reads the stream");

        // The first chunk frame is reconstructed whole (prefix + tail).
        assert_eq!(&received[..first_end], &original[..first_end]);
        // The stream is exactly the first chunk frame followed by the Close.
        let close_start = first_end;
        assert_eq!(received.len(), close_start + expected_close.len());
        assert_eq!(&received[close_start..], expected_close.as_slice());
        assert_eq!(received[close_start], 0x88);
        assert_eq!(
            received[close_start + 1],
            u8::try_from(close_payload.len()).expect("close payload is 23 bytes"),
            "Close length byte"
        );
        assert_eq!(
            u16::from_be_bytes([received[close_start + 2], received[close_start + 3]]),
            CLOSE_TOO_BIG,
            "wire Close code must be 1009"
        );
        assert_eq!(
            &received[close_start + 4..],
            b"outbound queue limit",
            "wire Close reason"
        );
    }

    #[test]
    fn first_connection_header_rule_table() {
        // P1-2 parity with tiny_http 0.12's FIRST Connection header lookup:
        // only `header_values(request, "Connection").first()` is inspected;
        // comma tokens are split and strict-OWS trimmed before an exact
        // case-insensitive `upgrade` match.
        assert!(first_connection_is_upgrade(&["upgrade"]));
        assert!(first_connection_is_upgrade(&["Upgrade"]));
        assert!(first_connection_is_upgrade(&["UPGRADE"]));
        assert!(first_connection_is_upgrade(&["keep-alive, Upgrade"]));
        assert!(first_connection_is_upgrade(&["upgrade, keep-alive"]));
        assert!(first_connection_is_upgrade(&["  upgrade  "]));
        assert!(first_connection_is_upgrade(&["\tupgrade\t"]));
        assert!(first_connection_is_upgrade(&["keep-alive ,\tupgrade"]));
        assert_eq!(trim_ows("  \t upgrade \t "), "upgrade");
        assert_eq!(trim_ows(" \t"), "");

        // A second Connection header is never inspected (first-header rule).
        assert!(!first_connection_is_upgrade(&["keep-alive", "upgrade"]));
        // Exact-token semantics: loose substring lookalikes do not match.
        assert!(!first_connection_is_upgrade(&["keep-alive"]));
        assert!(!first_connection_is_upgrade(&["upgradex"]));
        assert!(!first_connection_is_upgrade(&["x-upgrade"]));
        assert!(!first_connection_is_upgrade(&[""]));
        assert!(!first_connection_is_upgrade(&[" , "]));
        assert!(!first_connection_is_upgrade(&["keep-alive, ,"]));
    }

    #[test]
    fn r6_ticket_body_length_matches_table() {
        // R6 P1-2: the ticket handler accepts an exactly-declared body and
        // terminal-400s every mismatch (truncated sender or framing desync).
        for (declared, actual, expected) in [
            (0usize, 0usize, true),
            (1, 1, true),
            (4096, 4096, true),
            (4096, 4095, false),
            (4096, 4097, false),
            (10, 0, false),
            (0, 1, false),
            (usize::MAX, usize::MAX, true),
            (usize::MAX, usize::MAX - 1, false),
        ] {
            assert_eq!(
                ticket_body_length_matches(declared, actual),
                expected,
                "declared={declared} actual={actual}"
            );
        }
    }

    // R15-3 added the fatal-abort mask rows; R16-1 refines them to the
    // drain-cap latch (`client_abort_drain_capped`): while the post-abort
    // receive drain is active client IN stays requested so unread bytes/FIN
    // are consumed orderly; only the cap (or a real FIN) drops IN. The pure
    // matrix is intentionally one exhaustive table.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn r6_session_poll_interest_mask_table() {
        use rustix::event::PollFlags;

        const IN: PollFlags = PollFlags::IN;
        const OUT: PollFlags = PollFlags::OUT;
        const EMPTY: PollFlags = PollFlags::empty();
        const HW: usize = OUTPUT_HIGH_WATER;

        // Default live session: client wants IN (read) only; herdr wants IN
        // (terminal output) because no close is sent, the stream is live and
        // the browser queue is below the high-water mark; herdr fd is pushed.
        let (client_events, herdr_events, push_herdr) =
            session_poll_interest(SessionPollState::default());
        assert_eq!(client_events, IN);
        assert_eq!(herdr_events, IN);
        assert!(push_herdr);

        // Client half-close (FIN seen): client IN is dropped; the read gate
        // is additionally masked by client_read_eof in run_session.
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_read_eof: true,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, EMPTY);

        // Pending browser output adds client OUT even with read EOF (tail
        // flush of the echo/Close must keep draining).
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_read_eof: true,
            client_out_bytes: 1,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, OUT);
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_out_bytes: 128,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, IN | OUT);

        // R16-1: after a fatal parse abort the decode direction is dead but
        // the orderly teardown still drains the kernel receive queue. While
        // the drain is active (not EOF, cap not reached) client IN MUST stay
        // requested: poll wakes on the remaining malformed bytes / peer FIN
        // and `drain_aborted_client` consumes them, preventing the RST that
        // would otherwise wipe the flushed Close tail.
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_abort_drain_capped: false,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, IN);
        // Active drain with the terminal Close still queued asks for both
        // read (drain) and write (Close flush) readiness.
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_abort_drain_capped: false,
            client_out_bytes: 1,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, IN | OUT);
        // Reaching the 1 MiB discard cap drops IN (the session exits through
        // the capped arm); with no queued output the fd carries no interest.
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_abort_drain_capped: true,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, EMPTY);
        // The terminal Close still queued for flush keeps OUT even after the
        // cap dropped IN; once flushed the run_session exit verdict returns.
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_abort_drain_capped: true,
            client_out_bytes: 1,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, OUT);
        // A real FIN plus the cap combines the same IN omission.
        let (client_events, _, _) = session_poll_interest(SessionPollState {
            client_read_eof: true,
            client_abort_drain_capped: true,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, EMPTY);

        // Herdr IN backpressure arm: boundary at OUTPUT_HIGH_WATER.
        let (_, herdr_events, _) = session_poll_interest(SessionPollState {
            client_out_bytes: HW - 1,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, IN);
        let (_, herdr_events, _) = session_poll_interest(SessionPollState {
            client_out_bytes: HW,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, EMPTY);
        let (_, herdr_events, _) = session_poll_interest(SessionPollState {
            client_out_bytes: HW + 1,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, EMPTY);

        // close_sent / herdr EOF independently suppress herdr IN.
        let (_, herdr_events, push) = session_poll_interest(SessionPollState {
            close_sent: true,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, EMPTY);
        assert!(!push);
        let (_, herdr_events, push) = session_poll_interest(SessionPollState {
            herdr_eof: true,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, EMPTY);
        assert!(!push);

        // Queued herdr outbound (CLOSE/credit) requests OUT even when IN is
        // suppressed, and the fd is still pushed.
        let (_, herdr_events, push) = session_poll_interest(SessionPollState {
            client_out_bytes: HW,
            close_sent: true,
            herdr_eof: true,
            herdr_outbound_pending: true,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, OUT);
        assert!(push);
        let (_, herdr_events, push) = session_poll_interest(SessionPollState {
            herdr_outbound_pending: true,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, IN | OUT);
        assert!(push);

        // A dead herdr is never polled even if the helper would otherwise
        // compute interest (defense in depth at the call site).
        let (_, herdr_events, push) = session_poll_interest(SessionPollState {
            herdr_dead: true,
            herdr_outbound_pending: true,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, IN | OUT);
        assert!(!push);
        let (_, herdr_events, push) = session_poll_interest(SessionPollState {
            herdr_dead: true,
            ..SessionPollState::default()
        });
        assert_eq!(herdr_events, IN);
        assert!(!push);

        // Combined P2-3 half-close state: client read EOF with tail output
        // pending (client OUT), herdr close queued and flushing (herdr OUT),
        // no herdr IN because close_sent is true.
        let (client_events, herdr_events, push) = session_poll_interest(SessionPollState {
            client_read_eof: true,
            client_out_bytes: 64,
            close_sent: true,
            herdr_outbound_pending: true,
            ..SessionPollState::default()
        });
        assert_eq!(client_events, OUT);
        assert_eq!(herdr_events, OUT);
        assert!(push);
    }

    /// R6 P2-3/P2-2 behavioral harness: a minimal mock herdr core speaking
    /// the framed hello + `terminal.attach` handshake and the 9-byte wire
    /// protocol. The helper performs the handshake, answers the attach on
    /// channel 0 with negotiated channel 7, and sends the initial RESIZE
    /// (80x24) before invoking `after_reply` on the mock thread. Every wire
    /// frame the session sends is recorded as `(channel, kind, payload)`.
    static R6_MOCK_SOCKET_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// Private 0700 scratch directory under a short canonical root (`/tmp`
    /// when it exists, else `std::env::temp_dir()`) so the mock herdr
    /// socket stays under `SUN_LEN` even with a ~92-byte `TMPDIR`.
    ///
    /// Created atomically and exclusively (a predictable name already
    /// present in the shared `/tmp`, symlink included, makes us retry with
    /// a fresh sequence rather than reuse it) and removed by the RAII guard
    /// on drop, including when the test panics before the manual cleanup.
    struct R6Scratch(std::path::PathBuf);

    impl R6Scratch {
        fn create() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let root = if std::path::Path::new("/tmp").is_dir() {
                std::fs::canonicalize("/tmp").unwrap_or_else(|_| std::path::PathBuf::from("/tmp"))
            } else {
                std::env::temp_dir()
            };
            for _ in 0..32 {
                let seq = R6_MOCK_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = root.join(format!("sp-r6-{}-{seq}", std::process::id()));
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => return Self(dir),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        panic!("create the mock herdr scratch {}: {error}", dir.display())
                    }
                }
            }
            panic!(
                "could not allocate a unique mock herdr scratch under {}",
                root.display()
            )
        }
    }

    impl std::ops::Deref for R6Scratch {
        type Target = std::path::Path;

        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for R6Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn r6_mock_wire_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(9 + payload.len());
        frame.extend_from_slice(&channel.to_le_bytes());
        frame.push(kind);
        frame.extend_from_slice(
            &(u32::try_from(payload.len()).expect("mock payload fits u32")).to_le_bytes(),
        );
        frame.extend_from_slice(payload);
        frame
    }

    fn r6_contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    /// Recorded mock-herdr wire frames: `(channel, kind, payload)`.
    type R6FrameLog = Vec<(u32, u8, Vec<u8>)>;
    type R6MockFrames = Arc<Mutex<R6FrameLog>>;

    fn spawn_r6_mock_herdr<F>(
        after_reply: F,
    ) -> (
        std::path::PathBuf,
        R6Scratch,
        R6MockFrames,
        std::thread::JoinHandle<()>,
    )
    where
        F: FnOnce(&mut std::os::unix::net::UnixStream, &R6MockFrames) + Send + 'static,
    {
        spawn_r6_mock_herdr_mode(false, after_reply)
    }

    /// Mode-parameterized mock herdr core. `interactive == false` reproduces
    /// the historical observe handshake (`observe:true`, resize notifications,
    /// boundary RESIZE 80x24); `interactive == true` asserts the native
    /// `observe:false` request, replies with `resize_notifications:false` and
    /// skips the boundary RESIZE (the real core sends first paint directly).
    fn spawn_r6_mock_herdr_mode<F>(
        interactive: bool,
        after_reply: F,
    ) -> (
        std::path::PathBuf,
        R6Scratch,
        R6MockFrames,
        std::thread::JoinHandle<()>,
    )
    where
        F: FnOnce(&mut std::os::unix::net::UnixStream, &R6MockFrames) + Send + 'static,
    {
        use std::os::unix::net::UnixListener;

        // The RAII guard exists before the listener binds, so a panic during
        // setup can never leak the scratch directory in the shared /tmp.
        let dir = R6Scratch::create();
        let sock_path = dir.join("herdr.sock");
        assert!(
            sock_path.as_os_str().len() < 100,
            "mock herdr socket path must stay under SUN_LEN: {}",
            sock_path.display()
        );
        let listener = UnixListener::bind(&sock_path).expect("bind mock herdr socket");
        let frames: R6MockFrames = Arc::new(Mutex::new(Vec::new()));
        let frames_for_thread = Arc::clone(&frames);
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("mock herdr accept");

            // Framed hello line.
            let mut hello_line = Vec::new();
            let mut byte = [0_u8; 1];
            loop {
                conn.read_exact(&mut byte).expect("read hello byte");
                if byte[0] == b'\n' {
                    break;
                }
                hello_line.push(byte[0]);
            }
            let hello: Value = serde_json::from_slice(&hello_line).expect("hello json");
            assert_eq!(hello["method"], "hello");
            assert_eq!(hello["params"]["generation"], 1);
            assert_eq!(hello["params"]["framed"], true);
            conn.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
            )
            .expect("write hello reply");

            // Channel-0 DATA frame carrying terminal.attach JSON.
            let mut header = [0_u8; 9];
            conn.read_exact(&mut header)
                .expect("read attach wire header");
            assert_eq!(u32::from_le_bytes(header[0..4].try_into().unwrap()), 0);
            assert_eq!(header[4], 0, "attach request is WIRE_DATA");
            let payload_len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
            let mut attach_payload = vec![0_u8; payload_len];
            conn.read_exact(&mut attach_payload)
                .expect("read attach payload");
            let attach: Value = serde_json::from_slice(&attach_payload).expect("attach json");
            assert_eq!(attach["method"], "terminal.attach");
            assert_eq!(
                attach["params"]["observe"], !interactive,
                "mock handshake mode must match the opened stream"
            );
            assert_eq!(attach["params"]["resize_notifications"], !interactive);

            // Attach reply: negotiated channel 7.
            let reply = format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"channel":7,"resize_notifications":{}}}}}"#,
                !interactive
            );
            conn.write_all(&r6_mock_wire_frame(0, 0, reply.as_bytes()))
                .expect("write attach channel reply");
            if !interactive {
                // Initial RESIZE on channel 7: cols=80 (u16LE), rows=24 (u16LE).
                conn.write_all(&r6_mock_wire_frame(7, 3, &[80_u8, 0, 24, 0]))
                    .expect("write initial resize");
            }
            conn.flush().expect("flush mock handshake frames");

            after_reply(&mut conn, &frames_for_thread);
        });
        (sock_path, dir, frames, handle)
    }

    /// Read and record complete wire frames from the mock core, either stopping
    /// once a WIRE_CLOSE (kind 2) is observed or continuing through socket EOF.
    fn r6_mock_read_frames(
        conn: &mut std::os::unix::net::UnixStream,
        frames: &R6MockFrames,
        stop_on_close: bool,
    ) {
        let mut pending = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match conn.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    pending.extend_from_slice(&buf[..read]);
                    while pending.len() >= 9 {
                        let frame_len =
                            u32::from_le_bytes(pending[5..9].try_into().unwrap()) as usize;
                        if pending.len() < 9 + frame_len {
                            break;
                        }
                        let channel = u32::from_le_bytes(pending[0..4].try_into().unwrap());
                        let kind = pending[4];
                        let payload = pending[9..9 + frame_len].to_vec();
                        pending.drain(..9 + frame_len);
                        frames.lock().unwrap().push((channel, kind, payload));
                        if stop_on_close && kind == 2 {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Read and record complete wire frames from the mock core until a
    /// WIRE_CLOSE (kind 2) on the negotiated channel is observed.
    fn r6_mock_read_until_close(conn: &mut std::os::unix::net::UnixStream, frames: &R6MockFrames) {
        r6_mock_read_frames(conn, frames, true);
    }

    /// Read and record all wire frames from the mock core through socket EOF.
    fn r6_mock_read_until_eof(conn: &mut std::os::unix::net::UnixStream, frames: &R6MockFrames) {
        r6_mock_read_frames(conn, frames, false);
    }

    fn r6_run_observe_input_case(
        frame: Vec<u8>,
        expected_kind: u8,
    ) -> (WsOut, R6FrameLog, R6FrameLog, u64, bool) {
        let (sock_path, _dir, recorded, mock) = spawn_r6_mock_herdr(r6_mock_read_until_eof);
        let mut herdr = HerdrAttachStream::open(&sock_path, "t1", 80, 24)
            .expect("open observe session to mock herdr");
        let mut decoder = WsDecoder::new(frame).expect("client frame fits decoder cap");
        let mut out = WsOut::default();
        let mut close_sent = false;
        let mut closing = None;
        let mut client_echoed_close = false;
        let mut pending_ack = 4;
        let mut ack_stall_since = None;
        let mut protocol_failure = None;
        let mut herdr_dead = false;
        let failed = {
            let mut ctx = ClientEventCtx {
                out: &mut out,
                herdr: &mut herdr,
                close_sent: &mut close_sent,
                closing: &mut closing,
                client_echoed_close: &mut client_echoed_close,
                pending_ack: &mut pending_ack,
                ack_stall_since: &mut ack_stall_since,
                protocol_failure: &mut protocol_failure,
                herdr_dead: &mut herdr_dead,
                mode: AttachMode::Observe,
            };
            ctx.drain(&mut decoder)
        };
        assert!(!failed, "input policy close is not a protocol failure");
        herdr.flush_outbound().expect("flush herdr control frame");

        // Require the expected control frame (CREDIT for ACK or CLOSE for policy
        // rejection) BEFORE dropping `herdr`, since Drop also emits CLOSE.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut pre_drop = None;
        while Instant::now() < deadline {
            let snap = recorded.lock().expect("recorded frames").clone();
            if snap
                .iter()
                .any(|(ch, k, _)| (*ch, *k) == (7, expected_kind))
            {
                pre_drop = Some(snap);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let pre_drop = pre_drop.unwrap_or_else(|| {
            panic!(
                "expected control frame kind {expected_kind} before dropping herdr: {:?}",
                recorded.lock().expect("recorded frames")
            )
        });

        drop(herdr);
        mock.join().expect("mock herdr thread");
        let all_frames = recorded.lock().expect("recorded frames").clone();
        (out, pre_drop, all_frames, pending_ack, close_sent)
    }

    #[test]
    fn observe_input_ack_and_policy_close_never_forward_data() {
        fn assert_no_terminal_data(frames: &R6FrameLog) {
            assert!(
                frames
                    .iter()
                    .all(|(channel, kind, _)| *channel != 7 || *kind != 0),
                "observe input was forwarded as terminal DATA: {frames:?}"
            );
        }

        let ack = masked_frame(OP_TEXT, true, br#"{"type":"ack","bytes":4}"#, [1, 2, 3, 4]);
        let (out, pre_drop, all_frames, pending_ack, close_sent) =
            r6_run_observe_input_case(ack, 1);
        assert_eq!(pending_ack, 0);
        assert!(!close_sent);
        assert!(out.bytes.is_empty(), "ACK emits no browser frame");
        assert!(pre_drop.iter().any(|(channel, kind, payload)| {
            (*channel, *kind, payload.as_slice()) == (7, 1, &4_u32.to_le_bytes()[..])
        }));
        assert_no_terminal_data(&all_frames);

        for (label, opcode, payload) in [
            ("invalid-text", OP_TEXT, &b"not-an-ack"[..]),
            ("binary", OP_BINARY, &[0x00, 0x01, 0x02]),
        ] {
            let frame = masked_frame(opcode, true, payload, [5, 6, 7, 8]);
            let (out, pre_drop, all_frames, _, close_sent) = r6_run_observe_input_case(frame, 2);
            assert!(close_sent, "{label} closes the browser side");
            assert_eq!(out.bytes[0] & 0x0f, OP_CLOSE, "{label}");
            assert_eq!(
                &out.bytes[2..4],
                &CLOSE_POLICY.to_be_bytes(),
                "{label} uses 1008 CLOSE_POLICY"
            );
            assert!(
                pre_drop
                    .iter()
                    .any(|(channel, kind, _)| (*channel, *kind) == (7, 2)),
                "{label} queues herdr CLOSE before Drop"
            );
            assert_no_terminal_data(&all_frames);
        }
    }

    // ── Native interactive terminal upgrade (ttyd-style) ──────────────────

    #[test]
    fn ticket_mode_body_and_stream_dims_parsing() {
        assert_eq!(parse_ticket_mode_body(b"").unwrap(), AttachMode::Observe);
        assert_eq!(parse_ticket_mode_body(b"{}").unwrap(), AttachMode::Observe);
        assert_eq!(
            parse_ticket_mode_body(br#"{"mode":"observe"}"#).unwrap(),
            AttachMode::Observe
        );
        assert_eq!(
            parse_ticket_mode_body(br#"{"mode":"interactive"}"#).unwrap(),
            AttachMode::Interactive
        );
        assert_eq!(
            parse_ticket_mode_body(br#"{"mode":""}"#).unwrap(),
            AttachMode::Observe
        );
        assert!(parse_ticket_mode_body(b"not json").is_err());
        assert!(parse_ticket_mode_body(b"[]").is_err());
        assert!(parse_ticket_mode_body(br#"{"mode":"rw"}"#).is_err());
        // deny_unknown_fields keeps the ticket body a strict mode envelope.
        assert!(parse_ticket_mode_body(br#"{"mode":"interactive","extra":1}"#).is_err());
        assert_eq!(AttachMode::Observe.wire(), "observe");
        assert_eq!(AttachMode::Interactive.wire(), "interactive");
        assert!(!AttachMode::Observe.is_interactive());
        assert!(AttachMode::Interactive.is_interactive());
        assert_eq!(
            AttachMode::parse_wire("interactive"),
            Some(AttachMode::Interactive)
        );
        assert_eq!(AttachMode::parse_wire("INTERACTIVE"), None);

        assert_eq!(parse_attach_stream_dims(""), (DEFAULT_COLS, DEFAULT_ROWS));
        assert_eq!(parse_attach_stream_dims("cols=120&rows=40"), (120, 40));
        assert_eq!(parse_attach_stream_dims("rows=48&cols=160"), (160, 48));
        // Out-of-range values clamp to the gateway bounds; garbage is ignored.
        assert_eq!(
            parse_attach_stream_dims("cols=99999&rows=99999"),
            (512, 256)
        );
        assert_eq!(
            parse_attach_stream_dims("cols=abc&rows=40"),
            (DEFAULT_COLS, 40)
        );
    }

    #[test]
    fn client_control_parser_applies_mode_policy_and_bounds() {
        // ACK is legal in both modes and keeps its strict shape.
        assert_eq!(
            parse_client_control(br#"{"type":"ack","bytes":42}"#, AttachMode::Observe).unwrap(),
            ClientControl::Ack(42)
        );
        assert_eq!(
            parse_client_control(br#"{"type":"ack","bytes":0}"#, AttachMode::Interactive).unwrap(),
            ClientControl::Ack(0)
        );
        assert!(parse_client_control(br#"{"type":"ack"}"#, AttachMode::Observe).is_err());
        assert!(
            parse_client_control(br#"{"type":"ack","bytes":1.5}"#, AttachMode::Observe).is_err()
        );
        assert!(
            parse_client_control(br#"{"type":"ack","bytes":1,"x":2}"#, AttachMode::Observe)
                .is_err()
        );

        // INPUT / RESIZE are rejected on observe tickets (the session closes 1008).
        assert!(
            parse_client_control(br#"{"type":"input","data":"ls"}"#, AttachMode::Observe).is_err()
        );
        assert!(
            parse_client_control(
                br#"{"type":"resize","cols":120,"rows":40}"#,
                AttachMode::Observe
            )
            .is_err()
        );

        // Interactive accepts well-formed frames.
        assert_eq!(
            parse_client_control(
                br#"{"type":"input","data":"\u0003"}"#,
                AttachMode::Interactive
            )
            .unwrap(),
            ClientControl::Input("\u{3}".to_string())
        );
        assert_eq!(
            parse_client_control(
                br#"{"type":"resize","cols":500,"rows":200}"#,
                AttachMode::Interactive
            )
            .unwrap(),
            ClientControl::Resize {
                cols: 500,
                rows: 200
            }
        );
        // Bounds and shape.
        assert!(
            parse_client_control(br#"{"type":"input","data":""}"#, AttachMode::Interactive)
                .is_err()
        );
        assert!(
            parse_client_control(br#"{"type":"input","data":123}"#, AttachMode::Interactive)
                .is_err()
        );
        assert!(
            parse_client_control(
                br#"{"type":"input","data":"x","y":1}"#,
                AttachMode::Interactive
            )
            .is_err()
        );
        for bad in [
            br#"{"type":"resize","cols":1,"rows":40}"#.as_slice(),
            br#"{"type":"resize","cols":501,"rows":40}"#,
            br#"{"type":"resize","cols":120,"rows":1}"#,
            br#"{"type":"resize","cols":120,"rows":201}"#,
            br#"{"type":"resize","cols":0,"rows":24}"#,
        ] {
            assert!(
                parse_client_control(bad, AttachMode::Interactive).is_err(),
                "resize bound must reject {bad:?}"
            );
        }
        assert!(
            parse_client_control(br#"{"type":"frobnicate"}"#, AttachMode::Interactive).is_err()
        );
        // A 64 KiB data payload is accepted; one byte over is rejected.
        let ok_data = "x".repeat(MAX_INPUT_DATA_BYTES);
        let ok_frame = serde_json::json!({"type":"input","data": ok_data}).to_string();
        assert!(parse_client_control(ok_frame.as_bytes(), AttachMode::Interactive).is_ok());
        let big_data = "x".repeat(MAX_INPUT_DATA_BYTES + 1);
        let big_frame = serde_json::json!({"type":"input","data": big_data}).to_string();
        assert!(parse_client_control(big_frame.as_bytes(), AttachMode::Interactive).is_err());
    }

    #[test]
    fn observe_mode_input_and_resize_frames_close_1008_without_forwarding() {
        for (label, frame) in [
            (
                "input",
                masked_frame(
                    OP_TEXT,
                    true,
                    br#"{"type":"input","data":"ls -la\n"}"#,
                    [1, 2, 3, 4],
                ),
            ),
            (
                "resize",
                masked_frame(
                    OP_TEXT,
                    true,
                    br#"{"type":"resize","cols":120,"rows":40}"#,
                    [5, 6, 7, 8],
                ),
            ),
        ] {
            let (out, pre_drop, all_frames, _, close_sent) = r6_run_observe_input_case(frame, 2);
            assert!(close_sent, "{label} must arm the policy close");
            assert_eq!(out.bytes[0] & 0x0f, OP_CLOSE, "{label}");
            assert_eq!(
                &out.bytes[2..4],
                &CLOSE_POLICY.to_be_bytes(),
                "{label} must use 1008 CLOSE_POLICY"
            );
            assert!(
                pre_drop
                    .iter()
                    .any(|(channel, kind, _)| (*channel, *kind) == (7, WIRE_CLOSE)),
                "{label} queues herdr CLOSE before Drop"
            );
            assert!(
                all_frames.iter().all(|(channel, kind, _)| !(*channel == 7
                    && matches!(*kind, WIRE_DATA | WIRE_RESIZE))),
                "{label} observe session must never forward DATA/RESIZE: {all_frames:?}"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // end-to-end handshake + frame assertions
    fn interactive_run_session_forwards_input_resize_and_reports_interactive_ready() {
        use std::net::TcpListener;

        // Interactive mock core: handshake asserts observe:false (via the mode
        // helper), emits first paint, then records uplink frames; once it sees
        // the browser RESIZE it ends the terminal with a WIRE_CLOSE("done").
        let (sock_path, _dir, mock_frames, mock) =
            spawn_r6_mock_herdr_mode(true, |conn, frames| {
                conn.write_all(&r6_mock_wire_frame(7, WIRE_DATA, b"interactive-prompt"))
                    .expect("mock writes first paint");
                conn.flush().expect("mock flush paint");
                let mut pending = Vec::new();
                let mut buf = [0_u8; 4096];
                let mut signaled_close = false;
                loop {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            pending.extend_from_slice(&buf[..read]);
                            while pending.len() >= 9 {
                                let frame_len =
                                    u32::from_le_bytes(pending[5..9].try_into().expect("4"))
                                        as usize;
                                if pending.len() < 9 + frame_len {
                                    break;
                                }
                                let channel =
                                    u32::from_le_bytes(pending[0..4].try_into().expect("4"));
                                let kind = pending[4];
                                let payload = pending[9..9 + frame_len].to_vec();
                                pending.drain(..9 + frame_len);
                                frames.lock().unwrap_or_else(PoisonError::into_inner).push((
                                    channel,
                                    kind,
                                    payload.clone(),
                                ));
                                if channel == 7 && kind == WIRE_CLOSE {
                                    return;
                                }
                                if !signaled_close && channel == 7 && kind == WIRE_RESIZE {
                                    signaled_close = true;
                                    conn.write_all(&r6_mock_wire_frame(7, WIRE_CLOSE, b"done"))
                                        .expect("mock writes terminal close");
                                    conn.flush().expect("mock flush close");
                                }
                            }
                        }
                    }
                }
            });

        let mut herdr = HerdrAttachStream::open_with_mode(&sock_path, "t1", 100, 30, true)
            .expect("open interactive attach against mode mock");
        assert!(herdr.is_interactive());

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind session listener");
        let peer_addr = listener.local_addr().expect("listener addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");

        // Browser driver: send the native input + resize immediately, then
        // drain server frames and echo the Close once the terminal closes.
        let driver = std::thread::spawn(move || {
            let mut browser = browser;
            let _ = browser.set_read_timeout(Some(Duration::from_secs(15)));
            let mask = [0x11_u8, 0x22, 0x33, 0x44];
            let mut piped = Vec::new();
            piped.extend(masked_frame(
                OP_TEXT,
                true,
                br#"{"type":"input","data":"ls\n"}"#,
                mask,
            ));
            piped.extend(masked_frame(
                OP_TEXT,
                true,
                br#"{"type":"resize","cols":120,"rows":40}"#,
                mask,
            ));
            browser
                .write_all(&piped)
                .expect("browser sends input+resize");
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 4096];
            let mut close_replied = false;
            loop {
                match browser.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        seen.extend_from_slice(&chunk[..read]);
                        if !close_replied && r6_contains(&seen, &[0x88, 0x06, 0x03, 0xE8]) {
                            close_replied = true;
                            let echo = masked_frame(
                                OP_CLOSE,
                                true,
                                &[0x03, 0xE8],
                                [0x11, 0x22, 0x33, 0x44],
                            );
                            let _ = browser.write_all(&echo);
                        }
                    }
                }
            }
            seen
        });

        let started = Instant::now();
        run_session_with_mode(
            client,
            &mut herdr,
            Vec::new(),
            "t1",
            StreamDeadline::Unbounded,
            AttachMode::Interactive,
            100,
            30,
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "interactive session must close promptly via the close handshake"
        );

        let seen = driver.join().expect("browser driver joined");
        let messages = r7_parse_ws_messages(&seen);
        assert!(
            !messages.is_empty(),
            "browser must receive ready/output/close: {seen:?}"
        );
        match &messages[0] {
            R7WsMessage::Text(text) => {
                let ready: Value = serde_json::from_slice(text).expect("ready JSON");
                assert_eq!(ready["type"], "ready");
                assert_eq!(ready["mode"], "interactive");
                assert_eq!(ready["address"], "t1");
                assert_eq!(ready["cols"], 100);
                assert_eq!(ready["rows"], 30);
            }
            other => panic!("first message must be interactive ready TEXT, got {other:?}"),
        }
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, R7WsMessage::Binary(bytes) if bytes == b"interactive-prompt")),
            "first paint binary must reach the browser: {messages:?}"
        );
        match messages.last() {
            Some(R7WsMessage::Close(code, reason)) => {
                assert_eq!(*code, 1000);
                assert_eq!(reason, b"done");
            }
            other => panic!("last message must be the 1000 close, got {other:?}"),
        }

        drop(herdr);
        mock.join().expect("interactive mock herdr thread joined");
        let recorded = mock_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            recorded.iter().any(|(channel, kind, payload)| *channel == 7
                && *kind == WIRE_DATA
                && payload == b"ls\n"),
            "raw stdin must reach the mock herdr channel: {recorded:?}"
        );
        assert!(
            recorded.iter().any(|(channel, kind, payload)| *channel == 7
                && *kind == WIRE_RESIZE
                && payload == &[120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat()),
            "u16le resize must reach the mock herdr channel: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _)| *channel == 7 && *kind == WIRE_CLOSE),
            "session close must reach the mock herdr: {recorded:?}"
        );
    }

    /// Minimal line-JSON-RPC + framed-attach combined mock for the ticket
    /// HTTP matrix. `labels` is returned by `terminal.get` (use
    /// `{"spawn.control":"observe_only"}` for the refusal case).
    fn spawn_ticket_herdr_mock(
        labels: Value,
    ) -> (
        std::path::PathBuf,
        R6Scratch,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::BufRead as _;
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = R6Scratch::create();
        let sock_path = dir.join("ticket-herdr.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind ticket mock socket");
        // Nonblocking accept so the loop can observe the shutdown flag and the
        // test can join the thread deterministically (the ticket flow opens
        // one terminal.get connection plus, for controllable targets, one
        // framed attach-probe connection).
        listener
            .set_nonblocking(true)
            .expect("set ticket mock listener nonblocking");
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_thread = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            loop {
                if shutdown_thread.load(Ordering::Relaxed) {
                    break;
                }
                let (mut stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        continue;
                    }
                    Err(_) => break,
                };
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() || first.is_empty() {
                    continue;
                }
                let req: Value = serde_json::from_str(&first).unwrap_or(Value::Null);
                if req["method"].as_str() == Some("hello") {
                    // Framed attach probe (the ticket handler's observability
                    // probe opens observe mode and drops immediately).
                    let _ = stream.write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
                );
                    let mut header = [0_u8; 9];
                    if stream.read_exact(&mut header).is_err() {
                        continue;
                    }
                    let len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
                    let mut payload = vec![0_u8; len];
                    if stream.read_exact(&mut payload).is_err() {
                        continue;
                    }
                    let reply =
                    br#"{"jsonrpc":"2.0","id":1,"result":{"channel":7,"resize_notifications":true}}"#;
                    let _ = stream.write_all(&r6_mock_wire_frame(0, WIRE_DATA, reply));
                    let _ = stream.write_all(&r6_mock_wire_frame(7, WIRE_RESIZE, &[80, 0, 24, 0]));
                    let _ = stream.flush();
                    // Drain until the probe's Drop closes the socket.
                    let mut buf = [0_u8; 4096];
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                    }
                } else {
                    // Line JSON-RPC (terminal.get controllability gate).
                    let result = json!({ "address": "t1", "labels": labels, "state": "live" });
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": result,
                    });
                    let _ = stream.write_all(format!("{resp}\n").as_bytes());
                    let _ = stream.flush();
                }
            }
        });
        (sock_path, dir, shutdown, handle)
    }

    fn ticket_matrix_shared(
        port: u16,
        server: &crate::serve::transport::BoundServer,
        token: Option<&str>,
        agent_socket: Option<std::path::PathBuf>,
    ) -> Shared {
        Shared {
            web: std::env::temp_dir(),
            token: token.map(str::to_owned),
            port: Some(port),
            hosts: crate::serve::server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Shared::pools_from_owner(None),
            agent_socket,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            gateway_bridge: None,
            device_cache: Arc::new(crate::serve::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::super::subscriptions::Store::in_memory(),
            peers: server.peers(),
        }
    }

    /// Open the front-relay connection and write one ticket POST. The caller
    /// then drives `server.recv()` + `handle_ticket` and reads the response
    /// from the returned stream (the handler writes it only after it runs).
    fn ticket_matrix_connect(
        port: u16,
        authorization: Option<&str>,
        body: &[u8],
    ) -> std::net::TcpStream {
        use std::fmt::Write as _;
        use std::net::TcpStream;
        let mut raw = TcpStream::connect(("127.0.0.1", port)).expect("ticket client connects");
        let mut wire = format!(
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n",
            body.len()
        );
        if let Some(value) = authorization {
            let _ = write!(wire, "Authorization: {value}\r\n");
        }
        wire.push_str("\r\n");
        raw.write_all(wire.as_bytes())
            .expect("write ticket request head");
        raw.write_all(body).expect("write ticket body");
        raw.flush().expect("flush ticket request");
        raw
    }

    #[test]
    #[allow(clippy::too_many_lines)] // four sequential authz matrix cases with mock servers
    fn ticket_interactive_authorization_viewer_403_observe_only_409_and_operator_200() {
        // Case A: a read-only sv1 viewer requesting interactive is 403 before
        // any terminal lookup.
        let master = "ticket-interactive-master-secret-0123456789";
        let now_secs = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let (viewer_token, _exp) =
            crate::serve::auth_token::mint_viewer_token(master, now_secs, 3_600)
                .expect("mint viewer token");
        let server = crate::serve::transport::BoundServer::bind("127.0.0.1:0")
            .expect("bind ticket matrix relay A");
        let port = server.address().port();
        let shared = ticket_matrix_shared(port, &server, Some(master), None);
        let mut raw = ticket_matrix_connect(
            port,
            Some(&format!("Bearer {viewer_token}")),
            br#"{"mode":"interactive"}"#,
        );
        let request = server.recv().expect("relay yields ticket request A");
        let result = handle_ticket(request, "", "t1", &shared);
        assert!(
            result.is_ok(),
            "handle_ticket writes its own 403: {result:?}"
        );
        let response = r7_read_one_http_response(&mut raw);
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.lines()
                .next()
                .unwrap_or("")
                .starts_with("HTTP/1.1 403"),
            "viewer interactive must be 403: {text:?}"
        );
        assert!(
            text.contains("read-only"),
            "403 must name the read-only role: {text}"
        );
        drop(raw);
        drop(shared);
        drop(server);

        // Case B: LocalOwner operator + interactive against an observe_only
        // carrier is refused 409 by the controllability gate.
        let (rpc_sock, _scratch, mock_shutdown, mock) =
            spawn_ticket_herdr_mock(json!({ "spawn.control": "observe_only" }));
        let server = crate::serve::transport::BoundServer::bind("127.0.0.1:0")
            .expect("bind ticket matrix relay B");
        let port = server.address().port();
        let shared = ticket_matrix_shared(port, &server, None, Some(rpc_sock));
        let mut raw = ticket_matrix_connect(port, None, br#"{"mode":"interactive"}"#);
        let request = server.recv().expect("relay yields ticket request B");
        let result = handle_ticket(request, "", "t1", &shared);
        assert!(
            result.is_ok(),
            "handle_ticket writes its own 409: {result:?}"
        );
        let response = r7_read_one_http_response(&mut raw);
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.lines()
                .next()
                .unwrap_or("")
                .starts_with("HTTP/1.1 409"),
            "observe_only interactive must be 409: {text:?}"
        );
        assert!(
            text.contains("observe_only"),
            "409 must name observe_only: {text}"
        );
        drop(raw);
        drop(shared);
        drop(server);
        mock_shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
        mock.join().expect("observe_only mock joined");

        // Case C: LocalOwner operator + interactive against a controllable
        // terminal mints a 200 ticket whose envelope reports mode interactive.
        let (rpc_sock, _scratch, mock_shutdown, mock) = spawn_ticket_herdr_mock(json!({}));
        let server = crate::serve::transport::BoundServer::bind("127.0.0.1:0")
            .expect("bind ticket matrix relay C");
        let port = server.address().port();
        let shared = ticket_matrix_shared(port, &server, None, Some(rpc_sock));
        let mut raw = ticket_matrix_connect(port, None, br#"{"mode":"interactive"}"#);
        let request = server.recv().expect("relay yields ticket request C");
        let result = handle_ticket(request, "", "t1", &shared);
        assert!(
            result.is_ok(),
            "handle_ticket writes the 200 ticket: {result:?}"
        );
        let response = r7_read_one_http_response(&mut raw);
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.lines()
                .next()
                .unwrap_or("")
                .starts_with("HTTP/1.1 200"),
            "operator interactive ticket must be 200: {text:?}"
        );
        let body: &[u8] = match text.split_once("\r\n\r\n") {
            Some((_, body)) => body.as_bytes(),
            None => &[],
        };
        let ticket_json: Value = serde_json::from_slice(body).expect("ticket JSON body");
        assert_eq!(ticket_json["mode"], "interactive");
        assert!(
            ticket_json["ticket"]
                .as_str()
                .is_some_and(|t| t.len() == 43)
        );
        drop(raw);
        drop(shared);
        drop(server);
        mock_shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
        mock.join().expect("controllable mock joined");

        // The default (empty body) still mints an observe ticket (back-compat).
        let (rpc_sock, _scratch, mock_shutdown, mock) = spawn_ticket_herdr_mock(json!({}));
        let server = crate::serve::transport::BoundServer::bind("127.0.0.1:0")
            .expect("bind ticket matrix relay D");
        let port = server.address().port();
        let shared = ticket_matrix_shared(port, &server, None, Some(rpc_sock));
        let mut raw = ticket_matrix_connect(port, None, &[]);
        let request = server.recv().expect("relay yields ticket request D");
        let result = handle_ticket(request, "", "t1", &shared);
        assert!(result.is_ok(), "default observe ticket: {result:?}");
        let response = r7_read_one_http_response(&mut raw);
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.lines()
                .next()
                .unwrap_or("")
                .starts_with("HTTP/1.1 200")
        );
        let body: &[u8] = match text.split_once("\r\n\r\n") {
            Some((_, body)) => body.as_bytes(),
            None => &[],
        };
        let ticket_json: Value = serde_json::from_slice(body).expect("ticket JSON body");
        assert_eq!(ticket_json["mode"], "observe");
        drop(raw);
        drop(shared);
        drop(server);
        mock_shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
        mock.join().expect("default mock joined");
    }

    #[test]
    fn r6_run_session_tcp_half_close_piggyback_close_flushes_echo_before_return() {
        use std::net::{Shutdown, TcpListener};

        // Mock core records the session's CLOSE wire frame and holds its end
        // until the half-close path has flushed it.
        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(r6_mock_read_until_close);

        let mut herdr = HerdrAttachStream::open(&sock_path, "t1", 80, 24)
            .expect("HerdrAttachStream::open against mock core");

        // Real TCP loopback pair: `client` is the non-blocking session socket
        // (as leased by the relay); `browser` is the test's WebSocket peer.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let mut browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");

        // A masked client WS Close (code 1000) piggy-backed on the TCP FIN:
        // both bytes and half-close are queued before the session starts.
        let close_frame = masked_frame(OP_CLOSE, true, &[0x03, 0xE8], [0x11, 0x22, 0x33, 0x44]);
        browser
            .write_all(&close_frame)
            .expect("write masked WS close");
        browser
            .shutdown(Shutdown::Write)
            .expect("half-close browser write side");

        // The session must drain the Close echo and return promptly (no 2 s
        // grace wait: a client-initiated close arms wait_echo=false).
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "t1",
            StreamDeadline::Unbounded,
        );

        // The session dropped its client end on return; read the browser tail
        // to EOF and assert the unmasked server Close echo 1000 was flushed.
        browser
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set browser read timeout");
        let mut seen = Vec::new();
        browser
            .read_to_end(&mut seen)
            .expect("read browser tail to EOF");
        assert!(
            r6_contains(&seen, &[0x88, 0x02, 0x03, 0xE8]),
            "expected server Close echo 1000 (88 02 03 e8) in {seen:?}"
        );
        // The echo must be the LAST frame the browser received (the session
        // exits immediately after flushing it).
        assert_eq!(
            &seen[seen.len() - 4..],
            &[0x88, 0x02, 0x03, 0xE8],
            "Close echo must be the final flushed bytes: {seen:?}"
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");

        // The mock core observed the channel-7 WIRE_CLOSE queued by the
        // half-close arm (idempotent with the WS Close event's queue).
        let recorded = mock_frames.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, payload)| *channel == 7 && *kind == 2 && payload.is_empty()),
            "expected channel-7 WIRE_CLOSE, recorded={recorded:?}"
        );
        drop(recorded);
    }

    #[test]
    fn r6_run_session_mock_herdr_eof_emits_ready_and_close_then_returns() {
        use std::net::TcpListener;

        // Coordinate the mock EOF with the browser-observed ready frame so the
        // RESIZE→ready is flushed in its own loop iteration BEFORE the core
        // closes (a same-batch RESIZE+EOF would have begin_close truncate the
        // never-flushed queue by the R4 teardown contract).
        let ready_seen = Arc::new(AtomicBool::new(false));
        let ready_seen_mock = Arc::clone(&ready_seen);
        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(move |_conn, _frames| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready_seen_mock.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            // Returning drops the mock UnixStream -> FIN/EOF to the session.
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "t1", 80, 24)
            .expect("HerdrAttachStream::open against EOF mock core");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let mut browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        browser
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set browser read timeout");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");

        // Concurrent browser reader records the tail and signals once the
        // `ready` frame has actually reached the browser.
        let ready_seen_reader = Arc::clone(&ready_seen);
        let reader = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                match browser.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        seen.extend_from_slice(&chunk[..read]);
                        if r6_contains(&seen, b"\"type\":\"ready\"") {
                            ready_seen_reader.store(true, Ordering::Release);
                        }
                    }
                }
            }
            seen
        });

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "t1",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1500),
            "EOF close should ride the CLOSE_GRACE backstop (~2s), elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "session must return after the grace backstop, elapsed={elapsed:?}"
        );

        let seen = reader.join().expect("browser reader thread joined");
        // The initial RESIZE is translated into the observe `ready` JSON and
        // flushed before the coordinated EOF close.
        assert!(
            r6_contains(&seen, b"\"type\":\"ready\"")
                && r6_contains(&seen, b"\"mode\":\"observe\""),
            "expected ready frame in {seen:?}"
        );
        // Herdr EOF drives an ordered server Close 1000 with the EOF reason.
        assert!(
            r6_contains(&seen, b"terminal connection closed"),
            "expected EOF close reason in {seen:?}"
        );
        assert!(
            r6_contains(&seen, &[0x88, 0x1C, 0x03, 0xE8]),
            "expected Close 1000 + 26-byte reason frame (88 1c 03 e8 ...) in {seen:?}"
        );

        drop(mock_frames);
        drop(herdr);
        mock.join().expect("mock herdr thread joined");
    }

    /// A reader that always fails, for the ticket body error classification.
    struct FailingTicketReader;

    impl io::Read for FailingTicketReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "boom"))
        }
    }

    #[test]
    fn ticket_body_reader_caps_and_classifies() {
        // A small body is returned verbatim.
        let small = b"{}";
        let body = read_ticket_body_from(&mut small.as_slice()).expect("small body ok");
        assert_eq!(body, b"{}");

        // Exactly TICKET_BODY_LIMIT bytes is accepted.
        let exact = vec![b'x'; TICKET_BODY_LIMIT];
        let body = read_ticket_body_from(&mut exact.as_slice()).expect("exact cap ok");
        assert_eq!(body.len(), TICKET_BODY_LIMIT);

        // One byte over the limit is classified TooLarge (the take cap is
        // LIMIT + 1 so the overshoot is observable).
        let over = vec![b'x'; TICKET_BODY_LIMIT + 1];
        match read_ticket_body_from(&mut over.as_slice()) {
            Err(TicketBodyError::TooLarge) => {}
            other => panic!("expected TooLarge, got {other:?}"),
        }

        // A reader failure is classified ReadFailed with the original error.
        match read_ticket_body_from(&mut FailingTicketReader) {
            Err(TicketBodyError::ReadFailed(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            }
            other => panic!("expected ReadFailed, got {other:?}"),
        }
    }

    #[test]
    fn decoder_new_rejects_over_cap_initial_buffer() {
        // The constructor cap mirrors the push cap: an initial pipeline
        // buffer over MAX_CLIENT_BUF fails closed with 1009.
        let huge = vec![0_u8; MAX_CLIENT_BUF + 1];
        let error = WsDecoder::new(huge).expect_err("over-cap initial buffer rejected");
        assert_eq!(error.code, CLOSE_TOO_BIG);
        assert!(WsDecoder::new(vec![0_u8; MAX_CLIENT_BUF]).is_ok());
    }

    #[test]
    fn combined_pipeline_cap_predicate_table() {
        let cap = usize::try_from(MAX_PIPELINED_UPGRADE).expect("cap fits usize");
        assert!(!combined_pipeline_too_large(0, 0, cap));
        assert!(!combined_pipeline_too_large(cap, 0, cap));
        assert!(!combined_pipeline_too_large(0, cap, cap));
        assert!(!combined_pipeline_too_large(cap - 1, 1, cap));
        assert!(combined_pipeline_too_large(cap, 1, cap));
        assert!(combined_pipeline_too_large(1, cap, cap));
        assert!(combined_pipeline_too_large(cap, cap, cap));
        // Saturating addition: absurd lengths must not overflow/panic.
        assert!(combined_pipeline_too_large(usize::MAX, usize::MAX, cap));
    }

    #[test]
    fn ticket_peek_does_not_consume() {
        let now = Instant::now();
        let mut map = TicketMap {
            by_token: HashMap::new(),
        };
        map.insert(
            "peek-me".to_owned(),
            test_ticket(now + Duration::from_secs(30)),
            now,
        );
        let peeked = map.peek("peek-me", now).expect("a live ticket is peekable");
        assert_eq!(peeked.address, "t1");
        // Peeking clones without consuming: redemption still succeeds.
        assert!(map.peek("peek-me", now).is_some());
        assert!(map.redeem("peek-me", now).is_some());
        assert!(map.peek("peek-me", now).is_none());

        // Expired tickets are not peekable.
        map.insert(
            "expired".to_owned(),
            test_ticket(
                now.checked_sub(Duration::from_secs(1))
                    .expect("the current instant is at least one second old"),
            ),
            now,
        );
        assert!(map.peek("expired", now).is_none());
        assert!(map.peek("missing", now).is_none());
    }

    #[test]
    fn session_registry_guard_counts_and_wait_drains() {
        // Block-scoped read: the guard must be released before this thread
        // enters its own SessionGuard (std Mutex is not reentrant).
        let baseline = {
            let active = SESSIONS
                .active
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *active
        };

        let guard = SessionGuard::enter();
        {
            let active = SESSIONS
                .active
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert_eq!(*active, baseline + 1);
        }
        // With the session still active the wait times out (short bound).
        wait_drained(Duration::from_millis(20));
        drop(guard);
        // After the guard drops the condvar is notified and the wait returns.
        wait_drained(Duration::from_secs(1));
        let active = SESSIONS
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(*active, baseline);
    }

    #[test]
    fn encode_frame_short_text() {
        assert_eq!(
            encode_frame(OP_TEXT, true, b"hi"),
            vec![0x81, 0x02, b'h', b'i']
        );
        assert_eq!(encode_frame(OP_BINARY, false, b""), vec![0x02, 0x00]);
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
    fn ticket_map_is_single_use_and_expires() {
        let now = Instant::now();
        let mut map = TicketMap {
            by_token: HashMap::new(),
        };
        map.insert(
            "one".to_owned(),
            test_ticket(now + Duration::from_secs(30)),
            now,
        );
        let redeemed = map.redeem("one", now).expect("ticket present");
        assert_eq!(redeemed.address, "t1");
        assert!(map.redeem("one", now).is_none(), "ticket is single-use");

        map.insert(
            "old".to_owned(),
            test_ticket(
                now.checked_sub(Duration::from_secs(1))
                    .expect("the current instant is at least one second old"),
            ),
            now,
        );
        assert!(map.redeem("old", now).is_none(), "expired ticket is absent");
    }

    #[test]
    fn ticket_map_evicts_oldest_at_cap() {
        let now = Instant::now();
        let mut map = TicketMap {
            by_token: HashMap::new(),
        };
        for index in 0..TICKET_MAP_CAP + 2 {
            let token = format!("t{index}");
            let expires = now + Duration::from_secs(u64::try_from(index).unwrap_or(u64::MAX) + 1);
            map.insert(token, test_ticket(expires), now);
        }
        assert_eq!(map.by_token.len(), TICKET_MAP_CAP);
        assert!(map.redeem("t0", now).is_none());
        assert!(map.redeem("t1", now).is_none());
        assert!(map.redeem("t2", now).is_some());
        assert!(
            map.redeem(&format!("t{}", TICKET_MAP_CAP + 1), now)
                .is_some()
        );
    }

    #[test]
    fn slot_caps_count_real_peer_and_release() {
        let ip = IpAddr::V4(Ipv4Addr::new(10, 20, 30, 40));
        let mut guards = Vec::new();
        for _ in 0..WS_PER_PEER {
            guards.push(take_slot(Some(ip)).expect("peer slot available"));
        }
        assert_eq!(take_slot(Some(ip)).err(), Some(AttachBusy::Peer));
        // A different peer still has room (global cap is 16).
        let other = IpAddr::V4(Ipv4Addr::new(10, 20, 30, 41));
        let _other_guard = take_slot(Some(other)).expect("other peer slot available");
        drop(guards);
        // After release the peer can take again.
        let _again = take_slot(Some(ip)).expect("peer slot released");
    }

    // ── R7 (PR #460 R7 work order): CloseQueue preservation, plain-FIN
    // large-payload ordering and #444 route-scope propagation. ──────────

    /// One reassembled WebSocket message observed on the browser read side.
    /// Server frames are always unmasked; fragmented binary/text messages
    /// are grouped by their FIN chain.
    #[derive(Debug, PartialEq, Eq)]
    enum R7WsMessage {
        Text(Vec<u8>),
        Binary(Vec<u8>),
        Close(u16, Vec<u8>),
    }

    /// Walk a server→browser byte stream into complete messages, reassembling
    /// fragmented messages and decoding Close payloads. Panics on any
    /// framing violation (the session must emit a coherent RFC 6455 stream).
    fn r7_parse_ws_messages(wire: &[u8]) -> Vec<R7WsMessage> {
        let mut messages = Vec::new();
        let mut pos = 0;
        let mut frag_opcode: Option<u8> = None;
        let mut frag_payload: Vec<u8> = Vec::new();
        while pos < wire.len() {
            assert!(pos + 2 <= wire.len(), "truncated WS frame header at {pos}");
            let first = wire[pos];
            let second = wire[pos + 1];
            pos += 2;
            let fin = first & 0x80 != 0;
            let opcode = first & 0x0f;
            assert!(second & 0x80 == 0, "server frames must be unmasked");
            let mut len = (second & 0x7f) as usize;
            if len == 126 {
                assert!(pos + 2 <= wire.len(), "truncated 126 length");
                len = u16::from_be_bytes(wire[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
            } else if len == 127 {
                assert!(pos + 8 <= wire.len(), "truncated 127 length");
                let big_len = u64::from_be_bytes(wire[pos..pos + 8].try_into().unwrap());
                len = usize::try_from(big_len).expect("WS payload length fits usize");
                pos += 8;
            }
            assert!(
                pos + len <= wire.len(),
                "truncated WS payload: need {len} at {pos}"
            );
            let payload = wire[pos..pos + len].to_vec();
            pos += len;
            match opcode {
                OP_CONTINUATION => frag_payload.extend_from_slice(&payload),
                OP_TEXT | OP_BINARY => {
                    frag_opcode = Some(opcode);
                    frag_payload = payload;
                }
                OP_CLOSE => {
                    let code = if payload.len() >= 2 {
                        u16::from_be_bytes(payload[..2].try_into().unwrap())
                    } else {
                        0
                    };
                    let reason = if payload.len() > 2 {
                        payload[2..].to_vec()
                    } else {
                        Vec::new()
                    };
                    messages.push(R7WsMessage::Close(code, reason));
                    continue;
                }
                OP_PING | OP_PONG => {}
                other => panic!("unexpected server WS opcode {other}"),
            }
            if fin && let Some(opcode) = frag_opcode.take() {
                let assembled = std::mem::take(&mut frag_payload);
                match opcode {
                    OP_TEXT => messages.push(R7WsMessage::Text(assembled)),
                    OP_BINARY => messages.push(R7WsMessage::Binary(assembled)),
                    _ => {}
                }
            }
        }
        messages
    }

    /// Drain a browser socket on a dedicated thread; the first time `trigger`
    /// appears in the accumulated server bytes, send one masked client Close
    /// 1000 through a cloned writer so the session exits via the echoed-close
    /// path instead of waiting out the 2 s CLOSE_GRACE. Returns the join
    /// handle yielding every byte the browser received.
    fn r7_spawn_auto_close_reader(
        mut browser: std::net::TcpStream,
        trigger: &[u8],
    ) -> std::thread::JoinHandle<Vec<u8>> {
        let mut writer = browser
            .try_clone()
            .expect("clone browser writer for the Close reply");
        browser
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("browser read timeout");
        let trigger = trigger.to_vec();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 8192];
            let mut replied = false;
            loop {
                match browser.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        seen.extend_from_slice(&chunk[..read]);
                        if !replied && r6_contains(&seen, &trigger) {
                            replied = true;
                            let close = masked_frame(
                                OP_CLOSE,
                                true,
                                &[0x03, 0xE8],
                                [0x11, 0x22, 0x33, 0x44],
                            );
                            let _ = writer.write_all(&close);
                        }
                    }
                }
            }
            seen
        })
    }

    /// Read one complete tiny_http response (headers + Content-Length body),
    /// tolerating a keep-alive connection that stays open after the body.
    fn r7_read_one_http_response(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            if let Some(marker) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                let header_end = marker + 4;
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_length = headers.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                });
                if let Some(length) = content_length
                    && buf.len() >= header_end + length
                {
                    return buf;
                }
            }
            match stream.read(&mut chunk) {
                Ok(0) => return buf,
                Ok(read) => buf.extend_from_slice(&chunk[..read]),
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::TimedOut =>
                {
                    return buf;
                }
                Err(error) => panic!("reading tiny_http response: {error}"),
            }
        }
    }

    #[test]
    fn r7_run_session_herdr_close_preserves_data_before_1000() {
        use std::net::TcpListener;

        // R7 P1-2a: a graceful herdr Close immediately after the final Data
        // frame is a terminal event, not a truncation point. The browser must
        // observe ready(TEXT) -> "final output"(BINARY) -> 1000 Close with
        // an empty reason, in that order, with the Close as the final bytes.
        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            conn.write_all(&r6_mock_wire_frame(7, 0, b"final output"))
                .expect("mock writes final Data frame");
            conn.write_all(&r6_mock_wire_frame(7, 2, &[]))
                .expect("mock writes graceful herdr Close");
            conn.flush().expect("mock flushes final frames");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "t1", 80, 24)
            .expect("HerdrAttachStream::open against R7 close-preserve mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");

        // The herdr-Close path maps the empty WIRE_CLOSE payload to a 1000
        // Close with no reason: wire prefix 88 02 03 e8.
        let reader = r7_spawn_auto_close_reader(browser, &[0x88, 0x02, 0x03, 0xE8]);

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "t1",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "session must exit on the echoed Close promptly, elapsed={elapsed:?}"
        );

        let seen = reader.join().expect("browser reader thread joined");
        let messages = r7_parse_ws_messages(&seen);
        assert_eq!(
            messages.len(),
            3,
            "expected ready TEXT, final BINARY and 1000 Close: {seen:?}"
        );
        match &messages[0] {
            R7WsMessage::Text(text) => {
                let ready: Value = serde_json::from_slice(text).expect("ready frame is JSON");
                assert_eq!(ready["type"], "ready");
                assert_eq!(ready["mode"], "observe");
            }
            other => panic!("first message must be ready TEXT, got {other:?}"),
        }
        assert_eq!(
            messages[1],
            R7WsMessage::Binary(b"final output".to_vec()),
            "the final Data payload must be preserved ahead of the Close"
        );
        assert_eq!(
            messages[2],
            R7WsMessage::Close(1000, Vec::new()),
            "empty herdr Close reason maps to a 1000 Close with empty reason"
        );
        assert_eq!(
            &seen[seen.len() - 4..],
            &[0x88, 0x02, 0x03, 0xE8],
            "the 1000 Close must be the final wire bytes: {seen:?}"
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, payload)| *channel == 7 && *kind == 2 && payload.is_empty()),
            "the session must queue a channel-7 WIRE_CLOSE: {recorded:?}"
        );
        drop(recorded);
    }

    #[test]
    fn r7_run_session_immediate_herdr_eof_preserves_ready_before_1000() {
        use std::net::TcpListener;

        // R7 P1-2b: the initial RESIZE (which produces `ready`) and a clean
        // herdr EOF arrive before the browser has read anything. The
        // PreserveQueued EOF arm must retain the never-flushed ready frame
        // and order the 1000 Close carrying "terminal connection closed"
        // after it (the R4 Truncate contract would have dropped the queue).
        let (sock_path, _dir, _mock_frames, mock) = spawn_r6_mock_herdr(|_conn, _frames| {
            // No further frames: returning drops the mock UnixStream,
            // delivering a clean EOF to the session.
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "t1", 80, 24)
            .expect("HerdrAttachStream::open against immediate-EOF mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");

        // EOF Close: payload is code 1000 (03 e8) + 26-byte reason, so the
        // frame header is 88 1c.
        let reader = r7_spawn_auto_close_reader(browser, &[0x88, 0x1c, 0x03, 0xE8]);

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "t1",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "echo-driven EOF close must exit promptly, elapsed={elapsed:?}"
        );

        let seen = reader.join().expect("browser reader thread joined");
        let messages = r7_parse_ws_messages(&seen);
        assert_eq!(
            messages.len(),
            2,
            "expected ready TEXT then the EOF Close: {seen:?}"
        );
        match &messages[0] {
            R7WsMessage::Text(text) => {
                let ready: Value = serde_json::from_slice(text).expect("ready frame is JSON");
                assert_eq!(ready["type"], "ready");
                assert_eq!(ready["mode"], "observe");
            }
            other => panic!("first message must be ready TEXT, got {other:?}"),
        }
        match &messages[1] {
            R7WsMessage::Close(code, reason) => {
                assert_eq!(*code, 1000);
                assert_eq!(reason, b"terminal connection closed");
            }
            other => panic!("second message must be the EOF Close, got {other:?}"),
        }
        assert!(
            seen.ends_with(b"terminal connection closed"),
            "the EOF reason must be the final wire bytes: {seen:?}"
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn r7_run_session_plain_client_fin_preserves_large_payload_before_close() {
        use std::net::{Shutdown, TcpListener};

        // R7 P2-3: a plain client TCP FIN (no WS Close frame) while a ~2 MiB
        // final output is still draining must preserve every queued binary
        // fragment and append the 1000 Close with reason "client closed read
        // side" AFTER the fully reassembled payload. Deterministic
        // backpressure: shrink the session send buffer and the browser
        // receive buffer, and gate the browser reader until the FIN has been
        // issued so the large queue is provably unsent at the FIN arm.
        const PAYLOAD_LEN: usize = 2 * 1024 * 1024;
        let release_reader = Arc::new(AtomicBool::new(false));
        let release_for_fin = Arc::clone(&release_reader);

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(move |conn, frames| {
            let payload = vec![0xAB_u8; PAYLOAD_LEN];
            conn.write_all(&r6_mock_wire_frame(7, 0, &payload))
                .expect("mock writes the 2 MiB Data frame");
            conn.flush().expect("mock flushes the big Data frame");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "t1", 80, 24)
            .expect("HerdrAttachStream::open against large-payload mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        // Cap the browser kernel receive buffer (the gated reader does not
        // read until the FIN has been issued). The requested size is doubled
        // by the kernel, so this caps received-but-unread data at ~512 KiB.
        let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&browser, 256 * 1024);
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");
        // Cap the session send buffer at ~128 KiB effective. Together the two
        // hard caps keep at most ~640 KiB of the ~2.1 MiB stream in kernel
        // buffers when the FIN arm runs, so well over 1 MiB is still queued
        // in WsOut and the PreserveQueued Close path is deterministically
        // exercised. These sizes also avoid the pathological ~41 ms
        // ACK-clock pacing that 8 KiB/128 KiB tuning induces on this kernel
        // (~540 KiB/s, which would let the 2 s CLOSE_GRACE backstop fire
        // before the preserved tail drains); with 64 KiB/256 KiB the tail
        // drains at loopback speed once the reader is released.
        let _ = rustix::net::sockopt::set_socket_send_buffer_size(&client, 64 * 1024);

        // Gated reader: reads nothing until the FIN has been sent, capping
        // how much of the payload the kernel can buffer on the browser side.
        let reader_browser = browser.try_clone().expect("clone browser for gated reader");
        let release_for_reader = Arc::clone(&release_reader);
        let reader = std::thread::spawn(move || {
            let mut stream = reader_browser;
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("gated reader timeout");
            while !release_for_reader.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => seen.extend_from_slice(&chunk[..read]),
                }
            }
            seen
        });

        // FIN thread: give the session time to pull and start flushing the
        // big payload, then half-close the browser write side (plain FIN)
        // and release the reader for a full-speed drain.
        let fin_browser = browser.try_clone().expect("clone browser for the FIN");
        let fin_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            fin_browser
                .shutdown(Shutdown::Write)
                .expect("browser half-closes its write side (TCP FIN)");
            release_for_fin.store(true, Ordering::Release);
        });

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "t1",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(20),
            "the large-payload FIN session must drain promptly, elapsed={elapsed:?}"
        );
        fin_thread.join().expect("FIN thread joined");

        let seen = reader.join().expect("gated browser reader joined");
        let messages = r7_parse_ws_messages(&seen);
        assert_eq!(
            messages.len(),
            3,
            "expected ready + one reassembled BINARY + FIN Close, got {} messages",
            messages.len()
        );
        match &messages[0] {
            R7WsMessage::Text(text) => {
                let ready: Value = serde_json::from_slice(text).expect("ready frame is JSON");
                assert_eq!(ready["type"], "ready");
                assert_eq!(ready["mode"], "observe");
            }
            other => panic!("first message must be ready TEXT, got {other:?}"),
        }
        match &messages[1] {
            R7WsMessage::Binary(payload) => {
                assert_eq!(
                    payload.len(),
                    PAYLOAD_LEN,
                    "the fragmented 2 MiB message must reassemble exactly"
                );
                assert!(
                    payload.iter().all(|byte| *byte == 0xAB),
                    "the reassembled payload must preserve every pattern byte"
                );
            }
            other => panic!("second message must be the reassembled BINARY, got {other:?}"),
        }
        match &messages[2] {
            R7WsMessage::Close(code, reason) => {
                assert_eq!(*code, 1000);
                assert_eq!(reason, b"client closed read side");
            }
            other => panic!("last message must be the FIN-arm Close, got {other:?}"),
        }
        assert!(
            seen.ends_with(b"client closed read side"),
            "the FIN Close reason must be the final wire bytes: tail={:?}",
            &seen[seen.len().saturating_sub(40)..]
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "the plain-FIN arm must queue a channel-7 WIRE_CLOSE: {recorded:?}"
        );
        drop(recorded);
    }

    /// R7 P2-9: the #444 server-error route attribution captured on the
    /// serve boundary thread must be re-entered inside the spawned
    /// `serve-attach` thread, so the pre-upgrade 502 (transport Severed)
    /// and 503 (Draining) JSON refusals are spooled under
    /// `/api/agents/:address/attach` instead of the `/` fallback.
    ///
    /// The process-global server-error sink is also installed by the #444
    /// hook tests in `serve.rs`, whose serial lock is private to that test
    /// module and `serve.rs` is outside this R7 change's four-file scope.
    /// The assertion therefore runs in a re-execed single-test child whose
    /// global sink is uncontended; the in-process test only awaits the
    /// child verdict. The child executes the SAME real chain (tiny_http
    /// Request → `run_attach_thread` → `respond_json_error` →
    /// `json_response` → `capture_server_error` → spool).
    #[test]
    #[allow(clippy::disallowed_methods)] // test-only re-exec child marker
    fn r7_attach_route_scope_propagates_to_502_and_503_spool() {
        if std::env::var_os("SPAWN_R7_ROUTE_SPOOL_CHILD").is_some() {
            r7_attach_route_spool_child();
            return;
        }
        let exe = std::env::current_exe().expect("the running test executable path");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("serve::attach::tests::r7_attach_route_scope_propagates_to_502_and_503_spool")
            .env("SPAWN_R7_ROUTE_SPOOL_CHILD", "1")
            .env("RUST_BACKTRACE", "1")
            .output()
            .expect("re-exec this test as an isolated single-test child");
        assert!(
            output.status.success(),
            "isolated route-spool child failed (status {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[allow(clippy::too_many_lines)] // two full 502/503 chain iterations
    fn r7_attach_route_spool_child() {
        use std::net::TcpStream;

        const ROUTE: &str = "/api/agents/:address/attach";

        let seq = R6_MOCK_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let spool_dir = std::env::temp_dir().join(format!(
            "pr460-r7-route-{}-{seq}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&spool_dir).expect("create the R7 route spool directory");
        let spool_path = spool_dir.join("server-errors.jsonl");

        spawn_core::server_error::install(spawn_core::server_error::Spool::new(spool_path.clone()));

        for (reason, expected_status, expected_message) in [
            (
                UpgradeRefused::Severed,
                502_u16,
                "transport could not hand over the client",
            ),
            (
                UpgradeRefused::Draining,
                503_u16,
                "server is draining; reconnect to resume observe",
            ),
        ] {
            // A real mock herdr backs the ActiveSession even though the
            // refusal returns before any herdr frame is exchanged.
            let (sock_path, _herdr_dir, _mock_frames, mock) =
                spawn_r6_mock_herdr(|_conn, _frames| {});
            let herdr = HerdrAttachStream::open(&sock_path, ":address", 80, 24)
                .expect("open the mock herdr for the route-scope case");

            let server =
                tiny_http::Server::http("127.0.0.1:0").expect("bind a real tiny_http test server");
            let addr = server
                .server_addr()
                .to_ip()
                .expect("the test server listens on an IP socket");

            let mut raw = TcpStream::connect(addr).expect("raw upgrade client connects");
            let request_wire = format!(
                "GET {ROUTE} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            raw.write_all(request_wire.as_bytes())
                .expect("write the raw WebSocket upgrade request");

            let request = server
                .recv()
                .expect("tiny_http receives the attach request");

            let client = crate::serve::transport::Client::test_refusing_upgrade(reason);
            let slot = take_slot(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
                .expect("one loopback attach slot is available");
            let guard = SessionGuard::enter();
            let session = ActiveSession {
                herdr: UpstreamAttach::Local(herdr),
                _slot: slot,
                _guard: guard,
            };

            // Mirror the R7 P2-9 prelude in handle_stream: the boundary
            // thread owns the RequestScope; capture the canonical route and
            // re-enter it as the first statement of the session thread.
            let outer_scope = spawn_core::server_error::enter_request_scope(ROUTE);
            let captured_route = spawn_core::server_error::current_route();
            assert_eq!(captured_route.as_deref(), Some(ROUTE));

            let session_thread = std::thread::spawn(move || {
                let _route_scope = captured_route
                    .as_deref()
                    .map(spawn_core::server_error::enter_request_scope);
                run_attach_thread(
                    crate::serve::GuardedRequest::test_wrap(request),
                    &client,
                    session,
                    "dGhlIHNhbXBsZSBub25jZQ==",
                    false,
                    ":address",
                    StreamDeadline::Unbounded,
                    AttachMode::Observe,
                    DEFAULT_COLS,
                    DEFAULT_ROWS,
                );
            });
            session_thread
                .join()
                .expect("the route-case session thread finishes");
            drop(outer_scope);

            let response = r7_read_one_http_response(&mut raw);
            let response_text = String::from_utf8_lossy(&response);
            let status_line = response_text.lines().next().unwrap_or("");
            assert!(
                status_line.starts_with(&format!("HTTP/1.1 {expected_status}")),
                "case {reason:?}: expected HTTP {expected_status} status line, got: {response_text:?}"
            );
            assert!(
                response_text.contains(expected_message),
                "case {reason:?}: the JSON error message {expected_message:?} is missing: {response_text:?}"
            );

            mock.join().expect("route-case mock herdr thread joined");
        }

        spawn_core::server_error::flush_sink();
        let records = spawn_core::server_error::read_records(&spool_path)
            .expect("the R7 route spool is readable");
        let route_records: Vec<&spawn_core::server_error::ServerErrorRecord> = records
            .iter()
            .filter(|record| record.route == ROUTE)
            .collect();
        assert_eq!(
            route_records.len(),
            2,
            "the 502 and 503 refusals must each spool one record under {ROUTE:?}; all records={records:?}"
        );
        let mut statuses: Vec<u16> = route_records.iter().map(|record| record.status).collect();
        statuses.sort_unstable();
        assert_eq!(
            statuses,
            vec![502, 503],
            "route records carry the refusal statuses"
        );
        for record in &route_records {
            assert_eq!(
                record.service,
                spawn_core::server_error::Service::SpawnServe
            );
            assert!(
                record
                    .summary
                    .contains("transport could not hand over the client")
                    || record.summary.contains("server is draining"),
                "unexpected captured summary: {}",
                record.summary
            );
        }

        spawn_core::server_error::uninstall();
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    // ── R8 P1-1: close-grace progress extension ────────────────────────

    fn r8_test_close_down(since: Instant, extend_on_progress: bool) -> CloseDown {
        CloseDown {
            since,
            wait_echo: true,
            extend_on_progress,
        }
    }

    #[test]
    fn r8_close_grace_progress_extends_anchor_past_two_seconds() {
        let t0 = Instant::now();
        let mut down = r8_test_close_down(t0, true);
        assert!(!close_grace_elapsed(
            &down,
            t0 + Duration::from_millis(1999)
        ));
        // Slow but active reader: a positive flush at 1.5 s restarts the
        // 2 s window at the flush instant.
        let flush_now = t0 + Duration::from_millis(1500);
        if down.extend_on_progress {
            down.since = flush_now;
        }
        assert!(!close_grace_elapsed(
            &down,
            t0 + Duration::from_millis(2500)
        ));
        assert!(!close_grace_elapsed(
            &down,
            t0 + Duration::from_millis(3499)
        ));
        assert!(close_grace_elapsed(&down, t0 + Duration::from_millis(3500)));
    }

    #[test]
    fn r8_close_grace_zero_progress_expires_at_two_seconds() {
        let t0 = Instant::now();
        let down = r8_test_close_down(t0, true);
        assert!(!close_grace_elapsed(
            &down,
            t0 + Duration::from_millis(1999)
        ));
        assert!(close_grace_elapsed(&down, t0 + Duration::from_secs(2)));
        assert!(close_grace_elapsed(&down, t0 + Duration::from_millis(2001)));
    }

    #[test]
    fn r8_close_grace_abortive_does_not_extend_despite_progress() {
        let t0 = Instant::now();
        let mut down = r8_test_close_down(t0, false);
        // A progress refresh attempt must be ignored for truncation closes.
        let flush_now = t0 + Duration::from_millis(1500);
        if down.extend_on_progress {
            down.since = flush_now;
        }
        assert_eq!(down.since, t0);
        assert!(!close_grace_elapsed(
            &down,
            t0 + Duration::from_millis(1999)
        ));
        assert!(close_grace_elapsed(&down, t0 + Duration::from_secs(2)));
    }

    #[test]
    fn r8_drain_latch_clears_extend_and_restarts_grace() {
        let t0 = Instant::now();
        let mut down = r8_test_close_down(t0 + Duration::from_millis(1800), true);
        let latch = t0 + Duration::from_millis(2500);
        apply_drain_close_latch(&mut down, latch);
        assert!(!down.extend_on_progress);
        assert_eq!(down.since, latch);
        assert!(!close_grace_elapsed(
            &down,
            latch + Duration::from_millis(1999)
        ));
        assert!(close_grace_elapsed(&down, latch + Duration::from_secs(2)));
        // A later positive flush must not move the latched anchor.
        let later_flush = latch + Duration::from_millis(500);
        if down.extend_on_progress {
            down.since = later_flush;
        }
        assert_eq!(down.since, latch);
        assert!(close_grace_elapsed(&down, latch + Duration::from_secs(2)));
    }

    /// R8 P1-1 end-to-end tooth: a throttled slow browser reader drains a
    /// ready frame + a 1 MiB fragmented binary message + the Herdr-initiated
    /// empty-reason 1000 Close over MORE than `CLOSE_GRACE` (2 s). The
    /// progress-extended preservation grace must keep the session alive until
    /// every queued frame and the exact `88 02 03 E8` Close reach the reader,
    /// and the reader's masked Close echo ends the handshake cleanly. Without
    /// the R8 refresh the grace backstop would return at ~2 s with most of the
    /// payload still queued (elapsed < 2.8 s and truncated reassembly).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r8_run_session_throttled_slow_reader_extends_preserve_grace() {
        use std::net::TcpListener;

        const PAYLOAD_LEN: usize = 1024 * 1024;
        const PATTERN: u8 = 0xCD;

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            conn.write_all(&r6_mock_wire_frame(7, 0, &vec![PATTERN; PAYLOAD_LEN]))
                .expect("mock writes the 1 MiB Data frame");
            conn.flush().expect("mock flushes the big Data frame");
            conn.write_all(&r6_mock_wire_frame(7, 2, &[]))
                .expect("mock writes the empty Herdr Close");
            conn.flush().expect("mock flushes the Close frame");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "term-slow", 80, 24)
            .expect("HerdrAttachStream::open against the slow-reader mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect slow browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        // Cap the browser kernel receive buffer so the paced reader is the
        // throughput bottleneck rather than loopback buffering.
        let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&browser, 256 * 1024);
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");
        // Cap the session send buffer to keep backpressure on the flush path.
        let _ = rustix::net::sockopt::set_socket_send_buffer_size(&client, 64 * 1024);

        // Paced reader: at most one 2 KiB read per ~8 ms (~256 KiB/s), so the
        // ~1.05 MiB wire stream needs well over the fixed 2 s grace. As soon as
        // the exact server Close bytes are observed, answer with a masked 1000
        // echo so the session exits via the echoed-close path.
        let reader_browser = browser
            .try_clone()
            .expect("clone browser for the paced reader");
        let mut echo_writer = browser
            .try_clone()
            .expect("clone browser for the Close echo writer");
        let reader = std::thread::spawn(move || {
            let mut stream = reader_browser;
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("paced reader timeout");
            let mut seen = Vec::with_capacity(PAYLOAD_LEN + 4096);
            let mut chunk = [0_u8; 2048];
            let mut echoed = false;
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Err(error)
                        if error.kind() == io::ErrorKind::TimedOut
                            || error.kind() == io::ErrorKind::WouldBlock =>
                    {
                        break;
                    }
                    Err(error) => panic!("paced reader read failed: {error}"),
                    Ok(read) => {
                        seen.extend_from_slice(&chunk[..read]);
                        if !echoed && seen.ends_with(&[0x88, 0x02, 0x03, 0xE8]) {
                            echoed = true;
                            let close_echo = masked_frame(
                                OP_CLOSE,
                                true,
                                &[0x03, 0xE8],
                                [0x11, 0x22, 0x33, 0x44],
                            );
                            let _ = echo_writer.write_all(&close_echo);
                        }
                        std::thread::sleep(Duration::from_millis(8));
                    }
                }
            }
            seen
        });

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "term-slow",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(2800),
            "R8 P1-1: progress extension must hold the preservation close past the \
             fixed 2 s grace while the slow reader drains 1 MiB; elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(20),
            "the paced slow-reader session must finish within the outer bound; elapsed={elapsed:?}"
        );

        let seen = reader.join().expect("paced reader thread joined");
        let messages = r7_parse_ws_messages(&seen);
        assert_eq!(
            messages.len(),
            3,
            "expected ready + one reassembled BINARY + Herdr Close, got {} messages",
            messages.len()
        );
        match &messages[0] {
            R7WsMessage::Text(text) => {
                let ready: Value = serde_json::from_slice(text).expect("ready frame is JSON");
                assert_eq!(ready["type"], "ready");
                assert_eq!(ready["mode"], "observe");
                assert_eq!(ready["address"], "term-slow");
            }
            other => panic!("first message must be ready TEXT, got {other:?}"),
        }
        match &messages[1] {
            R7WsMessage::Binary(payload) => {
                assert_eq!(
                    payload.len(),
                    PAYLOAD_LEN,
                    "the fragmented 1 MiB message must reassemble exactly"
                );
                assert!(
                    payload.iter().all(|byte| *byte == PATTERN),
                    "every pattern byte must survive the slow drain"
                );
            }
            other => panic!("second message must be the reassembled BINARY, got {other:?}"),
        }
        match &messages[2] {
            R7WsMessage::Close(code, reason) => {
                assert_eq!(*code, 1000);
                assert!(
                    reason.is_empty(),
                    "Herdr empty Close reason stays empty: {reason:?}"
                );
            }
            other => panic!("last message must be the preserved 1000 Close, got {other:?}"),
        }
        assert!(
            seen.len() >= 4 && seen[seen.len() - 4..] == [0x88, 0x02, 0x03, 0xE8],
            "the exact empty-reason 1000 Close must be the final wire bytes: tail={:?}",
            &seen[seen.len().saturating_sub(16)..]
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "the Herdr Close arm must queue a channel-7 WIRE_CLOSE back to the mock: {recorded:?}"
        );
        drop(recorded);
    }

    /// R8 P2-2: the canonical parameterized route templates must attribute
    /// BOTH the real ticket worker's 503 (driven through a real BoundServer
    /// front relay with a nonexistent explicit herdr socket) and the captured
    /// session-thread 502/503 refusals (driven through the new
    /// `run_attach_thread_captured` boundary) for two concrete addresses.
    /// The spool must contain exactly six records, all under the templates,
    /// with no concrete `term-alpha`/`term-beta` segment in any route.
    ///
    /// Runs in a re-execed single-test child so the process-global spool sink
    /// is uncontended (same rationale as the R7 route-scope test).
    #[test]
    #[allow(clippy::disallowed_methods)] // test-only re-exec child marker
    fn r8_attach_route_templates_attribute_ticket_and_stream() {
        if std::env::var_os("SPAWN_R8_ROUTE_CHILD").is_some() {
            r8_attach_route_templates_child();
            return;
        }
        let exe = std::env::current_exe().expect("the running test executable path");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("serve::attach::tests::r8_attach_route_templates_attribute_ticket_and_stream")
            .env("SPAWN_R8_ROUTE_CHILD", "1")
            .env("RUST_BACKTRACE", "1")
            .output()
            .expect("re-exec this test as an isolated R8 route child");
        assert!(
            output.status.success(),
            "isolated R8 route-template child failed (status {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[allow(clippy::too_many_lines)] // six real chain iterations + record audit
    fn r8_attach_route_templates_child() {
        use std::net::TcpStream;

        const ADDRESSES: [&str; 2] = ["term-alpha", "term-beta"];

        let seq = R6_MOCK_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let spool_dir = std::env::temp_dir().join(format!(
            "pr460-r8-route-{}-{seq}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&spool_dir).expect("create the R8 route spool directory");
        let spool_path = spool_dir.join("server-errors.jsonl");
        spawn_core::server_error::install(spawn_core::server_error::Spool::new(spool_path.clone()));

        // Part 1: the REAL handle_ticket worker behind a REAL BoundServer
        // front relay. A token-less loopback request with matching Host/Origin
        // is the LocalOwner principal; the explicit agent socket does not
        // exist, so check_observe_allowed's terminal.get connect fails ENOENT
        // and open_attach maps it to a deterministic 503.
        let server = crate::serve::transport::BoundServer::bind("127.0.0.1:0")
            .expect("bind the R8 front relay");
        let port = server.address().port();
        let missing_sock = spool_dir.join("no-herdr.sock");
        let shared = Shared {
            web: std::env::temp_dir(),
            token: None,
            port: Some(port),
            hosts: crate::serve::server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Shared::pools_from_owner(None),
            agent_socket: Some(missing_sock),
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            gateway_bridge: None,
            device_cache: Arc::new(crate::serve::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::super::subscriptions::Store::in_memory(),
            peers: server.peers(),
        };

        for address in ADDRESSES {
            let mut raw = TcpStream::connect(("127.0.0.1", port))
                .expect("ticket client connects to the front relay");
            let wire = format!(
                "POST /api/agents/{address}/attach-ticket HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Origin: http://127.0.0.1:{port}\r\n\
                 Content-Length: 0\r\n\r\n"
            );
            raw.write_all(wire.as_bytes())
                .expect("write the ticket POST through the front relay");
            let request = server
                .recv()
                .expect("BoundServer yields the ticket request from the internal server");
            let result = handle_ticket(request, "", address, &shared);
            assert!(
                result.is_ok(),
                "handle_ticket writes its own 503 response for {address}: {result:?}"
            );
            let response = r7_read_one_http_response(&mut raw);
            let response_text = String::from_utf8_lossy(&response);
            let status_line = response_text.lines().next().unwrap_or("");
            assert!(
                status_line.starts_with("HTTP/1.1 503"),
                "ticket {address}: expected a 503 status line, got: {response_text:?}"
            );
            assert!(
                response_text.contains("terminal.get connect"),
                "ticket {address}: the 503 body must name the herdr connect failure: {response_text:?}"
            );
            drop(raw);
        }
        drop(shared);
        drop(server);

        // Part 2: the proven R7 refusal chain (real tiny_http Request →
        // run_attach_thread → respond_json_error → json_response → spool),
        // now invoked through the NEW run_attach_thread_captured boundary so
        // the record carries ATTACH_STREAM_ROUTE. Two concrete addresses ×
        // Severed (502) and Draining (503).
        for address in ADDRESSES {
            for (reason, expected_status, expected_message) in [
                (
                    UpgradeRefused::Severed,
                    502_u16,
                    "transport could not hand over the client",
                ),
                (
                    UpgradeRefused::Draining,
                    503_u16,
                    "server is draining; reconnect to resume observe",
                ),
            ] {
                let (sock_path, _herdr_dir, _mock_frames, mock) =
                    spawn_r6_mock_herdr(|_conn, _frames| {});
                let herdr = HerdrAttachStream::open(&sock_path, address, 80, 24)
                    .expect("open the mock herdr for the R8 stream-route case");

                let http = tiny_http::Server::http("127.0.0.1:0")
                    .expect("bind a real tiny_http test server");
                let addr = http
                    .server_addr()
                    .to_ip()
                    .expect("the test server listens on an IP socket");
                let mut raw = TcpStream::connect(addr).expect("raw upgrade client connects");
                let request_wire = format!(
                    "GET /api/agents/{address}/attach HTTP/1.1\r\n\
                     Host: {addr}\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                     Sec-WebSocket-Version: 13\r\n\r\n"
                );
                raw.write_all(request_wire.as_bytes())
                    .expect("write the raw WebSocket upgrade request");
                let request = http.recv().expect("tiny_http receives the attach request");

                let client = crate::serve::transport::Client::test_refusing_upgrade(reason);
                let slot = take_slot(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
                    .expect("one loopback attach slot is available");
                let guard = SessionGuard::enter();
                let session = ActiveSession {
                    herdr: UpstreamAttach::Local(herdr),
                    _slot: slot,
                    _guard: guard,
                };

                run_attach_thread_captured(ATTACH_STREAM_ROUTE, || {
                    run_attach_thread(
                        crate::serve::GuardedRequest::test_wrap(request),
                        &client,
                        session,
                        "dGhlIHNhbXBsZSBub25jZQ==",
                        false,
                        address,
                        StreamDeadline::Unbounded,
                        AttachMode::Observe,
                        DEFAULT_COLS,
                        DEFAULT_ROWS,
                    );
                });

                let response = r7_read_one_http_response(&mut raw);
                let response_text = String::from_utf8_lossy(&response);
                let status_line = response_text.lines().next().unwrap_or("");
                assert!(
                    status_line.starts_with(&format!("HTTP/1.1 {expected_status}")),
                    "stream {address} case {reason:?}: expected HTTP {expected_status}, got: {response_text:?}"
                );
                assert!(
                    response_text.contains(expected_message),
                    "stream {address} case {reason:?}: message {expected_message:?} missing: {response_text:?}"
                );

                mock.join().expect("R8 route-case mock herdr thread joined");
            }
        }

        spawn_core::server_error::flush_sink();
        let records = spawn_core::server_error::read_records(&spool_path)
            .expect("the R8 route-template spool is readable");
        assert_eq!(
            records.len(),
            6,
            "exactly two ticket + four stream records; all records={records:?}"
        );
        let ticket_records: Vec<&spawn_core::server_error::ServerErrorRecord> = records
            .iter()
            .filter(|record| record.route == ATTACH_TICKET_ROUTE)
            .collect();
        let stream_records: Vec<&spawn_core::server_error::ServerErrorRecord> = records
            .iter()
            .filter(|record| record.route == ATTACH_STREAM_ROUTE)
            .collect();
        assert_eq!(
            ticket_records.len(),
            2,
            "one ticket record per concrete address"
        );
        assert_eq!(
            stream_records.len(),
            4,
            "two refusal records per concrete address"
        );

        for record in &ticket_records {
            assert_eq!(record.status, 503, "ticket 503 record: {record:?}");
            assert_eq!(
                record.service,
                spawn_core::server_error::Service::SpawnServe
            );
            assert!(
                record.summary.contains("terminal.get connect"),
                "ticket summary must preserve the connect failure: {}",
                record.summary
            );
            assert!(
                !record.route.contains("term-alpha") && !record.route.contains("term-beta"),
                "ticket route must stay parameterized: {}",
                record.route
            );
        }
        let mut stream_statuses: Vec<u16> =
            stream_records.iter().map(|record| record.status).collect();
        stream_statuses.sort_unstable();
        assert_eq!(
            stream_statuses,
            vec![502, 502, 503, 503],
            "the four stream refusals carry 502/502/503/503"
        );
        for record in &stream_records {
            assert_eq!(
                record.service,
                spawn_core::server_error::Service::SpawnServe
            );
            assert!(
                !record.route.contains("term-alpha") && !record.route.contains("term-beta"),
                "stream route must stay parameterized: {}",
                record.route
            );
        }
        for record in &records {
            assert!(
                record.route == ATTACH_TICKET_ROUTE || record.route == ATTACH_STREAM_ROUTE,
                "every R8 record must use a canonical template route, got {}",
                record.route
            );
        }

        println!("R8_ROUTE_CHILD_OK records=6");
        spawn_core::server_error::uninstall();
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    /// R8 P2-3: a panic inside the captured session boundary must become one
    /// redacted SpawnServe/500 record under the parameterized stream template,
    /// and the wrapper's redacted stderr line must be the only panic output:
    /// the raw 48-hex DSN password must never reach the spool file, the
    /// record summary, or the child's stderr. The child is re-execed with
    /// `--nocapture` so the wrapper eprintln is observable on the stderr pipe.
    #[test]
    #[allow(clippy::disallowed_methods)] // test-only re-exec child marker
    fn r8_attach_session_panic_is_redacted_under_stream_template() {
        const R8_PANIC_SECRET: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f6071";

        if std::env::var_os("SPAWN_R8_PANIC_CHILD").is_some() {
            r8_attach_panic_child(R8_PANIC_SECRET);
            return;
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let spool_dir =
            std::env::temp_dir().join(format!("pr460-r8-panic-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&spool_dir).expect("create the R8 panic spool directory");
        let spool_path = spool_dir.join("server-errors.jsonl");

        let exe = std::env::current_exe().expect("the running test executable path");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("serve::attach::tests::r8_attach_session_panic_is_redacted_under_stream_template")
            .arg("--nocapture")
            .env("SPAWN_R8_PANIC_CHILD", "1")
            .env("SPAWN_R8_PANIC_SPOOL", &spool_path)
            .env("RUST_BACKTRACE", "1")
            .output()
            .expect("re-exec this test as an isolated R8 panic child");
        assert!(
            output.status.success(),
            "isolated R8 panic child failed (status {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let raw_spool =
            std::fs::read_to_string(&spool_path).expect("the R8 panic spool file was written");
        assert!(
            !raw_spool.contains(R8_PANIC_SECRET),
            "the raw DSN secret must never reach the spool file: {raw_spool}"
        );
        let records = spawn_core::server_error::read_records(&spool_path)
            .expect("the R8 panic spool is readable");
        assert_eq!(
            records.len(),
            1,
            "exactly one captured panic record: {records:?}"
        );
        let record = &records[0];
        assert_eq!(record.route, ATTACH_STREAM_ROUTE);
        assert_eq!(record.status, 500);
        assert_eq!(
            record.service,
            spawn_core::server_error::Service::SpawnServe
        );
        assert!(
            record.summary.contains(spawn_core::redact::REDACTED),
            "the panic summary must be redacted: {}",
            record.summary
        );
        assert!(
            !record.summary.contains(R8_PANIC_SECRET),
            "the record summary must not carry the raw secret: {}",
            record.summary
        );

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("serve-attach: session thread panicked on /api/agents/:address/attach"),
            "the wrapper must log the redacted line under the template route; stderr: {stderr}"
        );
        assert!(
            stderr.contains(spawn_core::redact::REDACTED),
            "the wrapper stderr line must carry the redacted summary; stderr: {stderr}"
        );
        assert!(
            !stderr.contains(R8_PANIC_SECRET),
            "the raw DSN secret must never reach child stderr: {stderr}"
        );

        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[allow(clippy::disallowed_methods)] // test-only re-exec child reads its spool path
    fn r8_attach_panic_child(secret: &str) {
        let spool_path = std::path::PathBuf::from(
            std::env::var("SPAWN_R8_PANIC_SPOOL").expect("SPAWN_R8_PANIC_SPOOL is set"),
        );
        spawn_core::server_error::install_panic_hook();
        spawn_core::server_error::install(spawn_core::server_error::Spool::new(spool_path.clone()));

        let dsn = format!("postgres://spawn:{secret}@db.internal:5432/spawn");
        run_attach_thread_captured(ATTACH_STREAM_ROUTE, || {
            panic!("simulated session failure connecting {dsn}");
        });

        spawn_core::server_error::flush_sink();
        spawn_core::server_error::uninstall();
        println!("R8_PANIC_CHILD_OK");
    }

    // ───────────── R9 P1-1/P2-1: close bound against post-Close Pings ─────────────

    /// R9 P1-1/P2-1 pure tooth (a): a positive flush write whose instant is
    /// already past `CLOSE_GRACE` must not refresh the close anchor.
    #[test]
    fn r9_note_close_write_progress_expired_write_does_not_renew() {
        let t0 = Instant::now();
        let mut down = r8_test_close_down(t0, true);
        let expired_flush = t0 + Duration::from_millis(2001);
        assert!(close_grace_elapsed(&down, expired_flush));
        note_close_write_progress(&mut down, 16, false, expired_flush);
        assert_eq!(
            down.since, t0,
            "a post-expiry flush must not renew the close anchor"
        );
        assert!(
            down.extend_on_progress,
            "a non-draining flush leaves extension armed"
        );
    }

    /// R9 P1-1/P2-1 pure tooth (b): a flush that drains the whole queue
    /// (`out_flushed`) clears `extend_on_progress`; every later positive
    /// write (e.g. a queued Pong) then cannot move the anchor.
    #[test]
    fn r9_note_close_write_progress_flushed_disarms_extension() {
        let t0 = Instant::now();
        let mut down = r8_test_close_down(t0, true);
        let first_flush = t0 + Duration::from_millis(100);
        note_close_write_progress(&mut down, 4, true, first_flush);
        assert_eq!(down.since, first_flush);
        assert!(
            !down.extend_on_progress,
            "a fully drained flush must disarm progress extension"
        );
        let later_flush = t0 + Duration::from_millis(1500);
        note_close_write_progress(&mut down, 32, false, later_flush);
        assert_eq!(
            down.since, first_flush,
            "a disarmed close must not renew on later writes"
        );
    }

    /// R9 P1-1 end-to-end tooth: after the server's terminal 1000 Close is
    /// on the wire, a client that continuously sends masked WS Ping frames
    /// and never echoes the Close must receive ZERO Pong frames, and
    /// `run_session` must return at the `CLOSE_GRACE` backstop (~2 s)
    /// rather than staying alive. On the R8 code the Ping arm queued a Pong
    /// per Ping and the positive Pong flushes renewed the progress anchor
    /// indefinitely (the test would hang); the R9 Ping gate plus the
    /// helper's expiry/drain guards make the session exit at ~2 s.
    #[test]
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
    fn r9_run_session_post_close_pings_get_no_pong_and_grace_exits() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            // The herdr side closes immediately: the session translates the
            // channel-7 WIRE_CLOSE into the preserved empty-reason 1000
            // Close as its terminal WS frame.
            conn.write_all(&r6_mock_wire_frame(7, 2, &[]))
                .expect("mock writes the empty Herdr Close");
            conn.flush().expect("mock flushes the Herdr Close");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "term-ping", 80, 24)
            .expect("HerdrAttachStream::open against the post-close-ping mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect ping browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");

        // Reader thread: collect every server byte until EOF/reset/timeout.
        let reader_browser = browser
            .try_clone()
            .expect("clone browser for the wire reader");
        let reader = std::thread::spawn(move || {
            let mut stream = reader_browser;
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .expect("reader timeout");
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 8192];
            loop {
                // A positive read is collected; clean EOF (`Ok(0)`), reset, or
                // the 15 s read timeout all end collection. The assertions
                // below decide whether the captured wire is right.
                let read = match stream.read(&mut chunk) {
                    Ok(read) if read > 0 => read,
                    _ => break,
                };
                seen.extend_from_slice(&chunk[..read]);
            }
            seen
        });

        // Ping spammer: masked 4-byte Pings every 20 ms until the session
        // ends (write failure) or an 8 s safety deadline. The fixed payload
        // makes any stray server Pong unambiguous in the raw frame walk.
        let ping_writer = browser
            .try_clone()
            .expect("clone browser for the Ping writer");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let pinger = std::thread::spawn(move || {
            let mut writer = ping_writer;
            let frame = masked_frame(OP_PING, true, b"ping", [0x5A, 0x5B, 0x5C, 0x5D]);
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut sent = 0usize;
            while !stop_for_thread.load(Ordering::Relaxed) && Instant::now() < deadline {
                if writer.write_all(&frame).is_err() {
                    break;
                }
                sent += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            sent
        });

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "term-ping",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Relaxed);

        assert!(
            elapsed >= Duration::from_millis(1800),
            "the CLOSE_GRACE backstop (~2 s) must run before exit; elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "post-Close Pings must not keep the session alive; elapsed={elapsed:?}"
        );

        let seen = reader.join().expect("wire reader thread joined");
        let pings_sent = pinger.join().expect("Ping spammer thread joined");
        assert!(
            pings_sent >= 20,
            "the spammer must send a steady Ping stream before the ~2 s exit; sent={pings_sent}"
        );

        // Walk the server->client UNMASKED WS frames IN ORDER and count
        // opcodes. The R9 tooth is positional: Pings answered BEFORE the
        // terminal Close are normal (the spammer starts before the session
        // processes the mock Herdr Close); the fix under test is that NO Pong
        // is written AFTER `close_sent` — the flood of Pings during the ~2 s
        // close grace must all be ignored.
        let mut pos = 0usize;
        let mut pong_frames = 0usize;
        let mut pong_after_close = 0usize;
        let mut close_frames = 0usize;
        let mut text_frames = 0usize;
        let mut close_seen = false;
        while pos + 2 <= seen.len() {
            let first = seen[pos];
            let second = seen[pos + 1];
            assert_eq!(second & 0x80, 0, "server frames must be unmasked");
            let opcode = first & 0x0f;
            let mut len = (second & 0x7f) as usize;
            pos += 2;
            if len == 126 {
                assert!(pos + 2 <= seen.len(), "truncated 126 length");
                len = u16::from_be_bytes(seen[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
            } else if len == 127 {
                assert!(pos + 8 <= seen.len(), "truncated 127 length");
                len = u64::from_be_bytes(seen[pos..pos + 8].try_into().unwrap()) as usize;
                pos += 8;
            }
            assert!(
                pos + len <= seen.len(),
                "truncated WS payload: need {len} at {pos}; wire={seen:?}"
            );
            match opcode {
                OP_PONG => {
                    pong_frames += 1;
                    if close_seen {
                        pong_after_close += 1;
                    }
                }
                OP_CLOSE => {
                    close_frames += 1;
                    close_seen = true;
                }
                OP_TEXT => text_frames += 1,
                _ => {}
            }
            pos += len;
        }
        assert_eq!(
            pong_after_close,
            0,
            "zero Pong frames may be written after the server Close (total pre-close \
             Pongs={pong_frames}); wire head={:?}",
            &seen[..seen.len().min(256)]
        );
        assert_eq!(
            close_frames,
            1,
            "exactly one terminal Close frame; wire tail={:?}",
            &seen[seen.len().saturating_sub(16)..]
        );
        assert!(
            text_frames >= 1,
            "the initial ready TEXT frame must be present; wire={seen:?}"
        );
        assert!(
            seen.ends_with(&[0x88, 0x02, 0x03, 0xE8]),
            "the exact empty-reason 1000 Close must be the final wire bytes: tail={:?}",
            &seen[seen.len().saturating_sub(16)..]
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "the session must queue a channel-7 WIRE_CLOSE back to the mock: {recorded:?}"
        );
        drop(recorded);
    }

    // --- PR #460 R10 F3: close-checkpoint precedence + linger reset teeth --

    /// Build a clock reading with the shared monotonic instant and an
    /// optional wall-clock millis reading (R10 table test helper).
    fn r10_clocks(monotonic: Instant, wall_ms: Option<i64>) -> Clocks {
        Clocks { monotonic, wall_ms }
    }

    /// Build a close-down anchor `grace_age` before `now` (so the grace is
    /// already elapsed when `grace_age >= CLOSE_GRACE`).
    fn r10_close_down(since: Instant) -> CloseDown {
        CloseDown {
            since,
            wait_echo: true,
            extend_on_progress: true,
        }
    }

    /// R10 F5 (Codex R9 P2): the pure `close_checkpoint` verdict table. The
    /// principal stream deadline is evaluated FIRST: an expired principal
    /// wins over an elapsed close grace — the double-expiry row that on the
    /// R9 code returned through the ordinary `drop(client)` path (clean FIN)
    /// instead of `expire_session` (`SO_LINGER=0` RST).
    #[test]
    fn r10_close_checkpoint_principal_precedence_table() {
        let now = Instant::now();
        // Checked subtraction keeps the test lint-clean under
        // clippy::unchecked_time_subtraction; Instant::now is far from the epoch.
        let grace_elapsed_since = now
            .checked_sub(CLOSE_GRACE)
            .and_then(|t| t.checked_sub(Duration::from_millis(5)))
            .expect("R10 table: elapsed-grace anchor stays in range");
        let grace_elapsed = r10_close_down(grace_elapsed_since);
        let grace_fresh = r10_close_down(now);
        let expired_mono = StreamDeadline::Monotonic {
            closes_at: now
                .checked_sub(Duration::from_secs(1))
                .expect("R10 table: expired monotonic instant stays in range"),
        };
        let live_mono = StreamDeadline::Monotonic {
            closes_at: now + Duration::from_mins(1),
        };

        // No deadline and no close handshake: keep looping.
        assert_eq!(
            close_checkpoint(StreamDeadline::Unbounded, None, r10_clocks(now, None)),
            CloseCheckpoint::Continue
        );
        // A live monotonic principal with no close: Continue.
        assert_eq!(
            close_checkpoint(live_mono, None, r10_clocks(now, None)),
            CloseCheckpoint::Continue
        );
        // Only the close grace elapsed (unbounded principal): CloseGrace.
        assert_eq!(
            close_checkpoint(
                StreamDeadline::Unbounded,
                Some(&grace_elapsed),
                r10_clocks(now, None)
            ),
            CloseCheckpoint::CloseGrace
        );
        // A live principal plus an elapsed grace: the grace is the nearer
        // bound, so CloseGrace.
        assert_eq!(
            close_checkpoint(live_mono, Some(&grace_elapsed), r10_clocks(now, None)),
            CloseCheckpoint::CloseGrace
        );
        // An expired monotonic principal with no close: ExpirePrincipal.
        assert_eq!(
            close_checkpoint(expired_mono, None, r10_clocks(now, None)),
            CloseCheckpoint::ExpirePrincipal
        );
        // The mandated double-expiry row: expired principal AND elapsed grace
        // must route to ExpirePrincipal, never CloseGrace.
        assert_eq!(
            close_checkpoint(expired_mono, Some(&grace_elapsed), r10_clocks(now, None)),
            CloseCheckpoint::ExpirePrincipal
        );
        // An expired principal even with a freshly anchored grace: the
        // principal check is unconditional and first.
        assert_eq!(
            close_checkpoint(expired_mono, Some(&grace_fresh), r10_clocks(now, None)),
            CloseCheckpoint::ExpirePrincipal
        );
        // A WallClock deadline with no readable wall clock is Expired
        // (fail-closed) and wins over the elapsed grace.
        assert_eq!(
            close_checkpoint(
                StreamDeadline::WallClock { expires_at_ms: 1 },
                Some(&grace_elapsed),
                r10_clocks(now, None)
            ),
            CloseCheckpoint::ExpirePrincipal
        );
        // A past WallClock reading: ExpirePrincipal.
        assert_eq!(
            close_checkpoint(
                StreamDeadline::WallClock { expires_at_ms: 999 },
                None,
                r10_clocks(now, Some(1_000_000_000))
            ),
            CloseCheckpoint::ExpirePrincipal
        );
        // A future WallClock with a readable clock and no close: Continue.
        assert_eq!(
            close_checkpoint(
                StreamDeadline::WallClock {
                    expires_at_ms: 2_000_000_000_000
                },
                None,
                r10_clocks(now, Some(1_000_000_000_000))
            ),
            CloseCheckpoint::Continue
        );
    }

    /// Reader thread body for the R10 socket teeth: collect every server byte
    /// until clean EOF (`Ok(0)`, reported as `None`) or a read error
    /// (reported as its `ErrorKind`). A 5 s read timeout is a safety net so a
    /// regression that leaves the session alive cannot hang the suite.
    fn r10_spawn_wire_reader(
        browser: std::net::TcpStream,
    ) -> std::thread::JoinHandle<(Vec<u8>, Option<std::io::ErrorKind>)> {
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut stream = browser;
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("R10 reader read timeout");
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 8192];
            // Every `break` arm assigns the terminal error kind first.
            let terminal: Option<std::io::ErrorKind>;
            loop {
                match stream.read(&mut chunk) {
                    Ok(read) => {
                        if read == 0 {
                            terminal = None;
                            break;
                        }
                        seen.extend_from_slice(&chunk[..read]);
                    }
                    Err(error) => {
                        terminal = Some(error.kind());
                        break;
                    }
                }
            }
            (seen, terminal)
        })
    }

    /// Walk unmasked server->client WS frames and count opcodes plus whether
    /// the captured wire ends with the exact empty-reason 1000 Close frame.
    #[allow(clippy::cast_possible_truncation)]
    fn r10_ws_frame_summary(seen: &[u8]) -> (usize, usize, bool) {
        let mut pos = 0usize;
        let mut close_frames = 0usize;
        let mut text_frames = 0usize;
        while pos + 2 <= seen.len() {
            let first = seen[pos];
            let second = seen[pos + 1];
            assert_eq!(second & 0x80, 0, "server frames must be unmasked");
            let opcode = first & 0x0f;
            let mut len = (second & 0x7f) as usize;
            pos += 2;
            if len == 126 {
                assert!(pos + 2 <= seen.len(), "truncated 126 length");
                len = u16::from_be_bytes(seen[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
            } else if len == 127 {
                assert!(pos + 8 <= seen.len(), "truncated 127 length");
                len = u64::from_be_bytes(seen[pos..pos + 8].try_into().unwrap()) as usize;
                pos += 8;
            }
            assert!(
                pos + len <= seen.len(),
                "truncated WS payload: need {len} at {pos}; wire={seen:?}"
            );
            match opcode {
                OP_CLOSE => close_frames += 1,
                OP_TEXT => text_frames += 1,
                _ => {}
            }
            pos += len;
        }
        let exact_terminal_close = seen.ends_with(&[0x88, 0x02, 0x03, 0xE8]);
        (close_frames, text_frames, exact_terminal_close)
    }

    /// R10 F5 end-to-end tooth (the work order's socket reset test): with an
    /// already-expired principal deadline the FIRST loop-top checkpoint is
    /// `ExpirePrincipal`. `expire_session` queues a channel-7 WIRE_CLOSE to
    /// the mock herdr and resets the browser socket with `SO_LINGER=0`, so
    /// the peer reader sees `ConnectionReset` and ZERO server WS bytes (the
    /// checkpoint fires before the first flush). On the R9 code the loop-top
    /// only knew the close grace (no close is armed here) and the session
    /// would proceed to flush/poll; the deadline flush arm may still reset,
    /// but this test pins the unified checkpoint's direct contract and the
    /// linger-zero wire behavior.
    #[test]
    fn r10_run_session_expired_principal_resets_socket_with_linger_zero() {
        use std::net::TcpListener;

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            conn.write_all(&r6_mock_wire_frame(7, 2, &[]))
                .expect("mock writes the empty Herdr Close");
            conn.flush().expect("mock flushes the Herdr Close");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "term-r10-expire", 80, 24)
            .expect("HerdrAttachStream::open against the R10 expire mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect expire browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");

        let reader = r10_spawn_wire_reader(browser.try_clone().expect("clone browser for reader"));

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "term-r10-expire",
            StreamDeadline::Monotonic {
                closes_at: Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .expect("R10 expire test: past deadline stays in range"),
            },
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "an expired principal must exit at the first checkpoint, elapsed={elapsed:?}"
        );

        let (seen, terminal) = reader.join().expect("R10 wire reader joined");
        assert!(
            seen.is_empty(),
            "ExpirePrincipal fires before any client flush; no WS bytes may reach the \
             browser: head={:?}",
            &seen[..seen.len().min(64)]
        );
        assert_eq!(
            terminal,
            Some(std::io::ErrorKind::ConnectionReset),
            "SO_LINGER=0 close must surface as ECONNRESET on the peer; terminal={terminal:?}"
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "expire_session must queue a channel-7 WIRE_CLOSE back to the mock: {recorded:?}"
        );
        drop(recorded);
    }

    /// R10 F5 timed-precedence tooth: the mock herdr immediately sends its
    /// terminal channel-7 Close, so the session delivers the preserved ready
    /// TEXT + exact empty-reason 1000 Close to the browser and arms the
    /// 2 s close grace (progress-refreshed by the Close flush). The principal
    /// deadline is set 1.9 s out — BEFORE the grace backstop (~2 s anchor) —
    /// so the real loop reaches `ExpirePrincipal` at ~1.9 s and resets with
    /// `SO_LINGER=0` (peer `ConnectionReset`) instead of taking the ordinary
    /// `CloseGrace` clean exit at ~2 s. This is the end-to-end double-bound
    /// ordering the table test expresses purely.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r10_run_session_principal_deadline_precedes_close_grace_and_resets() {
        use std::net::TcpListener;

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            conn.write_all(&r6_mock_wire_frame(7, 2, &[]))
                .expect("mock writes the empty Herdr Close");
            conn.flush().expect("mock flushes the Herdr Close");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "term-r10-precedence", 80, 24)
            .expect("HerdrAttachStream::open against the R10 precedence mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect precedence browser");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");

        let reader = r10_spawn_wire_reader(browser.try_clone().expect("clone browser for reader"));

        // The principal expires at 1.9 s; the close grace anchored by the
        // immediate Close flush runs to ~2.0 s (plus the progress renewal).
        let closes_at = Instant::now() + Duration::from_millis(1_900);
        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "term-r10-precedence",
            StreamDeadline::Monotonic { closes_at },
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1_700),
            "the session must run until the principal deadline (~1.9 s), elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "the principal checkpoint must fire promptly at expiry, elapsed={elapsed:?}"
        );

        let (seen, terminal) = reader.join().expect("R10 precedence reader joined");
        let (close_frames, text_frames, exact_close_tail) = r10_ws_frame_summary(&seen);
        assert_eq!(
            close_frames, 1,
            "exactly one terminal Close frame: {seen:?}"
        );
        assert!(
            text_frames >= 1,
            "the initial ready TEXT frame must be delivered before the reset: {seen:?}"
        );
        assert!(
            exact_close_tail,
            "the exact empty-reason 1000 Close must be the final server bytes: tail={:?}",
            &seen[seen.len().saturating_sub(16)..]
        );
        assert_eq!(
            terminal,
            Some(std::io::ErrorKind::ConnectionReset),
            "principal expiry (before the close grace) must reset with SO_LINGER=0; \
             terminal={terminal:?}"
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "expire_session must queue a channel-7 WIRE_CLOSE back to the mock: {recorded:?}"
        );
        drop(recorded);
    }

    /// Walk server→client (unmasked) WebSocket frames, returning
    /// `(opcode, decoded_payload)`. Stops at the first truncated tail.
    fn r13_walk_ws_frames(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut frames = Vec::new();
        let mut i = 0;
        while i + 2 <= bytes.len() {
            let opcode = bytes[i] & 0x0F;
            let masked = bytes[i + 1] & 0x80 != 0;
            let len_bits = bytes[i + 1] & 0x7F;
            let mut header_len = 2_usize;
            let payload_len = match len_bits.cmp(&126) {
                std::cmp::Ordering::Less => len_bits as usize,
                std::cmp::Ordering::Equal => {
                    if i + 4 > bytes.len() {
                        break;
                    }
                    header_len = 4;
                    u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize
                }
                std::cmp::Ordering::Greater => {
                    if i + 10 > bytes.len() {
                        break;
                    }
                    header_len = 10;
                    let len64 = u64::from_be_bytes([
                        bytes[i + 2],
                        bytes[i + 3],
                        bytes[i + 4],
                        bytes[i + 5],
                        bytes[i + 6],
                        bytes[i + 7],
                        bytes[i + 8],
                        bytes[i + 9],
                    ]);
                    // Test fixtures never carry a 64-bit length; the fallible
                    // conversion keeps the walker portable to 32-bit targets.
                    usize::try_from(len64).expect("test WS frame length fits usize")
                }
            };
            let mask_len = if masked { 4 } else { 0 };
            let payload_start = i + header_len + mask_len;
            let payload_end = payload_start + payload_len;
            if payload_end > bytes.len() {
                break;
            }
            let mut payload = bytes[payload_start..payload_end].to_vec();
            if masked {
                let mask = &bytes[i + header_len..i + header_len + 4];
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[index % 4];
                }
            }
            frames.push((opcode, payload));
            i = payload_end;
        }
        frames
    }

    /// R13 F4 regression: a LEGAL prefix sitting within 32 bytes of the
    /// 128 KiB decoder cap (1040 masked 120-byte Pings = 131040 B) must be
    /// drained/answered BEFORE the live 16 KiB burst is read. The old
    /// read-first shape pushed the burst into the still-full decoder, tripped
    /// `MAX_CLIENT_BUF` and answered 1009 (`88 02 03 F1`) instead of echoing
    /// the final Close(1000) (`88 02 03 E8`) and returning 1170 Pongs.
    #[test]
    // Single end-to-end acceptance scenario (prefix setup + live burst +
    // frame-walk assertions); splitting it would obscure the regression.
    #[allow(clippy::too_many_lines)]
    fn r13_f4_near_cap_legal_prefix_then_live_burst_close_is_clean() {
        use std::net::{Shutdown, TcpListener};

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(r6_mock_read_until_close);
        let mut herdr = HerdrAttachStream::open(&sock_path, "t1", 80, 24)
            .expect("HerdrAttachStream::open against mock core");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let mut browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        let reader_stream = browser
            .try_clone()
            .expect("clone browser stream for the concurrent reader");
        let _ = reader_stream.set_read_timeout(Some(Duration::from_secs(20)));
        let reader = std::thread::spawn(move || {
            let mut stream = reader_stream;
            let mut seen = Vec::new();
            let mut buf = [0_u8; 16 * 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => seen.extend_from_slice(&buf[..read]),
                }
            }
            seen
        });
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");

        // Legal near-cap prefix delivered as the primed `trailing` buffer
        // (exactly what run_attach_thread splices from the upgrade drain +
        // lease tail).
        let mask = [0x0A, 0x1B, 0x2C, 0x3D];
        let ping_payload = vec![0x5A_u8; 120];
        let mut prefix = Vec::with_capacity(1040 * 126);
        for _ in 0..1040 {
            prefix.extend_from_slice(&masked_frame(OP_PING, true, &ping_payload, mask));
        }
        assert_eq!(prefix.len(), 131_040, "1040 * 126-byte Ping frames");
        assert!(prefix.len() < MAX_CLIENT_BUF);
        assert!(MAX_CLIENT_BUF - prefix.len() < 64, "only 32 B headroom");

        // Live burst already queued in the socket before the session runs:
        // 130 more 120-byte masked Pings (16380 B) + masked Close(1000)
        // (8 B) = 16388 B, followed by the TCP FIN.
        let mut burst = Vec::with_capacity(16_388);
        for _ in 0..130 {
            burst.extend_from_slice(&masked_frame(OP_PING, true, &ping_payload, mask));
        }
        burst.extend_from_slice(&masked_frame(OP_CLOSE, true, &[0x03, 0xE8], mask));
        assert_eq!(burst.len(), 16_388);
        browser
            .write_all(&burst)
            .expect("write the live Ping+Close burst");
        browser
            .shutdown(Shutdown::Write)
            .expect("half-close browser write side after the burst");

        run_session(client, &mut herdr, prefix, "t1", StreamDeadline::Unbounded);

        let seen = reader.join().expect("concurrent browser reader thread");

        // The session must NOT have emitted a 1009 close anywhere.
        assert!(
            !r6_contains(&seen, &[0x88, 0x02, 0x03, 0xF1]),
            "R13 F4 regression: session answered 1009 (88 02 03 f1) in {seen_len} bytes",
            seen_len = seen.len()
        );
        // The clean Close(1000) echo must be present.
        assert!(
            r6_contains(&seen, &[0x88, 0x02, 0x03, 0xE8]),
            "expected clean Close(1000) echo (88 02 03 e8) in {} bytes",
            seen.len()
        );

        let frames = r13_walk_ws_frames(&seen);
        let pongs: Vec<&(u8, Vec<u8>)> = frames
            .iter()
            .filter(|(opcode, _)| *opcode == OP_PONG)
            .collect();
        assert_eq!(
            pongs.len(),
            1170,
            "1040 prefix Pings + 130 live Pings must each get a Pong; frames={}",
            frames.len()
        );
        assert!(
            pongs
                .iter()
                .all(|(_, payload)| payload.len() == 120 && payload.iter().all(|&b| b == 0x5A)),
            "every Pong must echo the full 120-byte Ping payload"
        );
        let close_codes: Vec<u16> = frames
            .iter()
            .filter(|(opcode, payload)| *opcode == OP_CLOSE && payload.len() >= 2)
            .map(|(_, payload)| u16::from_be_bytes([payload[0], payload[1]]))
            .collect();
        assert_eq!(
            close_codes,
            vec![1000],
            "the only terminal Close must be the echoed 1000, never 1009"
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");

        // The mock core observed the channel-7 WIRE_CLOSE.
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "expected channel-7 WIRE_CLOSE, recorded={recorded:?}"
        );
        drop(recorded);
    }

    /// Reader that yields `partial` bytes (< the drain cap) and then fails
    /// with a deterministic I/O error.
    struct R13PartialThenIoReader {
        partial: Vec<u8>,
        pos: usize,
    }

    impl io::Read for R13PartialThenIoReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pos < self.partial.len() {
                let n = buf.len().min(self.partial.len() - self.pos);
                buf[..n].copy_from_slice(&self.partial[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "r13 injected prefix drain failure",
                ))
            }
        }
    }

    /// R13 F5: a partial prefix (< cap) followed by an I/O error must surface
    /// `PrefixDrainError::Io` (the production caller resets and returns without
    /// splicing the incomplete prefix).
    #[test]
    fn r13_f5_drain_prefix_partial_then_io_error_is_io_variant() {
        let mut reader = R13PartialThenIoReader {
            partial: vec![0xAB; 100],
            pos: 0,
        };
        let result = drain_upgrade_prefix(&mut reader, 128);
        assert!(
            matches!(result, Err(PrefixDrainError::Io(ref error))
                if error.kind() == io::ErrorKind::ConnectionReset),
            "partial-then-Io drain must be PrefixDrainError::Io(ConnectionReset)"
        );
    }

    /// R13 F5: the cap boundary is exact — `cap+1` collected bytes are
    /// `TooLarge { len: cap+1, cap }`; exactly `cap` bytes are Ok.
    #[test]
    fn r13_f5_drain_prefix_cap_boundary_and_short_ok() {
        let too_large = drain_upgrade_prefix(&mut io::Cursor::new(vec![0_u8; 5]), 4);
        if let Err(PrefixDrainError::TooLarge { len, cap }) = too_large {
            assert_eq!(len, 5);
            assert_eq!(cap, 4);
        } else {
            panic!("5 bytes against a 4-byte cap must be TooLarge");
        }

        let exact = drain_upgrade_prefix(&mut io::Cursor::new(vec![0xCD; 4]), 4)
            .expect("exactly cap bytes is a successful drain");
        assert_eq!(exact.len(), 4);
        assert!(exact.iter().all(|&b| b == 0xCD));

        let short = drain_upgrade_prefix(&mut io::Cursor::new(vec![0xEF; 3]), 4)
            .expect("a short clean EOF prefix is successful");
        assert_eq!(short.len(), 3);
    }

    /// R14 M4: the pure read-length helper must honor all three limits and
    /// the exact overshoot vector from the Codex finding — with
    /// `MAX_CLIENT_BUF - 1` bytes already read this turn and a fully drained
    /// decoder, the old `remaining.min(chunk)` requested a full 16 KiB; the
    /// fixed helper requests exactly the 1 byte of turn budget left.
    #[test]
    fn r14_turn_read_len_bounds_by_turn_budget() {
        // The exact R14 overshoot scenario.
        assert_eq!(
            turn_read_len(MAX_CLIENT_BUF, MAX_CLIENT_BUF - 1, CLIENT_READ_CHUNK),
            1,
            "one turn byte left must request exactly one byte, not a 16 KiB chunk"
        );
        // Budget exhausted -> zero (the caller breaks before issuing a read).
        assert_eq!(
            turn_read_len(MAX_CLIENT_BUF, MAX_CLIENT_BUF, CLIENT_READ_CHUNK),
            0
        );
        // Early in the turn the chunk size is the binding limit.
        assert_eq!(
            turn_read_len(MAX_CLIENT_BUF, 0, CLIENT_READ_CHUNK),
            CLIENT_READ_CHUNK
        );
        assert_eq!(
            turn_read_len(MAX_CLIENT_BUF, 1024, CLIENT_READ_CHUNK),
            CLIENT_READ_CHUNK
        );
        // Decoder capacity tighter than the turn budget binds first.
        assert_eq!(
            turn_read_len(10, MAX_CLIENT_BUF - 100, CLIENT_READ_CHUNK),
            10
        );
        // A turn with little budget left and a tight decoder takes the min.
        assert_eq!(turn_read_len(4, MAX_CLIENT_BUF - 2, CLIENT_READ_CHUNK), 2);
        // Saturating arithmetic never panics at any cumulative count.
        for already in [
            0usize,
            1,
            CLIENT_READ_CHUNK,
            MAX_CLIENT_BUF - CLIENT_READ_CHUNK,
            MAX_CLIENT_BUF - 1,
            MAX_CLIENT_BUF,
            MAX_CLIENT_BUF + 1_000_000,
        ] {
            let len = turn_read_len(MAX_CLIENT_BUF, already, CLIENT_READ_CHUNK);
            assert!(len <= CLIENT_READ_CHUNK);
            assert!(len <= MAX_CLIENT_BUF.saturating_sub(already));
        }
    }

    /// R14 M4: a short-read harness that mirrors the `run_session` read turn
    /// loop — every simulated read returns between 1 and the requested length
    /// (adversarial short reads, plus full-chunk reads at the cap boundary)
    /// and the decoder is drained after each push — must never accumulate
    /// more than [`MAX_CLIENT_BUF`] bytes in one turn, even by one byte.
    #[test]
    fn r14_short_read_harness_never_overshoots_turn_cap() {
        // Deterministic LCG so the adversarial short-read pattern is stable.
        // The shift leaves at most 31 bits, so the value fits `usize` on every
        // supported target (the `try_from` also keeps clippy's
        // cast_possible_truncation gate green).
        let mut state: u64 = 0x4601_4004;
        let mut next_random = || -> usize {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(state >> 33).expect("LCG shifted value fits usize")
        };

        for scenario in 0..64u32 {
            let mut bytes_read_this_turn: usize = 0;
            let mut reads = 0usize;
            loop {
                // The drain sweep after every push reclaims complete events,
                // so the decoder is empty at the top of each read — the exact
                // R14 overshoot vector (decoder capacity is full 128 KiB).
                let remaining = MAX_CLIENT_BUF;
                // Then the per-turn budget yield (clean break).
                let turn_remaining = MAX_CLIENT_BUF.saturating_sub(bytes_read_this_turn);
                if turn_remaining == 0 {
                    break;
                }
                let read_len = turn_read_len(remaining, bytes_read_this_turn, CLIENT_READ_CHUNK);
                assert!(
                    read_len > 0,
                    "non-zero budget must yield a positive read len"
                );
                assert!(read_len <= turn_remaining);
                assert!(read_len <= remaining);
                assert!(read_len <= CLIENT_READ_CHUNK);

                // Simulate the kernel returning a short read. Scenario 0 is
                // the worst case: every read returns the FULL requested length
                // (the original overshoot vector). Other scenarios mix
                // 1-byte trickles and random short reads.
                let returned = if scenario == 0 {
                    read_len
                } else if scenario % 3 == 0 {
                    1
                } else {
                    1 + (next_random() % read_len)
                };
                assert!(returned <= read_len);

                bytes_read_this_turn = bytes_read_this_turn
                    .checked_add(returned)
                    .expect("turn accounting stays in usize");
                reads += 1;

                assert!(
                    bytes_read_this_turn <= MAX_CLIENT_BUF,
                    "scenario {scenario} overshot the turn cap: \
                     {bytes_read_this_turn} > {MAX_CLIENT_BUF} after {reads} reads"
                );
                if bytes_read_this_turn >= MAX_CLIENT_BUF {
                    // Production breaks after the post-read budget check.
                    break;
                }
                // Harness runaway tripwire. Every simulated read returns at
                // least one byte and the loop terminates at the cap, so the
                // read count can never exceed MAX_CLIENT_BUF (the all-1-byte
                // scenario legitimately performs exactly 128 KiB reads).
                assert!(
                    reads <= MAX_CLIENT_BUF,
                    "harness read count {reads} exceeded the one-byte-per-read bound"
                );
            }
            assert!(bytes_read_this_turn <= MAX_CLIENT_BUF);
            // The full-read scenario must land EXACTLY on the cap: every
            // requested length is clamped to the remaining turn budget, so
            // the old full-chunk overshoot (up to CHUNK-1 bytes past the
            // budget) is closed at the boundary. The helper-level tooth
            // covers the MAX-1 -> read_len == 1 edge directly.
            if scenario == 0 {
                assert_eq!(bytes_read_this_turn, MAX_CLIENT_BUF);
            }
        }
    }

    // ───────────── R15-3: fatal client parse abort must exit promptly ─────────────

    /// Collect every byte a browser peer receives until a STRICT orderly EOF
    /// (`Ok(0)`). R16-1: a read timeout, `ConnectionReset`, `TimedOut` or
    /// any other I/O error is returned as `Err` — the old `_ => break`
    /// swallowed RST/timeout and let tests pass even when the session tore
    /// the socket down with an RST over unread receive bytes. `Interrupted`
    /// is retried.
    fn r15_spawn_wire_collector(
        browser: std::net::TcpStream,
    ) -> std::thread::JoinHandle<io::Result<Vec<u8>>> {
        let mut stream = browser;
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("collector read timeout");
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 8192];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => return Ok(seen),
                    Ok(read) => seen.extend_from_slice(&chunk[..read]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        // Retry the read: the match arm completing naturally
                        // repeats the loop (an explicit `continue` would be
                        // redundant here and trips clippy::needless_continue).
                    }
                    Err(error) => return Err(error),
                }
            }
        })
    }

    /// Read the browser wire on a dedicated thread; the first time `trigger`
    /// appears in the accumulated server bytes, write `malformed` through a
    /// cloned writer (the fatal client bytes standing in for a missing Close
    /// echo), then keep collecting until a STRICT orderly EOF. Returns
    /// `io::Result<Vec<u8>>` so a `ConnectionReset`/timeout surfaces as a
    /// test failure instead of being swallowed (R16-1).
    fn r15_spawn_malformed_after_close_reader(
        mut browser: std::net::TcpStream,
        trigger: &[u8],
        malformed: &[u8],
    ) -> std::thread::JoinHandle<io::Result<Vec<u8>>> {
        let mut writer = browser
            .try_clone()
            .expect("clone browser writer for the malformed reply");
        browser
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("browser read timeout");
        let trigger = trigger.to_vec();
        let malformed = malformed.to_vec();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 8192];
            let mut sent = false;
            loop {
                match browser.read(&mut chunk) {
                    Ok(0) => return Ok(seen),
                    Ok(read) => {
                        seen.extend_from_slice(&chunk[..read]);
                        if !sent && r6_contains(&seen, &trigger) {
                            sent = true;
                            writer.write_all(&malformed)?;
                            writer.flush()?;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        // Retry the read: the match arm completing naturally
                        // repeats the loop (an explicit `continue` would be
                        // redundant here and trips clippy::needless_continue).
                    }
                    Err(error) => return Err(error),
                }
            }
        })
    }

    /// R15-3 tooth (a): an UNMASKED client frame is an immediate 1002
    /// protocol error (RFC 6455 §5.1). With trailing garbage and the write
    /// FIN already queued, the session must arm the 1002 Close, clear the
    /// decoder, drop the echo wait and return in well under the 2 s
    /// CLOSE_GRACE (the R13/R14 shape re-drained the unconsumed bad bytes
    /// every tick and busy-spun until the grace backstop). The browser sees
    /// exactly one Close — 1002 with the protocol-error reason — followed by
    /// EOF; the mock herdr records a channel-7 WIRE_CLOSE.
    #[test]
    fn r15_run_session_fatal_unmasked_frame_exits_fast_with_1002() {
        use std::net::{Shutdown, TcpListener};

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(r6_mock_read_until_close);

        let mut herdr = HerdrAttachStream::open(&sock_path, "r15-a", 80, 24)
            .expect("HerdrAttachStream::open against R15-a mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let mut browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");

        // Fatal wire: an unmasked TEXT frame (mask bit clear) carrying
        // "hello", followed by unread trailing garbage. The decoder rejects
        // the frame at the mask check BEFORE consuming it from its buffer.
        let mut bad = Vec::new();
        bad.extend_from_slice(&[0x81, 0x05, b'h', b'e', b'l', b'l', b'o']);
        bad.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x01, 0x02, 0x03]);
        browser
            .write_all(&bad)
            .expect("write unmasked fatal frame plus trailing garbage");
        browser
            .shutdown(Shutdown::Write)
            .expect("half-close browser write side after the bad bytes");

        let reader = r15_spawn_wire_collector(browser);

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "r15-a",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "fatal parse abort must exit promptly instead of riding CLOSE_GRACE; \
             elapsed={elapsed:?}"
        );

        let seen = reader
            .join()
            .expect("wire collector joined")
            .expect("collector must observe a strict orderly Ok(0) EOF, not RST/timeout");
        let messages = r7_parse_ws_messages(&seen);
        let closes: Vec<(u16, Vec<u8>)> = messages
            .iter()
            .filter_map(|message| match message {
                R7WsMessage::Close(code, reason) => Some((*code, reason.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            closes.len(),
            1,
            "exactly one Close frame expected: messages={messages:?} wire={seen:?}"
        );
        assert_eq!(
            closes[0],
            (CLOSE_PROTOCOL, b"websocket protocol error".to_vec()),
            "the fatal unmasked frame must produce Close(1002, \"websocket protocol error\"); \
             wire={seen:?}"
        );
        // The 1002 Close is the final server wire bytes (the session drops the
        // client right after flushing; the collector then observes EOF). Frame
        // is FIN+Close (0x88), unmasked payload length 26 = 2 code bytes +
        // the 24-byte reason "websocket protocol error" (0x1A), code 1002
        // (0x03 0xEA).
        assert!(
            seen.windows(4)
                .any(|window| window == [0x88, 0x1A, 0x03, 0xEA]),
            "the 1002 Close header/code must be on the wire: tail={:?}",
            &seen[seen.len().saturating_sub(40)..]
        );
        assert!(
            seen.ends_with(b"websocket protocol error"),
            "the protocol-error reason must be the final wire bytes: tail={:?}",
            &seen[seen.len().saturating_sub(40)..]
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "the session must queue a channel-7 WIRE_CLOSE back to the mock: {recorded:?}"
        );
        drop(recorded);
    }

    /// R15-3 tooth (b): the session has already sent the herdr-initiated
    /// 1000 Close with `wait_echo == true` (PreserveQueued) when the peer
    /// answers with malformed/unmasked bytes plus trailing garbage instead
    /// of a Close echo. The abort must clear the echo wait on the EXISTING
    /// CloseDown (`begin_close` is a no-op because `close_sent` is already
    /// true), so the browser receives exactly one Close — the original 1000
    /// with empty reason — followed by EOF, and `run_session` returns under
    /// 500 ms instead of spinning to the 2 s grace.
    #[test]
    fn r15_run_session_closing_1000_then_malformed_bytes_single_close_fast() {
        use std::net::TcpListener;

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            // The herdr side closes gracefully immediately after the
            // handshake: the session translates the channel-7 WIRE_CLOSE into
            // the preserved empty-reason 1000 Close and arms wait_echo.
            conn.write_all(&r6_mock_wire_frame(7, 2, &[]))
                .expect("mock writes the empty Herdr Close");
            conn.flush().expect("mock flushes the Herdr Close");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "r15-b", 80, 24)
            .expect("HerdrAttachStream::open against R15-b mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");

        // Malformed payload sent only after the reader observes the server's
        // 1000 Close on the wire: an unmasked frame plus trailing garbage,
        // never a masked Close echo.
        let mut malformed = Vec::new();
        malformed.extend_from_slice(&[0x81, 0x03, b'x', b'y', b'z']);
        malformed.extend_from_slice(&[0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let reader = r15_spawn_malformed_after_close_reader(
            browser,
            &[0x88, 0x02, 0x03, 0xE8],
            malformed.as_slice(),
        );

        let started = Instant::now();
        run_session(
            client,
            &mut herdr,
            Vec::new(),
            "r15-b",
            StreamDeadline::Unbounded,
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "malformed bytes arriving during an in-flight 1000 close must abort \
             promptly instead of waiting out CLOSE_GRACE; elapsed={elapsed:?}"
        );

        let seen = reader
            .join()
            .expect("trigger reader thread joined")
            .expect("trigger reader must observe a strict orderly Ok(0) EOF, not RST/timeout");
        let messages = r7_parse_ws_messages(&seen);
        let closes: Vec<(u16, Vec<u8>)> = messages
            .iter()
            .filter_map(|message| match message {
                R7WsMessage::Close(code, reason) => Some((*code, reason.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            closes.len(),
            1,
            "exactly one Close (the original 1000) is allowed — no duplicate 1002: \
             messages={messages:?} wire={seen:?}"
        );
        assert_eq!(
            closes[0].0, CLOSE_NORMAL,
            "the single Close must be the original 1000, got {closes:?}"
        );
        assert_eq!(
            closes[0].1,
            Vec::<u8>::new(),
            "the herdr empty-reason close must keep its empty reason: {closes:?}"
        );
        assert!(
            seen.ends_with(&[0x88, 0x02, 0x03, 0xE8]),
            "the 1000 Close must remain the final wire bytes (no trailing 1002): \
             tail={:?}",
            &seen[seen.len().saturating_sub(16)..]
        );

        drop(herdr);
        mock.join().expect("mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "the session must acknowledge the herdr Close with a channel-7 WIRE_CLOSE: \
             {recorded:?}"
        );
        drop(recorded);
    }

    // ───────────── R16-1: orderly TCP teardown after fatal abort ─────────────

    /// R16-1/R17-2 deterministic burst driver. The thread owns the browser
    /// read side and a cloned write handle. Until `trigger` appears in the
    /// accumulated server wire it only reads; the first match makes it write
    /// `burst` in two write boundaries (the fatal frame first, the trailing
    /// bulk second). The peer write side is deliberately NOT half-closed:
    /// the returned `writer` stays open after the collector observes the
    /// server's strict orderly `Ok(0)` EOF, so the caller can prove the
    /// session already flushed Data + `Close` and issued its own Write FIN
    /// while the browser→server FIN is still held back; the caller then
    /// releases that FIN and watches `run_session` exit. Collection continues
    /// until a STRICT orderly EOF; any read error (including a
    /// `ConnectionReset` from an RST teardown) is returned as `Err` instead
    /// of being swallowed.
    fn r16_spawn_burst_reader(
        mut browser: std::net::TcpStream,
        trigger: Vec<u8>,
        burst: Vec<u8>,
    ) -> std::thread::JoinHandle<io::Result<(Vec<u8>, std::net::TcpStream)>> {
        let mut writer = browser
            .try_clone()
            .expect("clone browser writer for the R16 burst");
        browser
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("R16 burst reader read timeout");
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 8192];
            let mut fired = false;
            loop {
                match browser.read(&mut chunk) {
                    Ok(0) => return Ok((seen, writer)),
                    Ok(read) => {
                        seen.extend_from_slice(&chunk[..read]);
                        if !fired && r6_contains(&seen, &trigger) {
                            fired = true;
                            let frame_len = 7.min(burst.len());
                            writer.write_all(&burst[..frame_len])?;
                            writer.write_all(&burst[frame_len..])?;
                            writer.flush()?;
                            // R17-2: the peer FIN is intentionally held back.
                            // The caller receives `writer` and shuts its write
                            // side only after asserting `run_session` is still
                            // alive awaiting the drain EOF.
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        // Retry the read: the match arm completing naturally
                        // repeats the loop (an explicit `continue` would be
                        // redundant here and trips clippy::needless_continue).
                    }
                    Err(error) => return Err(error),
                }
            }
        })
    }

    /// R16-1 tooth (a), R17-2 hardened: a queued herdr Data frame reaches the
    /// browser BEFORE the fatal 1002. The peer then bursts an unmasked
    /// malformed frame plus 64 KiB of trailing garbage spanning multiple
    /// 16 KiB reads, but HOLDS its write-side FIN. The session must flush
    /// Data then `Close(1002, "websocket protocol error")`, issue its own
    /// orderly Write FIN and drain the queued trailing bytes to the peer EOF
    /// only after the test releases the held FIN. The collector must observe
    /// a strict `Ok(0)` EOF with no RST while the peer write side is still
    /// open; an 80 ms probe must then prove `run_session` is still alive
    /// awaiting the peer FIN, and releasing that FIN must make it exit within
    /// 500 ms. The whole handshake completes under 1 s.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn r16_run_session_split_burst_drains_orderly_eof_with_1002() {
        use std::net::TcpListener;

        const MARKER: &[u8] = b"R16-T1-QUEUED-DATA-BEFORE-1002-0001";

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            conn.write_all(&r6_mock_wire_frame(7, 0, MARKER))
                .expect("mock writes the queued channel-7 Data marker");
            conn.flush().expect("mock flushes the queued Data");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "r16-a", 80, 24)
            .expect("HerdrAttachStream::open against R16-a mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");

        // Fatal unmasked TEXT frame ("hello") + exactly 64 KiB trailing
        // garbage: ~65.5 KiB of input spans four 16 KiB read chunks.
        let mut burst = Vec::new();
        burst.extend_from_slice(&[0x81, 0x05, b'h', b'e', b'l', b'l', b'o']);
        let trailing = vec![0x5A_u8; 64 * 1024];
        burst.extend_from_slice(&trailing);

        // R17-2 (Codex High CR R15): the reader keeps the peer write side
        // open and returns it with the collected wire. Run `run_session` on a
        // worker so the test can prove the ordering — the browser sees the
        // full Data + terminal Close + strict server EOF BEFORE the peer FIN
        // is released, while the session is still alive awaiting that FIN.
        let reader = r16_spawn_burst_reader(browser, MARKER.to_vec(), burst);
        let (session_done_tx, session_done_rx) = std::sync::mpsc::channel::<()>();
        let orchestration_started = Instant::now();
        let session_handle = std::thread::spawn(move || {
            run_session(
                client,
                &mut herdr,
                Vec::new(),
                "r16-a",
                StreamDeadline::Unbounded,
            );
            let _ = session_done_tx.send(());
            herdr
        });

        // Join the collector FIRST: it can only reach strict Ok(0) after the
        // session flushed the queued Data + the 1002 Close and issued its own
        // Write FIN behind them. The returned `writer` is the still-open
        // browser→server half (peer FIN held back).
        let (seen, writer) = reader
            .join()
            .expect("R16-a burst reader thread joined")
            .expect(
                "R16-a browser wire must end with a strict orderly Ok(0) EOF \
                     while the peer FIN is held back (no ConnectionReset/timeout)",
            );

        // The session must still be running: it has discarded the queued
        // burst but cannot observe the held-back peer FIN, so it must not have
        // returned or dropped the socket prematurely.
        assert!(
            matches!(
                session_done_rx.recv_timeout(Duration::from_millis(80)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "R16-a run_session must stay alive awaiting the held-back peer FIN \
             after the browser observed strict EOF"
        );

        // Release the peer FIN; the post-abort drain reaches EOF and the
        // session exits promptly (level-triggered poll wakes immediately).
        writer
            .shutdown(std::net::Shutdown::Write)
            .expect("R16-a send the held-back peer FIN");
        assert!(
            session_done_rx
                .recv_timeout(Duration::from_millis(500))
                .is_ok(),
            "R16-a run_session must exit within 500 ms of the peer FIN"
        );

        let herdr = session_handle
            .join()
            .expect("R16-a run_session worker thread joined");
        let elapsed = orchestration_started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "R16-a held-FIN handshake plus drain must complete under 1 s; elapsed={elapsed:?}"
        );

        let messages = r7_parse_ws_messages(&seen);

        let data_pos = messages.iter().position(|message| {
            matches!(message, R7WsMessage::Binary(payload) if payload.as_slice() == MARKER)
        });
        assert!(
            data_pos.is_some(),
            "the queued marker Data must reach the browser as one Binary message: \
             messages={messages:?}"
        );
        let close_pos = messages
            .iter()
            .position(|message| matches!(message, R7WsMessage::Close(..)))
            .expect("exactly the terminal Close must be present");
        assert_eq!(
            messages
                .iter()
                .filter_map(|message| match message {
                    R7WsMessage::Close(code, reason) => Some((*code, reason.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![(CLOSE_PROTOCOL, b"websocket protocol error".to_vec())],
            "the split fatal burst must produce exactly Close(1002, protocol error): \
             wire={seen:?}"
        );
        assert!(
            data_pos.unwrap() < close_pos,
            "queued Data must be ordered BEFORE the 1002 Close: messages={messages:?}"
        );
        assert!(
            seen.windows(4)
                .any(|window| window == [0x88, 0x1A, 0x03, 0xEA]),
            "the 1002 Close header/code must be on the wire: tail={:?}",
            &seen[seen.len().saturating_sub(40)..]
        );
        assert!(
            seen.ends_with(b"websocket protocol error"),
            "the 1002 reason must be the final server bytes: tail={:?}",
            &seen[seen.len().saturating_sub(40)..]
        );

        drop(herdr);
        mock.join().expect("R16-a mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "the session must record a channel-7 WIRE_CLOSE back to the mock: {recorded:?}"
        );
        drop(recorded);
    }

    /// R16-1 tooth (b), R17-2 hardened: ≥128 KiB of queued Data frames and
    /// the empty-reason `Close(1000)` (PreserveQueued) are already on the
    /// wire when the peer observes the 1000 trigger and answers with a
    /// 64 KiB split malformed burst, but HOLDS its write-side FIN. The
    /// abort must keep the ORIGINAL single 1000 (no duplicate 1002), the
    /// browser must reassemble all 128 KiB of Data and reach strict EOF with
    /// no RST while the peer write side is still open; an 80 ms probe proves
    /// `run_session` is still awaiting the peer FIN, releasing it makes the
    /// session exit within 500 ms, and the whole handshake stays under 1 s.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn r16_run_session_128k_data_preserved_1000_then_64k_malformed_strict_eof() {
        use std::net::TcpListener;

        let (sock_path, _dir, mock_frames, mock) = spawn_r6_mock_herdr(|conn, frames| {
            // 128 KiB of channel-7 Data (the session fragments it into eight
            // 16 KiB WS continuation frames), THEN the empty herdr Close that
            // becomes the preserved empty-reason 1000.
            let data = vec![0x5A_u8; 128 * 1024];
            conn.write_all(&r6_mock_wire_frame(7, 0, &data))
                .expect("mock writes 128 KiB channel-7 Data");
            conn.write_all(&r6_mock_wire_frame(7, 2, &[]))
                .expect("mock writes the empty herdr Close after Data");
            conn.flush().expect("mock flushes Data and Close");
            r6_mock_read_until_close(conn, frames);
        });

        let mut herdr = HerdrAttachStream::open(&sock_path, "r16-b", 80, 24)
            .expect("HerdrAttachStream::open against R16-b mock");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let peer_addr = listener.local_addr().expect("listener local addr");
        let browser = std::net::TcpStream::connect(peer_addr).expect("connect browser peer");
        browser.set_nodelay(true).expect("browser TCP_NODELAY");
        let (client, _accepted) = listener.accept().expect("accept session client");
        client
            .set_nonblocking(true)
            .expect("session client nonblocking");
        client
            .set_nodelay(true)
            .expect("session client TCP_NODELAY");

        // Malformed reply sent only after the reader observes the empty 1000
        // (`88 02 03 E8`): an unmasked frame + garbage + 64 KiB trailing.
        let mut burst = Vec::new();
        burst.extend_from_slice(&[0x81, 0x03, b'x', b'y', b'z']);
        burst.extend_from_slice(&[0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let trailing = vec![0xA5_u8; 64 * 1024];
        burst.extend_from_slice(&trailing);

        // R17-2 (Codex High CR R15): same held-FIN ordering proof as T1.
        let reader = r16_spawn_burst_reader(browser, [0x88, 0x02, 0x03, 0xE8].to_vec(), burst);
        let (session_done_tx, session_done_rx) = std::sync::mpsc::channel::<()>();
        let orchestration_started = Instant::now();
        let session_handle = std::thread::spawn(move || {
            run_session(
                client,
                &mut herdr,
                Vec::new(),
                "r16-b",
                StreamDeadline::Unbounded,
            );
            let _ = session_done_tx.send(());
            herdr
        });

        // Collector first: strict Ok(0) after the preserved 1000 + all Data
        // while the peer write half (`writer`) remains open.
        let (seen, writer) = reader
            .join()
            .expect("R16-b burst reader thread joined")
            .expect(
                "R16-b browser wire must end with a strict orderly Ok(0) EOF \
                     while the peer FIN is held back (no ConnectionReset/timeout)",
            );

        // Session still alive awaiting the held-back peer FIN.
        assert!(
            matches!(
                session_done_rx.recv_timeout(Duration::from_millis(80)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "R16-b run_session must stay alive awaiting the held-back peer FIN \
             after the browser observed strict EOF"
        );

        // Release FIN → drain EOF → prompt session exit.
        writer
            .shutdown(std::net::Shutdown::Write)
            .expect("R16-b send the held-back peer FIN");
        assert!(
            session_done_rx
                .recv_timeout(Duration::from_millis(500))
                .is_ok(),
            "R16-b run_session must exit within 500 ms of the peer FIN"
        );

        let herdr = session_handle
            .join()
            .expect("R16-b run_session worker thread joined");
        let elapsed = orchestration_started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "R16-b held-FIN handshake plus drain must complete under 1 s; elapsed={elapsed:?}"
        );

        let messages = r7_parse_ws_messages(&seen);

        let binary: Vec<&Vec<u8>> = messages
            .iter()
            .filter_map(|message| match message {
                R7WsMessage::Binary(payload) => Some(payload),
                _ => None,
            })
            .collect();
        assert_eq!(
            binary.len(),
            1,
            "the 128 KiB Data must reassemble into exactly one Binary message: \
             messages={messages:?}"
        );
        assert_eq!(binary[0].len(), 128 * 1024, "reassembled Data length");
        assert!(
            binary[0].iter().all(|byte| *byte == 0x5A),
            "reassembled Data payload must be the full 128 KiB pattern"
        );

        let closes: Vec<(u16, Vec<u8>)> = messages
            .iter()
            .filter_map(|message| match message {
                R7WsMessage::Close(code, reason) => Some((*code, reason.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            closes,
            vec![(CLOSE_NORMAL, Vec::<u8>::new())],
            "the single Close must remain the preserved empty-reason 1000 \
             (no duplicate 1002): messages={messages:?} wire={seen:?}"
        );
        assert!(
            seen.ends_with(&[0x88, 0x02, 0x03, 0xE8]),
            "the 1000 Close must stay the final server wire bytes: tail={:?}",
            &seen[seen.len().saturating_sub(16)..]
        );
        assert!(
            !seen
                .windows(4)
                .any(|window| window == [0x88, 0x1A, 0x03, 0xEA]),
            "no 1002 Close may be appended after the preserved 1000: wire={seen:?}"
        );

        drop(herdr);
        mock.join().expect("R16-b mock herdr thread joined");
        let recorded = mock_frames.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded
                .iter()
                .any(|(channel, kind, _payload)| *channel == 7 && *kind == 2),
            "the session must acknowledge the herdr Close with a channel-7 WIRE_CLOSE: \
             {recorded:?}"
        );
        drop(recorded);
    }

    /// R16-1 tooth (c), R17-3 hardened: the direct drain helper discards into
    /// the scratch, returns `Capped` at EXACTLY [`MAX_ABORT_DRAIN_BYTES`]
    /// cumulative bytes (no overshoot — exercised with a 3000-byte scratch
    /// that does NOT divide 1 MiB, so the final read is clamped by
    /// `min(cap_left)` to 1576), short-circuits once the counter is at the
    /// cap, and a fresh counter drains exactly the 64 leftover bytes plus the
    /// peer FIN to `Eof`. A companion fresh-pair check starts the counter
    /// 17 bytes below the cap (`cap_left = 17 < scratch.len()`) and proves
    /// the helper reads exactly those 17 prefix bytes, latches at the cap,
    /// and leaves the 64 trailing bytes intact up to the FIN.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn r16_drain_aborted_client_caps_at_exactly_one_mib() {
        use std::net::{Shutdown, TcpListener};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind cap-test listener");
        let addr = listener.local_addr().expect("cap-test local addr");
        let mut peer = std::net::TcpStream::connect(addr).expect("connect cap-test peer");
        let (mut client, _accepted) = listener.accept().expect("accept cap-test client");
        client
            .set_nonblocking(true)
            .expect("cap-test client nonblocking");

        // Feed 1 MiB + 64 bytes from a writer thread so the blocking peer
        // write cannot fill the loopback buffers and stall before the drain.
        let writer = std::thread::spawn(move || {
            let payload = vec![0xAB_u8; MAX_ABORT_DRAIN_BYTES + 64];
            peer.write_all(&payload)
                .expect("writer feeds the cap-sized burst");
            peer.shutdown(Shutdown::Write)
                .expect("writer sends FIN after the burst");
        });

        // R17-3: a scratch size that does NOT divide the cap
        // (1_048_576 % 3000 == 1576 != 0). The final cap-reaching read must
        // be clamped via `scratch.len().min(cap_left)` to exactly 1576 bytes
        // instead of a full 3000-byte read that would overshoot the counter.
        let mut scratch = [0_u8; 3000];
        let mut drained = 0_usize;
        let cap_deadline = Instant::now() + Duration::from_secs(10);
        let mut capped = false;
        while Instant::now() < cap_deadline {
            match drain_aborted_client(&mut client, &mut scratch, &mut drained) {
                AbortDrain::Capped => {
                    capped = true;
                    break;
                }
                AbortDrain::Eof => panic!("EOF before the 1 MiB cap (drained={drained})"),
                AbortDrain::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        assert!(
            capped,
            "the drain must reach the 1 MiB cap within the deadline"
        );
        assert_eq!(
            drained, MAX_ABORT_DRAIN_BYTES,
            "the cap must latch at exactly MAX_ABORT_DRAIN_BYTES with no overshoot"
        );
        assert_eq!(
            drain_aborted_client(&mut client, &mut scratch, &mut drained),
            AbortDrain::Capped,
            "a counter already at the cap must short-circuit Capped"
        );

        // A fresh counter drains the 64 leftover bytes and the peer FIN to
        // EOF, proving the socket itself stays orderly after the cap latch.
        let mut rest = 0_usize;
        let eof_deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_eof = false;
        while Instant::now() < eof_deadline {
            match drain_aborted_client(&mut client, &mut scratch, &mut rest) {
                AbortDrain::Eof => {
                    saw_eof = true;
                    break;
                }
                AbortDrain::Capped => panic!("the 64-byte remainder must not hit the cap"),
                AbortDrain::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        assert!(saw_eof, "the leftover bytes plus FIN must drain to EOF");
        assert_eq!(
            rest, 64,
            "exactly 64 leftover bytes must remain unread after the 1 MiB cap"
        );
        writer.join().expect("cap-test writer thread joined");

        // R17-3 sub-scratch boundary check on a FRESH loopback pair: feed
        // 17 bytes of 0x11 followed by 64 bytes of 0x22 and FIN. Start the
        // counter 17 below the cap so cap_left == 17 < scratch.len() (3000);
        // the helper's clamped read must consume exactly the 17 prefix bytes
        // and latch Capped at exactly MAX, leaving all 64 trailing bytes
        // intact in the receive queue up to the FIN.
        let boundary_listener =
            TcpListener::bind("127.0.0.1:0").expect("bind boundary cap listener");
        let boundary_addr = boundary_listener.local_addr().expect("boundary local addr");
        let mut boundary_peer =
            std::net::TcpStream::connect(boundary_addr).expect("connect boundary peer");
        let (mut boundary_client, _boundary_accepted) = boundary_listener
            .accept()
            .expect("accept boundary cap client");
        boundary_client
            .set_nonblocking(true)
            .expect("boundary cap client nonblocking");
        boundary_peer
            .write_all(&[0x11_u8; 17])
            .expect("boundary feed the 17-byte cap-left prefix");
        boundary_peer
            .write_all(&[0x22_u8; 64])
            .expect("boundary feed the 64-byte intact tail");
        boundary_peer
            .shutdown(Shutdown::Write)
            .expect("boundary peer sends FIN after the 81 bytes");

        let mut near_cap = MAX_ABORT_DRAIN_BYTES - 17;
        let mut boundary_capped = false;
        let boundary_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < boundary_deadline {
            match drain_aborted_client(&mut boundary_client, &mut scratch, &mut near_cap) {
                AbortDrain::Capped => {
                    boundary_capped = true;
                    break;
                }
                AbortDrain::Eof => {
                    panic!("boundary drain reached EOF before the cap (near_cap={near_cap})")
                }
                AbortDrain::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        assert!(
            boundary_capped,
            "the sub-scratch clamped read must reach Capped within the deadline"
        );
        assert_eq!(
            near_cap, MAX_ABORT_DRAIN_BYTES,
            "the clamped read must land the counter at exactly MAX after reading 17"
        );

        // Return the client to blocking with a short timeout and read the
        // untouched tail through the FIN: exactly the 64 0x22 bytes.
        boundary_client
            .set_nonblocking(false)
            .expect("boundary client back to blocking for tail read");
        boundary_client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("boundary tail read timeout");
        let mut actual_tail = Vec::new();
        boundary_client
            .read_to_end(&mut actual_tail)
            .expect("read the intact 64-byte tail to the peer FIN");
        assert_eq!(
            actual_tail,
            vec![0x22_u8; 64],
            "the 64 trailing bytes must survive the exact cap-left clamp"
        );
    }

    fn read_tcp_ws_frame(stream: &mut std::net::TcpStream) -> (u8, Vec<u8>) {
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

    fn write_mock_admin_json(sock: &mut std::net::TcpStream, body: &[u8]) {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        sock.write_all(reply.as_bytes()).unwrap();
        sock.write_all(body).unwrap();
    }

    fn handle_mock_admin_attach_step(sock: &mut std::net::TcpStream, target: &str) {
        use spawn_node_proto::terminal_bridge::{
            ADMIN_RELAY_SUBPROTOCOL, WIRE_CLOSE, WIRE_CREDIT, WIRE_DATA, WIRE_RESIZE,
        };
        use std::net::Shutdown;

        assert_eq!(
            target,
            "/internal/v1/terminals/orb/t1/attach?scope=spawn_managed_only&cols=80&rows=24&mode=observe"
        );
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {ADMIN_RELAY_SUBPROTOCOL}\r\nX-Herdr-Resize-Notifications: 1\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).unwrap();
        let write_wire = |s: &mut std::net::TcpStream, wt: u8, p: &[u8]| {
            let mut pkt = Vec::with_capacity(9 + p.len());
            pkt.extend_from_slice(&1u32.to_le_bytes());
            pkt.push(wt);
            pkt.extend_from_slice(&(u32::try_from(p.len()).unwrap()).to_le_bytes());
            pkt.extend_from_slice(p);
            s.write_all(&pkt).unwrap();
        };
        write_wire(sock, WIRE_RESIZE, &[80, 0, 24, 0]);
        write_wire(sock, WIRE_DATA, b"hello remote");
        let mut hdr = [0u8; 9];
        sock.read_exact(&mut hdr).unwrap();
        assert_eq!(u32::from_le_bytes(hdr[0..4].try_into().unwrap()), 1);
        if hdr[4] == WIRE_CREDIT {
            let mut credit = [0u8; 4];
            sock.read_exact(&mut credit).unwrap();
            assert_eq!(u32::from_le_bytes(credit), 12);
            write_wire(sock, WIRE_CLOSE, b"done");
        }
        let _ = sock.shutdown(Shutdown::Write);
    }

    fn handle_mock_admin_http_step(
        idx: usize,
        target: &str,
        body: &[u8],
        sock: &mut std::net::TcpStream,
    ) {
        use std::collections::BTreeMap;

        use spawn_core::port::AgentStatus;
        use spawn_core::tui::TerminalOrigin;
        use spawn_node_proto::terminal_bridge::{
            AdminRpcBody, BridgeRpcCommand, BridgeRpcResult, NodeTerminalSummary, RemoteRawSnapshot,
        };

        match idx {
            0 => {
                assert_eq!(target, "/internal/v1/terminals?scope=all");
                let mut labels = BTreeMap::new();
                labels.insert("spawn_owner".to_string(), "supervisor".to_string());
                labels.insert("spawn_terminal".to_string(), "t1".to_string());
                let summary = NodeTerminalSummary {
                    local: "t1".to_string(),
                    name: Some("t1".to_string()),
                    origin: TerminalOrigin::SpawnManaged {
                        owner_session: "supervisor".to_string(),
                        terminal_name: "t1".to_string(),
                        workspace: None,
                    },
                    state: TerminalLiveState::Live { pid: Some(55) },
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
                    turn: 3,
                    keep: true,
                }
                .to_discovered("orb");
                let json_bytes = serde_json::to_vec(&json!({ "terminals": [summary] })).unwrap();
                write_mock_admin_json(sock, &json_bytes);
            }
            1..=3 => {
                assert_eq!(target, "/internal/v1/terminals/orb/t1/snapshot?scope=all");
                let raw_snap = RemoteRawSnapshot {
                    local: "t1".to_string(),
                    origin: TerminalOrigin::SpawnManaged {
                        owner_session: "supervisor".to_string(),
                        terminal_name: "t1".to_string(),
                        workspace: None,
                    },
                    state: TerminalLiveState::Live { pid: Some(55) },
                    cols: 80,
                    rows: 24,
                    title: Some("Claude".to_string()),
                    raw_vt: Some("Allow?\r\n\x1b[7m1. Yes\x1b[0m\x1b[?9001l".to_string()),
                    raw_text: None,
                    how: None,
                    complete: true,
                    why: None,
                    osc_status: None,
                    agent: Some("claude".to_string()),
                    agent_status: AgentStatus::Blocked,
                    turn: 3,
                };
                write_mock_admin_json(sock, &serde_json::to_vec(&raw_snap).unwrap());
            }
            4 => {
                assert_eq!(target, "/internal/v1/terminals/orb/t1/rpc");
                let req: AdminRpcBody = serde_json::from_slice(body).unwrap();
                assert!(matches!(req.command, BridgeRpcCommand::Keys { .. }));
                let res = serde_json::to_vec(&BridgeRpcResult::Keys {
                    status: Some("idle".to_string()),
                    turn: 4,
                })
                .unwrap();
                write_mock_admin_json(sock, &res);
            }
            5 => handle_mock_admin_attach_step(sock, target),
            _ => unreachable!(),
        }
    }

    fn spawn_mock_bridge_admin(
        listener: std::net::TcpListener,
        token: &'static str,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for idx in 0..6 {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 2048];
                let sep = loop {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&tmp[..n]);
                };
                let head = std::str::from_utf8(&raw[..sep]).unwrap();
                assert!(head.contains(&format!("Authorization: Bearer {token}")));
                let target = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap();
                let cl = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let mut body = raw[sep + 4..].to_vec();
                while body.len() < cl {
                    let n = sock.read(&mut tmp).unwrap();
                    assert!(n > 0);
                    body.extend_from_slice(&tmp[..n]);
                }
                handle_mock_admin_http_step(idx, target, &body, &mut sock);
            }
        })
    }

    #[test]
    fn gateway_bridge_client_list_snapshot_action_and_attach_relay_over_tcp() {
        use std::net::{TcpListener, TcpStream};

        use spawn_core::tui::KeyChordSequence;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "bridge-client-test-token-0123456789";
        let server = spawn_mock_bridge_admin(listener, token);

        let client = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config::SecretString::new(token),
        })
        .unwrap();

        let listed = client.list_terminals(false, DiscoveryScope::All).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].address, "orb/t1");

        let snap = client.snapshot("orb", "t1", DiscoveryScope::All).unwrap();
        assert!(snap.selection_observable());
        let good_guard = snap.guard();

        let wrong_guard = if good_guard == spawn_core::tui::ScreenGuard::from_raw(0) {
            spawn_core::tui::ScreenGuard::from_raw(1)
        } else {
            spawn_core::tui::ScreenGuard::from_raw(0)
        };
        let keys = KeyChordSequence::from_legacy_keys(&["Enter"]).unwrap();
        let mismatch = client
            .execute(
                "orb",
                "t1",
                &TuiAction::SendKeys {
                    keys: keys.clone(),
                    expected_guard: Some(wrong_guard),
                },
            )
            .unwrap_err();
        assert_eq!(mismatch.0, 409);

        let outcome = client
            .execute(
                "orb",
                "t1",
                &TuiAction::SendKeys {
                    keys,
                    expected_guard: Some(good_guard),
                },
            )
            .unwrap();
        assert!(matches!(
            outcome,
            TuiActionOutcome::KeysSent { turn: 4, .. }
        ));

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
        let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ws_client_thread = std::thread::spawn(move || {
            let mut browser = TcpStream::connect(ws_addr).unwrap();
            browser
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mask = [0x12u8, 0x34, 0x56, 0x78];
            let (_, ready) = read_tcp_ws_frame(&mut browser);
            assert!(std::str::from_utf8(&ready).unwrap().contains("\"orb/t1\""));
            let (op, vt) = read_tcp_ws_frame(&mut browser);
            assert_eq!(op, OP_BINARY);
            assert_eq!(&vt, b"hello remote");
            browser
                .write_all(&masked_frame(
                    OP_TEXT,
                    true,
                    br#"{"type":"ack","bytes":12}"#,
                    mask,
                ))
                .unwrap();
            let (close_op, _) = read_tcp_ws_frame(&mut browser);
            assert_eq!(close_op, OP_CLOSE);
            browser
                .write_all(&masked_frame(OP_CLOSE, true, &1000u16.to_be_bytes(), mask))
                .unwrap();
        });
        let (server_ws, _) = ws_listener.accept().unwrap();
        server_ws.set_nonblocking(true).unwrap();
        run_session(
            server_ws,
            &mut upstream,
            Vec::new(),
            "orb/t1",
            StreamDeadline::Unbounded,
        );
        drop(upstream);
        ws_client_thread.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn gateway_bridge_client_snapshot_rejects_external_under_spawn_managed_only() {
        use std::io::Read as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "bridge-client-scope-token-0123456789";

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut raw = [0u8; 4096];
                let _ = sock.read(&mut raw);
                let snap = spawn_node_proto::terminal_bridge::RemoteRawSnapshot {
                    local: "ext1".to_string(),
                    origin: spawn_core::tui::TerminalOrigin::External {},
                    state: spawn_core::tui::TerminalLiveState::Live { pid: Some(77) },
                    cols: 80,
                    rows: 24,
                    title: None,
                    raw_vt: Some("external-secret\x1b[?9001l".to_string()),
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
            }
        });

        let client = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config::SecretString::new(token),
        })
        .unwrap();

        let (status, _) = client
            .snapshot("orb", "ext1", DiscoveryScope::SpawnManagedOnly)
            .unwrap_err();
        assert_eq!(status, 403);

        let full = client.snapshot("orb", "ext1", DiscoveryScope::All).unwrap();
        assert_eq!(full.address(), "orb/ext1");

        server.join().unwrap();
    }

    #[test]
    fn pane_matches_remote_terminals_by_job_id_exec_and_workspace_and_formats_observed() {
        let make = |addr: &str, owner: &str, tname: &str, ws: Option<&str>, job: Option<&str>| {
            let mut labels = std::collections::BTreeMap::new();
            if let Some(j) = job {
                labels.insert(SPAWN_JOB_ID_LABEL.to_string(), j.to_string());
            }
            DiscoveredTerminal {
                address: addr.to_string(),
                machine: Some("n252".to_string()),
                name: Some(tname.to_string()),
                origin: TerminalOrigin::SpawnManaged {
                    owner_session: owner.to_string(),
                    terminal_name: tname.to_string(),
                    workspace: ws.map(str::to_string),
                },
                state: TerminalLiveState::Live { pid: Some(100) },
                cwd: "/ws".to_string(),
                title: String::new(),
                argv: vec!["agy".to_string()],
                labels,
                cols: 80,
                rows: 24,
                agent: Some("agy".to_string()),
                agent_status: spawn_core::port::AgentStatus::Working,
                turn: 0,
                keep: false,
                session: None,
                telemetry: None,
            }
        };
        let n252 = make("n252/t60", "spawn", "t60", None, Some("agent-job1"));
        let orb = make(
            "orb/t2",
            "spawn",
            "spawn-exec_20",
            Some("agent_sup:/ws/agent_sup"),
            None,
        );
        let terminals = vec![orb.clone(), n252.clone()];

        assert_eq!(
            match_remote_pane_terminal(
                &terminals,
                "session_resident_langlogic",
                "exec_agent-job1",
                "spawn-exec_agent-job1",
                Some("agent_resident_langlogic"),
            )
            .map(|t| t.address.as_str()),
            Some("n252/t60")
        );
        assert_eq!(
            match_remote_pane_terminal(
                &terminals,
                "session_sup",
                "exec_20",
                "spawn-exec_20",
                Some("agent_sup"),
            )
            .map(|t| t.address.as_str()),
            Some("orb/t2")
        );
        assert_eq!(
            match_remote_pane_terminal(
                &terminals,
                "session_sup",
                "exec_99",
                "spawn-exec_99",
                Some("agent_sup"),
            )
            .map(|t| t.address.as_str()),
            Some("orb/t2")
        );

        let lines = format_observed_pane_lines(&[spawn_postgres::ObservedEventRow {
            id: 1,
            recorded_at_ms: 3_661_000,
            execution_id: Some("exec_agent-job1".to_string()),
            source_event_id: Some("k-1".to_string()),
            kind: json!({
                "name": "agent.observed",
                "detail": {
                    "event_kind": "tool_started",
                    "summary": "Bash: cargo test",
                    "observed_at_ms": 3_661_000
                }
            }),
        }]);
        assert_eq!(lines, vec!["[01:01:01] Bash: cargo test"]);

        let observed_pane = pane_json_payload(true, Some("n252/t60"), &lines, true);
        assert_eq!(observed_pane["source"], "observed");
        assert_eq!(observed_pane["live"], true);
        assert_eq!(observed_pane["text"], "[01:01:01] Bash: cargo test");

        let pty_pane = pane_json_payload(true, Some("orb/t31"), &["$ ls".to_string()], false);
        assert_eq!(pty_pane["source"], "pty");
        assert_eq!(pty_pane["live"], true);
    }

    #[test]
    fn agent_events_fuses_persisted_observed_rows_and_upgrades_fidelity() {
        use std::io::Read as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let body = serde_json::to_vec(&json!({
                "local": "t60",
                "origin": {"kind": "spawn_managed", "owner_session": "spawn", "terminal_name": "t60", "workspace": null},
                "state": {"state": "live", "pid": 77},
                "cols": 80, "rows": 24, "raw_text": "", "how": "visible",
                "complete": true, "agent": "agy", "agent_status": "working", "turn": 1
            }))
            .unwrap();
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let _ = sock.read(&mut [0u8; 4096]);
                write_mock_admin_json(&mut sock, &body);
            }
        });
        let client = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config::SecretString::new("bridge-client-events-token-0123456789"),
        })
        .unwrap();
        let obs = |id: i64, ts: i64, key: &str, ek: &str, sum: &str, meta: Value| {
            spawn_postgres::ObservedEventRow {
                id,
                recorded_at_ms: ts,
                execution_id: Some("exec_agent-job1".to_string()),
                source_event_id: Some(key.to_string()),
                kind: json!({"name": "agent.observed", "detail": {
                    "terminal_address": "n252/t60", "engine": "agy",
                    "fidelity": "session_enriched", "origins": ["native_session"],
                    "event_kind": ek, "summary": sum, "observed_at_ms": ts, "metadata": meta
                }}),
            }
        };
        let persisted = vec![
            obs(
                10,
                1_764_400_000_000,
                "n252:t60:k-1",
                "tool_started",
                "Bash: cargo test",
                json!({"tool_name": "Bash", "tool_call_id": "t1"}),
            ),
            obs(
                11,
                1_764_400_005_000,
                "n252:t60:k-2",
                "tool_completed",
                "Bash: ok",
                json!({"tool_name": "Bash", "tool_call_id": "t1", "ok": true}),
            ),
        ];

        let (_, report) = client
            .events_with_observed(
                "n252",
                "t60",
                DiscoveryScope::SpawnManagedOnly,
                50,
                None,
                &persisted,
            )
            .unwrap();
        assert_eq!(report.fidelity, EventFidelity::SessionEnriched);
        assert!(matches!(
            report.summary.discovery_status,
            SessionDiscoveryStatus::Attached { .. }
        ));
        assert_eq!(report.summary.tool_call_count, 1);
        assert!(
            report
                .summary
                .sources_observed
                .contains(&spawn_core::agent_events::ObservabilitySource::NativeSession)
        );
        assert_eq!(report.latest_key.as_deref(), Some("n252:t60:k-2"));

        let (_, after) = client
            .events_with_observed(
                "n252",
                "t60",
                DiscoveryScope::SpawnManagedOnly,
                50,
                Some("n252:t60:k-1"),
                &persisted,
            )
            .unwrap();
        assert!(!after.cursor_reset);
        assert_eq!(after.events.len(), 1);
        assert_eq!(after.events[0].canonical_key, "n252:t60:k-2");
        server.join().unwrap();
    }
}
