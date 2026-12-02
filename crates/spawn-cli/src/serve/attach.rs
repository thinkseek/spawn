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

use std::collections::HashMap;
use std::io::{self, Read as _, Write as _};
use std::net::IpAddr;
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
use tiny_http::{Header, Method, Request, Response};

use spawn_host::herdr_global::{
    DiscoveryScope, HerdrAttachFrame, HerdrAttachStream, HerdrGlobalClient, SocketScope,
};

use super::auth_token::{Clocks, StreamDeadline, StreamWindow, stream_window};
use super::device_auth::{self, DeviceLookup};
use super::transport::{UpgradeOutcome, UpgradeRefused};
use super::{Shared, json_response, not_allowed, refuse};

/// The only WebSocket subprotocol this server selects. The ticket rides as a
/// second, unselected protocol entry.
pub(super) const WS_SUBPROTOCOL: &str = "spawn-terminal.v1";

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

/// Maximum size of one inbound WebSocket frame payload.
const MAX_INBOUND_FRAME: usize = 64 * 1024;

/// Maximum reassembled inbound WebSocket message (only tiny acks are accepted).
const MAX_INBOUND_MESSAGE: usize = 64 * 1024;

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

/// Hard cap on the inbound decoder buffer. Reads are paused at the cap and a
/// push that would exceed it is a 1009 close: a peer that trickles an
/// unbounded frame must not grow the session memory without bound.
const MAX_CLIENT_BUF: usize = 128 * 1024;

/// Hard cap on queued outbound WebSocket bytes for one session, enforced on
/// EVERY enqueue (data chunks, pong, close). An enqueue past it cleanly closes
/// the session (1009) instead of stalling forever behind a dead client.
const MAX_OUTBOUND_BYTES: usize = 4 * 1024 * 1024;

/// No valid ack while credit is outstanding, or zero flush write progress
/// while outbound bytes are queued, for this long → 1011 policy close.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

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

fn draining() -> bool {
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

/// The only attach mode in PR 2A: passive observation. Recorded in tickets so
/// a later mode cannot be silently accepted by an old ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachMode {
    Observe,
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
            let token = token.trim();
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
    if upgrades.len() != 1 || !upgrades[0].trim().eq_ignore_ascii_case("websocket") {
        return Err((400, "Upgrade: websocket is required"));
    }
    let connection_ok = header_values(request, "Connection")
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|token| token.eq_ignore_ascii_case("upgrade"));
    if !connection_ok {
        return Err((400, "Connection must contain upgrade"));
    }
    let versions = header_values(request, "Sec-WebSocket-Version");
    if versions.len() != 1 || versions[0].trim() != "13" {
        return Err((400, "Sec-WebSocket-Version: 13 is required"));
    }
    let keys = header_values(request, "Sec-WebSocket-Key");
    if keys.len() != 1 {
        return Err((400, "Sec-WebSocket-Key is required"));
    }
    let key = keys[0].trim();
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

/// Best-effort discard of a ticket POST body (the route defines no body),
/// bounded so a sender that keeps writing cannot pin the handler thread.
fn drain_request_body(request: &mut Request) {
    let mut body = Vec::new();
    let limit = u64::try_from(TICKET_BODY_LIMIT).unwrap_or(u64::MAX) + 1;
    let _ = io::Read::take(request.as_reader(), limit).read_to_end(&mut body);
}

/// Resolve the owning herdr client, apply the visibility gate, and open the
/// passive attach stream. All herdr errors map through the agent status table.
fn open_attach(
    shared: &Shared,
    address: &str,
    visibility: DiscoveryScope,
) -> Result<HerdrAttachStream, (u16, String)> {
    let scope = SocketScope::resolve(shared.agent_socket.as_deref(), &shared.herdr_discovery)
        .map_err(super::agent_queue::agent_error_tuple)?;
    let client = HerdrGlobalClient::client_for_address(&scope, address)
        .map_err(super::agent_queue::agent_error_tuple)?;
    client
        .check_observe_allowed(address, visibility)
        .map_err(super::agent_queue::agent_error_tuple)?;
    HerdrAttachStream::open(client.socket(), address, DEFAULT_COLS, DEFAULT_ROWS)
        .map_err(super::agent_queue::agent_error_tuple)
}

/// Entry point wired from [`super::handle_api_request`].
pub(super) fn handle_route(
    request: Request,
    path: &str,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    let Some((route, raw_addr)) = parse_attach_path(path) else {
        return respond_json_error(request, 404, "unknown attach route");
    };
    match route {
        AttachRoute::Ticket => handle_ticket(request, query, raw_addr, shared),
        AttachRoute::Stream => handle_stream(request, query, raw_addr, shared),
    }
}

/// `POST /api/agents/<addr>/attach-ticket`: authenticate, authorize, check the
/// terminal is observable, and mint a single-use ticket. Admission order is
/// strict: method, strict Origin, Authoritative access — only then is the
/// request body inspected (declared length → 413, bounded drain).
fn handle_ticket(
    mut request: Request,
    query: &str,
    raw_addr: &str,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let Some(origin) = strict_origin_key(&request) else {
        return respond_json_error(
            request,
            403,
            "forbidden: a strict same-origin Origin is required",
        );
    };
    let principal = match super::access(&request, query, shared, DeviceLookup::Authoritative) {
        Ok(principal) => principal,
        Err(reason) => return refuse(request, reason),
    };
    // No body is defined for this route. Reject an oversized declared body
    // before reading; otherwise drain at most TICKET_BODY_LIMIT+1 bytes so a
    // sender that keeps writing cannot pin the worker.
    if let Some(length) = request.body_length()
        && length > TICKET_BODY_LIMIT
    {
        return respond_json_error(request, 413, "ticket request body is too large");
    }
    drain_request_body(&mut request);
    let Some(address) = super::decode_agent_address(raw_addr) else {
        return respond_json_error(request, 400, "invalid terminal address");
    };
    let visibility = super::agent_visibility(&principal);
    let address_text = address.as_str().to_owned();
    if let Err((status, message)) = open_attach(shared, &address_text, visibility) {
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
                mode: AttachMode::Observe,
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
        "mode": "observe",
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
#[allow(clippy::too_many_lines)]
fn handle_stream(
    request: Request,
    query: &str,
    raw_addr: &str,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Get {
        return request
            .respond(not_allowed("GET"))
            .map_err(|error| error.to_string());
    }
    let key = match validate_upgrade(&request) {
        Ok(key) => key,
        Err((status, message)) => return respond_json_error(request, status, message),
    };
    let Some(origin) = strict_origin_key(&request) else {
        return respond_json_error(
            request,
            403,
            "forbidden: a strict same-origin Origin is required",
        );
    };
    let entries = match strict_protocol_entries(&request) {
        Ok(entries) => entries,
        Err((status, message)) => return respond_json_error(request, status, message),
    };
    let main_offers = entries
        .iter()
        .filter(|entry| entry.as_str() == WS_SUBPROTOCOL)
        .count();
    if main_offers > 1 {
        return respond_json_error(
            request,
            400,
            "at most one spawn-terminal.v1 protocol offer is allowed",
        );
    }
    let selects_main = main_offers == 1;
    let ticket_tokens = entries
        .iter()
        .filter_map(|entry| entry.strip_prefix(TICKET_PROTOCOL_PREFIX))
        .collect::<Vec<_>>();
    if ticket_tokens.len() > 1 {
        return respond_json_error(request, 400, "at most one attach ticket protocol entry");
    }

    // Resolve (address, visibility, deadline) from either the ticket or the
    // direct credential. For a ticket the stored capability is PEEKED (not
    // consumed) and every binding is checked first; redemption happens only
    // after capacity is reserved, so a race loser gets a clean 401 and a
    // capacity refusal never burns a ticket.
    let (address_text, visibility, deadline, ticket_token) = if let Some(token) =
        ticket_tokens.first().copied()
    {
        if !valid_ticket_token(token) {
            return respond_json_error(request, 401, "attach ticket is malformed");
        }
        if !selects_main {
            return respond_json_error(
                request,
                400,
                &format!("Sec-WebSocket-Protocol must offer {WS_SUBPROTOCOL}"),
            );
        }
        let now = Instant::now();
        let ticket = TICKETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .peek(token, now);
        let Some(ticket) = ticket else {
            return respond_json_error(request, 401, "attach ticket is invalid or expired");
        };
        if ticket.origin != origin {
            return respond_json_error(request, 403, "attach ticket was minted for another Origin");
        }
        if ticket.mode != AttachMode::Observe {
            return respond_json_error(request, 400, "unsupported attach mode");
        }
        let Some(ticket_address) = super::decode_agent_address(&ticket.address) else {
            return respond_json_error(request, 400, "ticket names an invalid terminal address");
        };
        if ticket_address.as_str() != ticket.address {
            return respond_json_error(request, 400, "ticket terminal address is not canonical");
        }
        // The URL address segment must name the exact canonical terminal
        // the ticket was minted for (P2-1): a ticket for t1 must not
        // authorize /api/agents/t2/attach.
        let Some(path_address) = super::decode_agent_address(raw_addr) else {
            return respond_json_error(request, 400, "invalid terminal address");
        };
        if path_address.as_str() != ticket.address {
            return respond_json_error(
                request,
                403,
                "attach ticket is bound to a different terminal address",
            );
        }
        if let Some(device_hash) = &ticket.device_hash {
            match device_auth::device_hash_still_active(shared, device_hash) {
                Ok(true) => {}
                Ok(false) => {
                    return respond_json_error(
                        request,
                        401,
                        "the device credential behind this ticket was revoked",
                    );
                }
                Err(()) => {
                    return respond_json_error(request, 503, "device store unavailable; try again");
                }
            }
        }
        (
            ticket.address,
            ticket.visibility,
            ticket.deadline,
            Some(token.to_owned()),
        )
    } else {
        let principal = match super::access(&request, query, shared, DeviceLookup::Authoritative) {
            Ok(principal) => principal,
            Err(reason) => return refuse(request, reason),
        };
        let Some(address) = super::decode_agent_address(raw_addr) else {
            return respond_json_error(request, 400, "invalid terminal address");
        };
        let visibility = super::agent_visibility(&principal);
        let deadline = principal.stream_deadline(Instant::now());
        (address.as_str().to_owned(), visibility, deadline, None)
    };

    // Open the passive herdr stream on the worker so every failure is still
    // an ordinary JSON error before any session thread or capacity is taken.
    let herdr = match open_attach(shared, &address_text, visibility) {
        Ok(stream) => stream,
        Err((status, message)) => return respond_json_error(request, status, &message),
    };

    // The PeerTable maps the tiny_http bridge address to the real client and
    // its acknowledged relay handoff.
    let Some(transport_client) = shared.peers.client(&request) else {
        return respond_json_error(request, 403, "attach connection is no longer registered");
    };

    // Capacity is reserved on the serve-request worker (503 JSON here); the
    // guard moves into the session thread and is released when the session
    // ends, which `wait_drained` can wait on during shutdown.
    let slot = match take_slot(Some(transport_client.peer.ip())) {
        Ok(slot) => slot,
        Err(AttachBusy::Peer) => {
            return respond_json_error(
                request,
                503,
                "busy: too many observe sessions from this address",
            );
        }
        Err(AttachBusy::All) => {
            return respond_json_error(request, 503, "busy: too many observe sessions at once");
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
        return respond_json_error(request, 401, "attach ticket is invalid or already used");
    }

    // Move the Request into the spawned session thread via a recoverable
    // slot: if thread spawn fails we answer 503 on this worker instead of
    // leaking the request.
    let request_slot = Arc::new(Mutex::new(Some(request)));
    let session_request = Arc::clone(&request_slot);
    let spawned = std::thread::Builder::new()
        .name("serve-attach".to_owned())
        .spawn(move || {
            let request = session_request
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .expect("handle_stream placed the Request before spawning");
            run_attach_thread(
                request,
                &transport_client,
                herdr,
                slot,
                &key,
                selects_main,
                &address_text,
                deadline,
            );
        });
    if let Err(error) = spawned {
        eprintln!("serve: no thread for an attach session: {error}");
        if let Some(request) = request_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = respond_json_error(request, 503, "could not start the observe session");
        }
    }
    Ok(())
}

/// The spawned `serve-attach` session thread: ordered two-phase upgrade
/// handoff through the relay, bounded pipeline-prefix drain, then the RFC
/// 6455 session loop.
#[allow(clippy::too_many_arguments)]
fn run_attach_thread(
    request: Request,
    transport_client: &super::transport::Client,
    mut herdr: HerdrAttachStream,
    _slot: AttachSlot,
    key: &str,
    selects_main: bool,
    address: &str,
    deadline: StreamDeadline,
) {
    let _session = SessionGuard::enter();
    // Bind the principal deadline to the relay connection so the ordered 101
    // pump honours it too; run_session re-checks with fresh clocks before
    // every client flush after the lease.
    transport_client.abort.bound(deadline);

    let accept = websocket_accept(key);
    let done_rx = match transport_client.abort.begin_upgrade(&accept) {
        Ok(rx) => rx,
        Err(UpgradeRefused::Draining) => {
            let _ = respond_json_error(
                request,
                503,
                "server is draining; reconnect to resume observe",
            );
            return;
        }
        Err(UpgradeRefused::Severed | UpgradeRefused::Missing) => {
            let _ = respond_json_error(request, 502, "transport could not hand over the client");
            return;
        }
    };

    // The 101 goes through tiny_http (not a hand-written socket write): its
    // ordered writer places it behind any earlier pipelined response and
    // raw_print emits the exact upgrade headers and flushes. `upgrade`
    // extracts the request reader/writer, so the Request Drop no longer
    // synthesizes a 500.
    let accept_header = Header::from_bytes("Sec-WebSocket-Accept", accept.as_bytes())
        .expect("the accept value is valid ASCII header bytes");
    let mut response = Response::empty(101).with_header(accept_header);
    if selects_main {
        let protocol_header = Header::from_bytes("Sec-WebSocket-Protocol", WS_SUBPROTOCOL)
            .expect("the static subprotocol is valid header bytes");
        response = response.with_header(protocol_header);
    }
    let mut upgraded = request.upgrade("websocket", response);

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
    // (EOF). Cap at MAX_PIPELINED_UPGRADE+1; more is a desync/abuse.
    let mut prefix = Vec::new();
    let drain_result =
        io::Read::take(&mut upgraded, MAX_PIPELINED_UPGRADE + 1).read_to_end(&mut prefix);
    drop(upgraded);
    let max_pipeline = usize::try_from(MAX_PIPELINED_UPGRADE).expect("the pipeline cap is 128 KiB");
    let too_large = prefix.len() > max_pipeline;
    match drain_result {
        Ok(_) if !too_large => {}
        Ok(_) => {
            reset_with_linger_zero(lease.client);
            return;
        }
        Err(error) => {
            eprintln!("serve-attach: pipelined prefix drain: {error}");
            if too_large {
                reset_with_linger_zero(lease.client);
                return;
            }
        }
    }
    // Byte order: tiny_http BufReader ++ bridge kernel (drained above), then
    // the relay's frozen client→bridge tail, then live reads of the leased
    // socket inside run_session.
    prefix.extend_from_slice(&lease.trailing);

    run_session(lease.client, &mut herdr, prefix, address, deadline);
    // Run the boundary-safe HerdrAttachStream Drop (finish any partially
    // written frame, then queue the ordered CLOSE) while the SessionGuard is
    // still live: the registry count must only reach zero after this teardown
    // so the serve shutdown wait actually gates it.
    drop(herdr);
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
fn valid_close_code(code: u16) -> bool {
    matches!(
        code,
        1000 | 1001 | 1002 | 1003 | 1007 | 1008 | 1009 | 1010 | 1011
    ) || (3000..=4999).contains(&code)
}

/// Streaming RFC 6455 decoder for masked client frames.
struct WsDecoder {
    buf: Vec<u8>,
    message: Vec<u8>,
    message_opcode: Option<u8>,
}

impl WsDecoder {
    fn new(initial: Vec<u8>) -> Self {
        Self {
            buf: initial,
            message: Vec::new(),
            message_opcode: None,
        }
    }

    /// Bytes currently held for frame parsing (the read loop pauses at the
    /// cap until events are parsed and consumed).
    fn buffer_len(&self) -> usize {
        self.buf.len()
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

/// Outbound WebSocket byte queue with partial-write tracking, per-frame
/// boundary records and a hard byte cap.
#[derive(Default)]
struct WsOut {
    bytes: Vec<u8>,
    sent: usize,
    /// Absolute end offset in [`WsOut::bytes`] of each enqueued frame.
    frame_ends: Vec<usize>,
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

    fn push_close(&mut self, code: u16, reason: &[u8]) -> bool {
        let mut payload = Vec::with_capacity(2 + reason.len().min(123));
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(&close_reason_bytes(reason));
        self.push_frame(OP_CLOSE, true, &payload)
    }

    fn push_pong(&mut self, payload: &[u8]) -> bool {
        self.push_frame(OP_PONG, true, payload)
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

    /// Write as much queued data as the non-blocking socket accepts. A
    /// `WouldBlock` leaves the remainder queued for the next poll. Returns
    /// the number of bytes written by this call (stall-progress tracking).
    fn flush(&mut self, client: &mut std::net::TcpStream) -> io::Result<usize> {
        let mut written_total = 0;
        while self.sent < self.bytes.len() {
            match client.write(&self.bytes[self.sent..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "websocket client write returned 0",
                    ));
                }
                Ok(written) => {
                    self.sent += written;
                    written_total += written;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(written_total);
                }
                Err(error) => return Err(error),
            }
        }
        self.bytes.clear();
        self.sent = 0;
        self.frame_ends.clear();
        Ok(written_total)
    }

    /// Truncate the queue to the end of the frame currently in flight: the
    /// first recorded boundary strictly after the write cursor. That frame's
    /// bytes are kept (so a partially-written frame is finished by the next
    /// flush), every later whole frame is dropped, and the cursor resets.
    /// Called when the server starts draining so the subsequent Close 1012 is
    /// appended at a clean frame boundary (P1-5).
    fn truncate_to_current_frame(&mut self) {
        if self.sent >= self.bytes.len() {
            self.bytes.clear();
            self.sent = 0;
            self.frame_ends.clear();
            return;
        }
        let Some(end) = self
            .frame_ends
            .iter()
            .copied()
            .find(|&frame_end| frame_end > self.sent)
        else {
            // No boundary beyond the cursor: leave the unsent tail intact.
            return;
        };
        let kept = self.bytes[self.sent..end].to_vec();
        self.bytes = kept;
        self.sent = 0;
        self.frame_ends = vec![self.bytes.len()];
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

/// Parse the only accepted browser message: exactly `{"type":"ack","bytes":n}`
/// with a non-negative integer `n`. Range validation against pending credit is
/// the caller's.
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
    since: Instant,
    /// Whether we still expect the client's close echo before exiting.
    wait_echo: bool,
}

/// Queue a close frame once. `close_sent`/`closing` are the session's state.
fn begin_close(
    out: &mut WsOut,
    close_sent: &mut bool,
    closing: &mut Option<CloseDown>,
    code: u16,
    reason: &[u8],
    now: Instant,
) {
    if *close_sent {
        return;
    }
    *close_sent = true;
    // A terminal close is tiny; if the hard cap rejects it (queue already at
    // the cap behind a stalled client) the close-grace/flush path still
    // tears the session down.
    let _ = out.push_close(code, reason);
    *closing = Some(CloseDown {
        since: now,
        wait_echo: true,
    });
}

/// Whether the principal's stream deadline has passed, evaluated against a
/// FRESH clock reading (never a frozen `Instant` captured at session start).
fn deadline_expired(deadline: StreamDeadline) -> bool {
    stream_window(deadline, Clocks::now()) == StreamWindow::Expired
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

/// Run one observe session until the client or herdr side ends it.
#[allow(clippy::too_many_lines)]
fn run_session(
    mut client: std::net::TcpStream,
    herdr: &mut HerdrAttachStream,
    trailing: Vec<u8>,
    address: &str,
    deadline: StreamDeadline,
) {
    let mut decoder = WsDecoder::new(trailing);
    let mut out = WsOut::default();
    let mut read_chunk = [0_u8; CLIENT_READ_CHUNK];
    // Bytes forwarded to the browser but not yet acknowledged.
    let mut pending_ack: u64 = 0;
    let mut ready_sent = false;
    let mut closing: Option<CloseDown> = None;
    let mut close_sent = false;
    let mut client_echoed_close = false;
    let mut drain_started = false;
    let mut client_eof = false;
    // Stall watchdogs (P1-3): anchors for the two 30 s no-progress windows.
    let mut ack_stall_since: Option<Instant> = None;
    let mut write_stall_since: Option<Instant> = None;
    let mut protocol_failure: Option<WsProtocolError> = None;

    loop {
        let now = Instant::now();

        // SIGTERM latch: detach herdr and ask the browser to reconnect.
        if !drain_started && draining() {
            drain_started = true;
            herdr.queue_close();
            // Boundary truncation BEFORE queueing 1012: finish the frame in
            // flight, drop later queued frames, so the close sits at a clean
            // frame boundary (P1-5).
            out.truncate_to_current_frame();
            begin_close(
                &mut out,
                &mut close_sent,
                &mut closing,
                CLOSE_DRAIN,
                b"server draining",
                now,
            );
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
                    );
                }
            } else if out.pending_bytes() == 0 {
                write_stall_since = None;
            }
        }

        // Push queued outbound bytes before waiting. The principal deadline
        // is evaluated against a fresh clock immediately before the write.
        if deadline_expired(deadline) {
            reset_with_linger_zero(client);
            return;
        }
        match out.flush(&mut client) {
            Ok(written) => note_write_progress(
                written,
                out.pending_bytes(),
                &mut write_stall_since,
                Instant::now(),
            ),
            Err(error) => {
                eprintln!("serve-attach: websocket write: {error}");
                return;
            }
        }
        if let Err(error) = herdr.flush_outbound() {
            eprintln!("serve-attach: herdr outbound write: {error}");
            return;
        }

        // A close we initiated ends once its frame is flushed and the echo
        // arrived (or the grace expires); a client-initiated close with no
        // wait exits as soon as our echo is flushed.
        if let Some(down) = closing.as_ref() {
            let grace_over = down
                .since
                .checked_add(CLOSE_GRACE)
                .is_some_and(|end| end.saturating_duration_since(now).is_zero());
            if grace_over
                || (out.is_flushed() && (!down.wait_echo || client_echoed_close || grace_over))
            {
                return;
            }
        }

        let client_events = PollFlags::IN
            | if out.pending_bytes() > 0 {
                PollFlags::OUT
            } else {
                PollFlags::empty()
            };
        let herdr_events = PollFlags::IN
            | if herdr.outbound_pending() {
                PollFlags::OUT
            } else {
                PollFlags::empty()
            };

        // Scope the PollFd borrows so the streams can be read mutably after.
        let revents = {
            let mut fds = [
                PollFd::new(&client, client_events),
                PollFd::new(herdr, herdr_events),
            ];
            let timeout = poll_timeout(deadline, closing.as_ref(), now);
            match poll(&mut fds[..], Some(&timeout)) {
                Ok(_) => Ok((fds[0].revents(), fds[1].revents())),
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

        // Service writability immediately after the wait; fresh deadline
        // check immediately before this flush too.
        if deadline_expired(deadline) {
            reset_with_linger_zero(client);
            return;
        }
        match out.flush(&mut client) {
            Ok(written) => note_write_progress(
                written,
                out.pending_bytes(),
                &mut write_stall_since,
                Instant::now(),
            ),
            Err(error) => {
                eprintln!("serve-attach: websocket write after poll: {error}");
                return;
            }
        }
        if let Err(error) = herdr.flush_outbound() {
            eprintln!("serve-attach: herdr outbound write after poll: {error}");
            return;
        }

        // Read every available client byte, pausing at the decoder buffer cap
        // so the event loop can consume complete frames first.
        if client_rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            loop {
                if decoder.buffer_len() >= MAX_CLIENT_BUF {
                    break;
                }
                match client.read(&mut read_chunk) {
                    Ok(0) => {
                        client_eof = true;
                        break;
                    }
                    Ok(read) => {
                        if let Err(error) = decoder.push(&read_chunk[..read]) {
                            protocol_failure = Some(error);
                            break;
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

        // Process all complete inbound WS events.
        loop {
            match decoder.next_event() {
                Ok(Some(event)) => match event {
                    WsEvent::Text(data) => {
                        if close_sent {
                            continue;
                        }
                        match parse_ack(&data) {
                            Some(ack)
                                if ack >= 1 && ack <= pending_ack && u32::try_from(ack).is_ok() =>
                            {
                                pending_ack -= ack;
                                let credit = u32::try_from(ack).expect("guard proved u32");
                                herdr.queue_credit(credit);
                                // A valid ack is progress: restart the ack
                                // stall window, or clear it once fully acked.
                                ack_stall_since = if pending_ack == 0 {
                                    None
                                } else {
                                    Some(Instant::now())
                                };
                            }
                            _ => {
                                herdr.queue_close();
                                begin_close(
                                    &mut out,
                                    &mut close_sent,
                                    &mut closing,
                                    CLOSE_POLICY,
                                    b"only {\"type\":\"ack\",\"bytes\":n} is accepted",
                                    Instant::now(),
                                );
                            }
                        }
                    }
                    WsEvent::Binary(_) => {
                        if !close_sent {
                            herdr.queue_close();
                            begin_close(
                                &mut out,
                                &mut close_sent,
                                &mut closing,
                                CLOSE_POLICY,
                                b"binary frames are not accepted on an observe session",
                                Instant::now(),
                            );
                        }
                    }
                    WsEvent::Ping(payload) => {
                        if !out.push_pong(&payload) {
                            protocol_failure = Some(WsProtocolError::new(CLOSE_TOO_BIG));
                            break;
                        }
                    }
                    WsEvent::Pong(_) => {}
                    WsEvent::Close { code } => {
                        client_echoed_close = true;
                        herdr.queue_close();
                        if !close_sent {
                            close_sent = true;
                            let _ = out.push_close(code.unwrap_or(CLOSE_NORMAL), &[]);
                            closing = Some(CloseDown {
                                since: Instant::now(),
                                wait_echo: false,
                            });
                        }
                    }
                },
                Ok(None) => break,
                Err(error) => {
                    protocol_failure = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = protocol_failure.take() {
            herdr.queue_close();
            begin_close(
                &mut out,
                &mut close_sent,
                &mut closing,
                error.code,
                b"websocket protocol error",
                Instant::now(),
            );
        }

        if client_eof {
            herdr.queue_close();
            // The Drop fallback only writes when no CLOSE was queued, so flush
            // the queued detach here before the session returns.
            let _ = herdr.flush_outbound();
            return;
        }

        // Pull herdr frames unless we are closing or our WS queue is backed up.
        if !close_sent && out.pending_bytes() < OUTPUT_HIGH_WATER {
            let mut outbound_overflow = false;
            'pull: loop {
                match herdr.poll_frame() {
                    Ok(Some(frame)) => match frame {
                        HerdrAttachFrame::Resize { cols, rows } => {
                            let queued = if ready_sent {
                                out.push_text_json(&json!({
                                    "type": "size",
                                    "cols": cols,
                                    "rows": rows,
                                }))
                            } else {
                                let ready = json!({
                                    "type": "ready",
                                    "mode": "observe",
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
                                // Defensive: the core guarantees the real size
                                // RESIZE first; if it did not, announce defaults.
                                let ready = json!({
                                    "type": "ready",
                                    "mode": "observe",
                                    "address": address,
                                    "cols": DEFAULT_COLS,
                                    "rows": DEFAULT_ROWS,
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
                        );
                        break;
                    }
                }
            }
            if outbound_overflow {
                // Hard outbound cap hit: never stall silently behind a dead
                // client. Detach herdr, best-effort 1009 + flush, then drop
                // the client (the session thread returns and the guard frees).
                eprintln!(
                    "serve-attach: outbound queue exceeded {MAX_OUTBOUND_BYTES} bytes; disconnecting 1009"
                );
                herdr.queue_close();
                let _ = out.flush(&mut client);
                let _ = out.push_close(CLOSE_TOO_BIG, b"outbound queue limit");
                let _ = out.flush(&mut client);
                let _ = herdr.flush_outbound();
                return;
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
        let mut decoder = WsDecoder::new(Vec::new());
        decoder
            .push(&masked_frame(OP_TEXT, true, b"hello", [1, 2, 3, 4]))
            .expect("a small frame fits the decoder cap");
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text(b"hello".to_vec()))
        );
        assert_eq!(decoder.next_event().unwrap(), None);

        // Unmasked client frame → 1002 protocol error.
        let mut bad = WsDecoder::new(vec![0x81, 0x05, b'h', b'e', b'l', b'l', b'o']);
        let error = bad.next_event().unwrap_err();
        assert_eq!(error.code, CLOSE_PROTOCOL);
    }

    #[test]
    fn decoder_reassembles_fragments_and_pings() {
        let mut decoder = WsDecoder::new(Vec::new());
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

        let mut ping = WsDecoder::new(Vec::new());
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
        let mut decoder = WsDecoder::new(rsv);
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_PROTOCOL);

        // 126 length encoding declaring 5 (< 126): non-minimal → 1002.
        let mut short126 = WsDecoder::new(vec![0x81, 0xFE, 0x00, 0x05]);
        assert_eq!(
            short126.next_event().unwrap_err().code,
            CLOSE_PROTOCOL,
            "126 with u16 < 126 must be rejected"
        );

        // 127 length encoding declaring 5 (< 65536): non-minimal → 1002.
        let mut short127 = WsDecoder::new(vec![0x81, 0xFF, 0, 0, 0, 0, 0, 0, 0, 5]);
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
        let mut ok = WsDecoder::new(Vec::new());
        ok.push(&frame).expect("126-byte frame fits cap");
        assert_eq!(ok.next_event().unwrap(), Some(WsEvent::Binary(payload)));
    }

    #[test]
    fn decoder_validates_close_codes_and_reason_utf8() {
        // Disallowed close code 1004 → 1002.
        let bad_code = masked_frame(OP_CLOSE, true, &[0x03, 0xFC], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(bad_code);
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_PROTOCOL);

        // Status-only 1006 is not a valid wire close code → 1002.
        let code_1006 = masked_frame(OP_CLOSE, true, &[0x03, 0x8A], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(code_1006);
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_PROTOCOL);

        // Bad UTF-8 reason with a valid code → 1007.
        let bad_utf8 = masked_frame(OP_CLOSE, true, &[0x03, 0xE8, 0xFF, 0xFE], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(bad_utf8);
        assert_eq!(decoder.next_event().unwrap_err().code, CLOSE_BAD_UTF8);

        // Allowed codes and a UTF-8 reason pass.
        for code in [
            1000_u16, 1001, 1002, 1003, 1007, 1008, 1009, 1010, 1011, 3000, 4999,
        ] {
            let mut payload = code.to_be_bytes().to_vec();
            payload.extend_from_slice(b"bye");
            let frame = masked_frame(OP_CLOSE, true, &payload, [4, 3, 2, 1]);
            let mut decoder = WsDecoder::new(frame);
            assert_eq!(
                decoder.next_event().unwrap(),
                Some(WsEvent::Close { code: Some(code) }),
                "close code {code} must be accepted"
            );
        }

        // Empty close payload is a valid close with no code.
        let empty = masked_frame(OP_CLOSE, true, &[], [1, 2, 3, 4]);
        let mut decoder = WsDecoder::new(empty);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Close { code: None })
        );
    }

    #[test]
    fn decoder_buffer_cap_rejects_overflow() {
        let mut decoder = WsDecoder::new(Vec::new());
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

        // Cursor exactly at a boundary: the whole next frame is kept.
        let mut at_boundary = WsOut::default();
        assert!(at_boundary.push_frame(OP_TEXT, true, b"one"));
        assert!(at_boundary.push_frame(OP_TEXT, true, b"two"));
        let end_first = at_boundary.frame_ends[0];
        let end_second = at_boundary.frame_ends[1];
        at_boundary.sent = end_first;
        at_boundary.truncate_to_current_frame();
        assert_eq!(at_boundary.bytes.len(), end_second - end_first);
        assert_eq!(at_boundary.frame_ends, vec![at_boundary.bytes.len()]);

        // Fully flushed queue truncates to empty.
        let mut flushed = WsOut::default();
        assert!(flushed.push_pong(b"hi"));
        flushed.sent = flushed.bytes.len();
        flushed.truncate_to_current_frame();
        assert!(flushed.bytes.is_empty());
        assert!(flushed.frame_ends.is_empty());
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
}
