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
//! The raw client `TcpStream` is handed over by the acknowledged relay
//! handoff ([`super::transport::TransportAbort::take_upgrade`]): the `101` is
//! written directly to the detached socket, never through `tiny_http`'s
//! `Request::upgrade`. One dedicated `serve-attach` thread runs one
//! `rustix::event::poll` loop over the non-blocking client socket and the
//! non-blocking herdr stream; all framing is reassembled here.
//!
//! Capacity is bounded independently of the ordinary stream slots because the
//! brief counts loopback peers too: at most [`WS_SLOTS`] sessions process-wide
//! and [`WS_PER_PEER`] per client IP. SIGTERM sets [`drain_all`]; every
//! session sends WebSocket close `1012` and queues herdr `CLOSE`.

use std::collections::HashMap;
use std::io::{self, Read as _, Write as _};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::sockopt;
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use tiny_http::{Header, Method, Request};

use spawn_host::herdr_global::{
    DiscoveryScope, HerdrAttachFrame, HerdrAttachStream, HerdrGlobalClient, SocketScope,
};

use super::auth_token::{Clocks, StreamDeadline, StreamWindow, stream_window};
use super::device_auth::{self, DeviceLookup};
use super::transport::UpgradeRefused;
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

/// Whether a raw request target (query included) is an attach route, for the
/// receive loop's thread dispatch.
pub(super) fn is_attach(request: &Request) -> bool {
    let target = request.url();
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    is_attach_path(path)
}

/// Whether a canonicalized path (query already split) is an attach route.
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

/// The only attach mode in PR 2A: passive observation. Recorded in tickets so
/// a later mode cannot be silently accepted by an old ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachMode {
    Observe,
}

/// A minted, single-use attach capability.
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
/// `Origin` that names the request's `Host` under the shared parity rule,
/// canonicalized for ticket comparison.
fn strict_origin_key(request: &Request) -> Option<String> {
    let origins = header_values(request, "Origin");
    if origins.len() != 1 {
        return None;
    }
    let raw_origin = origins[0];
    if raw_origin.trim().is_empty() || raw_origin.trim() == "null" {
        return None;
    }
    let host = super::header(request, "Host")?;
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

/// All offered `Sec-WebSocket-Protocol` entries across repeated headers,
/// split on commas and trimmed.
fn protocol_entries(request: &Request) -> Vec<String> {
    header_values(request, "Sec-WebSocket-Protocol")
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Validate the RFC 6455 upgrade headers. Returns the trimmed 16-byte key as
/// base64 text, or `(close/status code, static message)` for an HTTP error.
fn validate_upgrade(request: &Request) -> Result<String, (u16, &'static str)> {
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
/// terminal is observable, and mint a single-use ticket.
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
    drain_request_body(&mut request);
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
    let entries = protocol_entries(&request);
    let selects_main = entries.iter().any(|entry| entry == WS_SUBPROTOCOL);
    let ticket_token = entries
        .iter()
        .filter_map(|entry| entry.strip_prefix(TICKET_PROTOCOL_PREFIX))
        .collect::<Vec<_>>();
    if ticket_token.len() > 1 {
        return respond_json_error(request, 400, "at most one attach ticket protocol entry");
    }

    // Resolve (address, visibility, deadline) from either the ticket or the
    // direct credential. The herdr stream is opened BEFORE the relay handoff
    // so every failure is still an ordinary tiny_http JSON error.
    let (address_text, visibility, deadline) = if let Some(token) = ticket_token.first().copied() {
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
        let ticket = TICKETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .redeem(token, Instant::now());
        let Some(ticket) = ticket else {
            return respond_json_error(request, 401, "attach ticket is invalid or already used");
        };
        if ticket.origin != origin {
            return respond_json_error(request, 403, "attach ticket was minted for another Origin");
        }
        if ticket.mode != AttachMode::Observe {
            return respond_json_error(request, 400, "unsupported attach mode");
        }
        let Some(address) = super::decode_agent_address(&ticket.address) else {
            return respond_json_error(request, 400, "ticket names an invalid terminal address");
        };
        if address.as_str() != ticket.address {
            return respond_json_error(request, 400, "ticket terminal address is not canonical");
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
        (ticket.address, ticket.visibility, ticket.deadline)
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
        (address.as_str().to_owned(), visibility, deadline)
    };

    let mut herdr = match open_attach(shared, &address_text, visibility) {
        Ok(stream) => stream,
        Err((status, message)) => return respond_json_error(request, status, &message),
    };

    // The PeerTable maps the tiny_http bridge address to the real client and
    // its acknowledged relay handoff.
    let Some(transport_client) = shared.peers.client(&request) else {
        return respond_json_error(request, 403, "attach connection is no longer registered");
    };
    let lease = match transport_client.abort.take_upgrade() {
        Ok(lease) => lease,
        Err(UpgradeRefused::Draining) => {
            return respond_json_error(
                request,
                503,
                "server is draining; reconnect to resume observe",
            );
        }
        Err(UpgradeRefused::Severed | UpgradeRefused::Missing) => {
            return respond_json_error(request, 502, "transport could not hand over the client");
        }
    };

    // From here the raw client socket is ours; the tiny_http Request (and its
    // bridge dup) is dropped. Its eventual Drop 500 write hits the closed
    // relay bridge and is ignored.
    drop(request);
    let mut client = lease.client;

    let accept = websocket_accept(&key);
    let mut handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n"
    )
    .into_bytes();
    if selects_main {
        handshake.extend_from_slice(b"Sec-WebSocket-Protocol: ");
        handshake.extend_from_slice(WS_SUBPROTOCOL.as_bytes());
        handshake.extend_from_slice(b"\r\n");
    }
    handshake.extend_from_slice(b"\r\n");

    if let Err(error) = client.set_nonblocking(false) {
        eprintln!("serve-attach: handshake socket mode: {error}");
        return Ok(());
    }
    if let Err(error) = client.write_all(&handshake) {
        eprintln!("serve-attach: handshake write failed: {error}");
        return Ok(());
    }
    let _ = client.flush();
    if let Err(error) = client.set_nonblocking(true) {
        eprintln!("serve-attach: session socket mode: {error}");
        return Ok(());
    }

    run_session(client, &mut herdr, lease.trailing, &address_text, deadline);
    Ok(())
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

    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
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
        let masked = second & 0x80 != 0;
        let length_bits = second & 0x7F;

        let mut header_len = 2_usize;
        let payload_len = if length_bits == 126 {
            if self.buf.len() < 4 {
                return Ok(None);
            }
            header_len = 4;
            usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]]))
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
                            Some(u16::from_be_bytes([payload[0], payload[1]]))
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

/// Outbound WebSocket byte queue with partial-write tracking.
#[derive(Default)]
struct WsOut {
    bytes: Vec<u8>,
    sent: usize,
}

impl WsOut {
    fn push_frame(&mut self, opcode: u8, fin: bool, payload: &[u8]) {
        self.bytes
            .extend_from_slice(&encode_frame(opcode, fin, payload));
    }

    fn push_text_json(&mut self, value: &Value) {
        self.push_frame(OP_TEXT, true, value.to_string().as_bytes());
    }

    fn push_close(&mut self, code: u16, reason: &[u8]) {
        let mut payload = Vec::with_capacity(2 + reason.len().min(123));
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(&close_reason_bytes(reason));
        self.push_frame(OP_CLOSE, true, &payload);
    }

    fn push_pong(&mut self, payload: &[u8]) {
        self.push_frame(OP_PONG, true, payload);
    }

    /// Send terminal output as one binary message, fragmented at
    /// [`OUT_FRAME_CHUNK`] (herdr already chunks VT at 16 KiB).
    fn push_binary_message(&mut self, data: &[u8]) {
        if data.is_empty() {
            self.push_frame(OP_BINARY, true, &[]);
            return;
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
            self.push_frame(opcode, fin, chunk);
            offset = end;
        }
    }

    fn pending_bytes(&self) -> usize {
        self.bytes.len() - self.sent
    }

    fn is_flushed(&self) -> bool {
        self.sent >= self.bytes.len()
    }

    /// Write as much queued data as the non-blocking socket accepts. A
    /// `WouldBlock` leaves the remainder queued for the next poll.
    fn flush(&mut self, client: &mut std::net::TcpStream) -> io::Result<()> {
        while self.sent < self.bytes.len() {
            match client.write(&self.bytes[self.sent..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "websocket client write returned 0",
                    ));
                }
                Ok(written) => self.sent += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        self.bytes.clear();
        self.sent = 0;
        Ok(())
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
    out.push_close(code, reason);
    *closing = Some(CloseDown {
        since: now,
        wait_echo: true,
    });
}

/// The absolute monotonic instant at which the session must end, if any.
fn deadline_at(deadline: StreamDeadline) -> Option<Instant> {
    match deadline {
        StreamDeadline::Unbounded => None,
        StreamDeadline::Monotonic { closes_at } => Some(closes_at),
        StreamDeadline::WallClock { .. } => match stream_window(deadline, Clocks::now()) {
            StreamWindow::Unbounded => None,
            StreamWindow::Remaining(remaining) => Some(Instant::now() + remaining),
            StreamWindow::Expired => Some(Instant::now()),
        },
    }
}

/// Poll timeout: the 200 ms tick, shortened by the deadline and close grace.
fn poll_timeout(
    deadline_at: Option<Instant>,
    closing: Option<&CloseDown>,
    now: Instant,
) -> Timespec {
    let mut wait = Duration::from_millis(TICK_MILLIS);
    if let Some(at) = deadline_at {
        wait = wait.min(at.saturating_duration_since(now));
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
    let deadline_at = deadline_at(deadline);
    let mut closing: Option<CloseDown> = None;
    let mut close_sent = false;
    let mut client_echoed_close = false;
    let mut drain_started = false;
    let mut client_eof = false;

    loop {
        let now = Instant::now();

        // SIGTERM latch: detach herdr and ask the browser to reconnect.
        if !drain_started && draining() {
            drain_started = true;
            herdr.queue_close();
            begin_close(
                &mut out,
                &mut close_sent,
                &mut closing,
                CLOSE_DRAIN,
                b"server draining",
                now,
            );
        }

        // Principal deadline: reset without a graceful close.
        if let Some(at) = deadline_at
            && at.saturating_duration_since(now).is_zero()
        {
            reset_with_linger_zero(client);
            return;
        }

        // Push queued outbound bytes before waiting.
        if let Err(error) = out.flush(&mut client) {
            eprintln!("serve-attach: websocket write: {error}");
            return;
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
            let timeout = poll_timeout(deadline_at, closing.as_ref(), now);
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

        // Service writability immediately after the wait.
        if let Err(error) = out.flush(&mut client) {
            eprintln!("serve-attach: websocket write after poll: {error}");
            return;
        }
        if let Err(error) = herdr.flush_outbound() {
            eprintln!("serve-attach: herdr outbound write after poll: {error}");
            return;
        }

        // Read every available client byte.
        if client_rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            loop {
                match client.read(&mut read_chunk) {
                    Ok(0) => {
                        client_eof = true;
                        break;
                    }
                    Ok(read) => decoder.push(&read_chunk[..read]),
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
        let mut protocol_failure: Option<WsProtocolError> = None;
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
                    WsEvent::Ping(payload) => out.push_pong(&payload),
                    WsEvent::Pong(_) => {}
                    WsEvent::Close { code } => {
                        client_echoed_close = true;
                        herdr.queue_close();
                        if !close_sent {
                            close_sent = true;
                            out.push_close(code.unwrap_or(CLOSE_NORMAL), &[]);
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
        if let Some(error) = protocol_failure {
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
            loop {
                match herdr.poll_frame() {
                    Ok(Some(frame)) => match frame {
                        HerdrAttachFrame::Resize { cols, rows } => {
                            if ready_sent {
                                out.push_text_json(&json!({
                                    "type": "size",
                                    "cols": cols,
                                    "rows": rows,
                                }));
                            } else {
                                out.push_text_json(&json!({
                                    "type": "ready",
                                    "mode": "observe",
                                    "address": address,
                                    "cols": cols,
                                    "rows": rows,
                                }));
                                ready_sent = true;
                            }
                        }
                        HerdrAttachFrame::Data(bytes) => {
                            if !ready_sent {
                                // Defensive: the core guarantees the real size
                                // RESIZE first; if it did not, announce defaults.
                                out.push_text_json(&json!({
                                    "type": "ready",
                                    "mode": "observe",
                                    "address": address,
                                    "cols": DEFAULT_COLS,
                                    "rows": DEFAULT_ROWS,
                                }));
                                ready_sent = true;
                            }
                            pending_ack = pending_ack
                                .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                            out.push_binary_message(&bytes);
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
        decoder.push(&masked_frame(OP_TEXT, true, b"hello", [1, 2, 3, 4]));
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
        decoder.push(&masked_frame(OP_TEXT, false, b"ab", [9, 8, 7, 6]));
        decoder.push(&masked_frame(OP_CONTINUATION, true, b"cd", [5, 4, 3, 2]));
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text(b"abcd".to_vec()))
        );

        let mut ping = WsDecoder::new(Vec::new());
        ping.push(&masked_frame(OP_PING, true, b"hi", [1, 1, 1, 1]));
        assert_eq!(
            ping.next_event().unwrap(),
            Some(WsEvent::Ping(b"hi".to_vec()))
        );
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
