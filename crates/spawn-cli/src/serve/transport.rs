//! Front-door TCP/HTTP/WS relay in front of `tiny_http` on loopback.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs,
};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak, mpsc};
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::sockopt;
use tiny_http::{Request, Server};

pub(super) use super::auth_token::{Clocks, StreamDeadline, StreamWindow, stream_window};
use super::err;
use super::lock::lock;

const SCRATCH: usize = 64 * 1024;
const ACCEPT_BATCH: usize = 64;
const CONNECTING_MAX: usize = 64;
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
const LINGER: Duration = Duration::from_secs(1);
const STOP_GRACE: Duration = Duration::from_secs(2);
const ASK_WAIT: Duration = Duration::from_secs(5);
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(10);
// Covers ADMIN_BRIDGE_DEFAULT_TIMEOUT (12s) + ADMIN_BRIDGE_CONNECT_TIMEOUT (3s) + slack.
const UPGRADE_PREP_TIMEOUT: Duration = Duration::from_secs(18);
const RESPONSE_PROBE_MAX: usize = 256;
const UPGRADE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RELAY_HEADER_BYTES: usize = 64 * 1024;
const MAX_RELAY_CONTENT_LENGTH: u64 = 4 * 1024 * 1024;
const MAX_CHUNK_SIZE_LINE: usize = 256;
const RELAY_REJECT_DEADLINE: Duration = Duration::from_millis(500);
const MAX_ABORT_DEADLINES: usize = 32;
const GRANT_NONCE_LEN: usize = 32;
const GRANT_NONCE_HEX: &[u8; 16] = b"0123456789abcdef";
const GRANT_MARKER: &[u8] = b"\r\nx-spawn-upgrade-grant: ";
const CLOSE_SENTINEL_PREFIX: &[u8] = b"\x00spawn-close:";
const CLOSE_SENTINEL_LEN: usize = CLOSE_SENTINEL_PREFIX.len() + GRANT_NONCE_LEN;
const MAX_UPGRADE_TAIL: usize = 128 * 1024;
const CONTENT_TOO_LARGE_BODY: &[u8] = b"{\"error\":\"request content length too large\"}";
const DOWNSTREAM_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(65);
const MAX_RELAY_CONNECTIONS: usize = 1024;
const MAX_RELAY_PER_PEER: usize = 128;

static NEXT_ABORT_TOKEN: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reached {
    Relayed,
    Bound,
    Severed,
}

struct BridgeHandle {
    stream: Option<TcpStream>,
    eof: Arc<AtomicBool>,
}

impl BridgeHandle {
    fn new(stream: TcpStream, eof: Arc<AtomicBool>) -> Self {
        Self {
            stream: Some(stream),
            eof,
        }
    }

    fn stream(&self) -> &TcpStream {
        self.stream
            .as_ref()
            .expect("BridgeHandle::stream is Some until Drop")
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        drop(self.stream.take());
        self.eof.store(true, Ordering::Release);
    }
}

struct Gate {
    reached: Mutex<Reached>,
    changed: Condvar,
    bridge: Option<Weak<BridgeHandle>>,
    bridge_eof: Arc<AtomicBool>,
}

impl Gate {
    #[cfg(test)]
    fn new() -> Self {
        Self {
            reached: Mutex::new(Reached::Relayed),
            changed: Condvar::new(),
            bridge: None,
            bridge_eof: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with_bridge(bridge: Weak<BridgeHandle>, bridge_eof: Arc<AtomicBool>) -> Self {
        Self {
            reached: Mutex::new(Reached::Relayed),
            changed: Condvar::new(),
            bridge: Some(bridge),
            bridge_eof,
        }
    }

    fn mark_bridge_eof(&self) {
        self.bridge_eof.store(true, Ordering::Release);
    }

    fn bridge_eof(&self) -> bool {
        self.bridge_eof.load(Ordering::Acquire)
    }

    fn reach(&self, reached: Reached) {
        let mut so_far = lock(&self.reached);
        if *so_far < reached {
            *so_far = reached;
            self.changed.notify_all();
        }
    }

    fn sever(&self) {
        self.reach(Reached::Severed);
    }

    fn severed(&self) -> bool {
        *lock(&self.reached) == Reached::Severed
    }

    fn wait(&self, reached: Reached, at_most: Duration) -> bool {
        let so_far = lock(&self.reached);
        let (so_far, _) = self
            .changed
            .wait_timeout_while(so_far, at_most, |s| *s < reached)
            .unwrap_or_else(PoisonError::into_inner);
        *so_far >= reached
    }
}

fn shutdown_bridge_write(bridge: &TcpStream, gate: &Gate) -> bool {
    let ok = match bridge.shutdown(Shutdown::Write) {
        Ok(()) => true,
        Err(e) => e.kind() == io::ErrorKind::NotConnected,
    };
    if ok {
        gate.mark_bridge_eof();
    }
    ok
}

#[derive(Debug)]
enum Ask {
    Bound(StreamDeadline),
    Abort,
    Finish(&'static [u8]),
    BeginUpgrade {
        nonce: String,
        begin: mpsc::Sender<Result<(), UpgradeRefused>>,
        done: mpsc::Sender<UpgradeOutcome>,
    },
    AbortAt {
        token: u64,
        until: Instant,
    },
    ClearAbortAt {
        token: u64,
    },
    BeginTerminalClose {
        sentinel: String,
        deadline: Instant,
        ack: mpsc::Sender<Result<(), ()>>,
    },
}

fn mint_grant_nonce() -> String {
    let mut raw = [0_u8; 16];
    SystemRandom::new()
        .fill(&mut raw)
        .expect("ring SystemRandom fills a fixed 16-byte buffer");
    let mut nonce = String::with_capacity(32);
    for byte in raw {
        nonce.push(char::from(GRANT_NONCE_HEX[(byte >> 4) as usize]));
        nonce.push(char::from(GRANT_NONCE_HEX[(byte & 0x0f) as usize]));
    }
    nonce
}

fn mint_close_sentinel() -> String {
    let sentinel = format!("\0spawn-close:{}", mint_grant_nonce());
    debug_assert_eq!(sentinel.len(), CLOSE_SENTINEL_LEN);
    sentinel
}

pub(super) struct UpgradeLease {
    pub(super) client: TcpStream,
    pub(super) trailing: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UpgradeRefused {
    Draining,
    Severed,
    Missing,
}

pub(super) enum UpgradeOutcome {
    Granted(UpgradeLease),
    Refused(UpgradeRefused),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Halt {
    Stop,
    Drain(Duration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stopping {
    Stop(Instant),
    Drain(Instant),
}

impl Stopping {
    fn until(self) -> Instant {
        match self {
            Self::Stop(until) | Self::Drain(until) => until,
        }
    }
}

struct Door {
    wake: UnixStream,
    asks: Mutex<Vec<(u64, Ask)>>,
    halt: OnceLock<Halt>,
    until: OnceLock<Instant>,
}

impl Door {
    fn new(wake: UnixStream) -> Self {
        Self {
            wake,
            asks: Mutex::new(Vec::new()),
            halt: OnceLock::new(),
            until: OnceLock::new(),
        }
    }

    fn wake(&self) {
        let _ = (&self.wake).write(&[0]);
    }

    fn halt(&self, halt: Halt) {
        let _ = self.halt.set(halt);
        self.wake();
    }

    fn ask(&self, connection: u64, ask: Ask) {
        lock(&self.asks).push((connection, ask));
        self.wake();
    }
}

#[derive(Clone)]
pub(super) struct TransportAbort {
    connection: u64,
    gate: Arc<Gate>,
    door: Arc<Door>,
}

impl TransportAbort {
    pub(super) fn connection_id(&self) -> u64 {
        self.connection
    }

    pub(super) fn bound(&self, deadline: StreamDeadline) {
        if deadline != StreamDeadline::Unbounded {
            self.ask(Ask::Bound(deadline), Reached::Bound);
        }
    }

    pub(super) fn abort(&self) {
        self.ask(Ask::Abort, Reached::Severed);
    }

    pub(super) fn arm_abort_at(&self, until: Instant) -> AbortAtGuard {
        let token = NEXT_ABORT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if !self.gate.severed() {
            self.door
                .ask(self.connection, Ask::AbortAt { token, until });
        }
        AbortAtGuard {
            abort: self.clone(),
            token,
        }
    }

    fn clear_abort_at(&self, token: u64) {
        if !self.gate.severed() {
            self.door.ask(self.connection, Ask::ClearAbortAt { token });
        }
    }

    pub(super) fn abort_within(&self, at_most: Duration) -> bool {
        if self.gate.severed() {
            return true;
        }
        self.door.ask(self.connection, Ask::Abort);
        self.gate.wait(Reached::Severed, at_most)
    }

    pub(super) fn bridge_eof(&self) -> bool {
        self.gate.bridge_eof()
    }

    pub(super) fn door_halted(&self) -> bool {
        self.door.halt.get().is_some()
    }

    #[cfg(test)]
    pub(super) fn test_halt_door(&self) {
        let _ = self.door.halt.set(Halt::Stop);
    }

    pub(super) fn ensure_bridge_eof(&self) -> bool {
        if self.gate.bridge_eof() {
            return true;
        }
        let Some(weak) = self.gate.bridge.as_ref() else {
            return false;
        };
        if let Some(bridge) = weak.upgrade() {
            let shut = shutdown_bridge_write(bridge.stream(), &self.gate);
            drop(bridge);
            if shut {
                return true;
            }
        }
        self.gate.bridge_eof()
    }

    #[cfg(test)]
    fn test_with_gate(connection: u64, gate: Arc<Gate>) -> Self {
        let (wake, woken) = UnixStream::pair().expect("a door wake socket pair");
        let _ = wake.set_nonblocking(true);
        let _ = woken.set_nonblocking(true);
        Self {
            connection,
            gate,
            door: Arc::new(Door::new(wake)),
        }
    }

    #[cfg(test)]
    pub(super) fn test_unresponsive(connection: u64) -> Self {
        Self::test_with_gate(connection, Arc::new(Gate::new()))
    }

    #[cfg(test)]
    pub(super) fn test_severed_bridge_less(connection: u64) -> Self {
        let gate = Arc::new(Gate::new());
        gate.sever();
        Self::test_with_gate(connection, gate)
    }

    #[cfg(test)]
    pub(super) fn test_unresponsive_with_bridge(&self, connection: u64) -> Self {
        let gate = match self.gate.bridge.as_ref() {
            Some(weak) => Arc::new(Gate::with_bridge(
                weak.clone(),
                Arc::clone(&self.gate.bridge_eof),
            )),
            None => Arc::new(Gate::new()),
        };
        Self::test_with_gate(connection, gate)
    }

    pub(super) fn begin_terminal_close(&self, deadline: Instant) -> Option<String> {
        if self.gate.severed() {
            return None;
        }
        let sentinel = mint_close_sentinel();
        let (ack_tx, ack_rx) = mpsc::channel::<Result<(), ()>>();
        self.door.ask(
            self.connection,
            Ask::BeginTerminalClose {
                sentinel: sentinel.clone(),
                deadline,
                ack: ack_tx,
            },
        );
        match ack_rx.recv_timeout(ASK_WAIT) {
            Ok(Ok(())) => Some(sentinel),
            Ok(Err(())) | Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "serve: transport did not begin terminal close for connection {} within {ASK_WAIT:?}",
                    self.connection
                );
                None
            }
        }
    }

    pub(super) fn finish(&self, last: &'static [u8]) {
        self.ask(Ask::Finish(last), Reached::Severed);
    }

    pub(super) fn severed(&self) -> bool {
        self.gate.severed()
    }

    pub(super) fn begin_upgrade(
        &self,
    ) -> Result<(String, mpsc::Receiver<UpgradeOutcome>), UpgradeRefused> {
        if self.gate.severed() {
            return Err(UpgradeRefused::Severed);
        }
        let nonce = mint_grant_nonce();
        let (begin_tx, begin_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        self.door.ask(
            self.connection,
            Ask::BeginUpgrade {
                nonce: nonce.clone(),
                begin: begin_tx,
                done: done_tx,
            },
        );
        match begin_rx.recv_timeout(ASK_WAIT) {
            Ok(Ok(())) => Ok((nonce, done_rx)),
            Ok(Err(reason)) => Err(reason),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "serve: transport did not begin upgrade for connection {} within {ASK_WAIT:?}",
                    self.connection
                );
                Err(UpgradeRefused::Missing)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(UpgradeRefused::Missing),
        }
    }

    fn ask(&self, ask: Ask, reached: Reached) {
        if self.gate.severed() {
            return;
        }
        let described = format!("{ask:?}");
        self.door.ask(self.connection, ask);
        if !self.gate.wait(reached, ASK_WAIT) {
            eprintln!("serve: the transport did not do as asked ({described}) within {ASK_WAIT:?}");
        }
    }
}

pub(super) struct AbortAtGuard {
    abort: TransportAbort,
    token: u64,
}

impl Drop for AbortAtGuard {
    fn drop(&mut self) {
        self.abort.clear_abort_at(self.token);
    }
}

#[derive(Clone)]
pub(super) struct Client {
    pub(super) peer: SocketAddr,
    pub(super) abort: TransportAbort,
}

#[cfg(test)]
impl Client {
    pub(super) fn test_refusing_upgrade(reason: UpgradeRefused) -> Self {
        let (wake, wake_peer) = UnixStream::pair().expect("test door wake pair");
        let gate = Arc::new(Gate::new());
        let door = Arc::new(Door::new(wake));
        match reason {
            UpgradeRefused::Severed => gate.sever(),
            UpgradeRefused::Draining => {
                let door_for_thread = Arc::clone(&door);
                std::thread::spawn(move || {
                    let _wake_peer = wake_peer;
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while Instant::now() < deadline {
                        let begin_ask = {
                            let mut asks = lock(&door_for_thread.asks);
                            asks.iter()
                                .position(|(_, ask)| matches!(ask, Ask::BeginUpgrade { .. }))
                                .map(|i| asks.remove(i).1)
                        };
                        if let Some(Ask::BeginUpgrade { begin, .. }) = begin_ask {
                            let _ = begin.send(Err(UpgradeRefused::Draining));
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    panic!("test draining door never received BeginUpgrade");
                });
            }
            UpgradeRefused::Missing => {
                panic!("test_refusing_upgrade does not double the Missing arm");
            }
        }
        Client {
            peer: "127.0.0.1:0".parse().expect("valid loopback"),
            abort: TransportAbort {
                connection: 0,
                gate,
                door,
            },
        }
    }
}

pub(super) struct PeerTable {
    clients: Mutex<HashMap<SocketAddr, Client>>,
}

impl PeerTable {
    pub(super) fn new() -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn client(&self, request: &Request) -> Option<Client> {
        let bridge = request.remote_addr()?;
        lock(&self.clients).get(bridge).cloned()
    }

    fn insert(&self, bridge: SocketAddr, client: Client) {
        lock(&self.clients).insert(bridge, client);
    }

    fn remove(&self, bridge: &SocketAddr) {
        lock(&self.clients).remove(bridge);
    }

    fn clear(&self) {
        lock(&self.clients).clear();
    }
}

pub(super) struct BoundServer {
    address: SocketAddr,
    peers: Arc<PeerTable>,
    door: Arc<Door>,
    failed: Arc<Mutex<Option<io::Error>>>,
    relay: Option<std::thread::JoinHandle<()>>,
    http: Arc<Server>,
}

struct Unblock(Arc<Server>);

impl Drop for Unblock {
    fn drop(&mut self) {
        self.0.unblock();
    }
}

impl BoundServer {
    pub(super) fn bind(address: &str) -> Result<Self, String> {
        Self::over(TcpListener::bind(address).map_err(err)?)
    }

    pub(super) fn over(listener: TcpListener) -> Result<Self, String> {
        listener.set_nonblocking(true).map_err(err)?;
        let bound = listener.local_addr().map_err(err)?;
        let http = Arc::new(Server::http("127.0.0.1:0").map_err(err)?);
        let backend = http
            .server_addr()
            .to_ip()
            .ok_or_else(|| "tiny_http is not listening on an IP address".to_string())?;
        let (wake, woken) = UnixStream::pair().map_err(err)?;
        for end in [&wake, &woken] {
            end.set_nonblocking(true).map_err(err)?;
        }
        let door = Arc::new(Door::new(wake));
        let peers = Arc::new(PeerTable::new());
        let failed = Arc::new(Mutex::new(None));
        let relay = Relay {
            listener: Some(listener),
            backend,
            sources: Sources::probe(),
            woken,
            door: Arc::clone(&door),
            peers: Arc::clone(&peers),
            connections: HashMap::new(),
            next: 0,
            scratch: vec![0; SCRATCH].into_boxed_slice(),
            accept_after: None,
            said_paused: false,
            stopping: None,
        };
        let (thread_failed, unblock) = (Arc::clone(&failed), Unblock(Arc::clone(&http)));
        let spawned = std::thread::Builder::new()
            .name("serve-transport".to_string())
            .spawn(move || {
                let _unblock = unblock;
                if let Err(error) = relay.run() {
                    *lock(&thread_failed) = Some(error);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            address: bound,
            peers,
            door,
            failed,
            relay: Some(spawned),
            http,
        })
    }

    pub(super) fn stopped_by(&self) -> Instant {
        self.door
            .until
            .get()
            .copied()
            .unwrap_or_else(|| Instant::now() + STOP_GRACE)
    }

    pub(super) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(super) fn peers(&self) -> Arc<PeerTable> {
        Arc::clone(&self.peers)
    }

    pub(super) fn drainer(&self) -> Drainer {
        Drainer(Arc::clone(&self.door))
    }

    pub(super) fn recv(&self) -> io::Result<Request> {
        self.http
            .recv()
            .map_err(|error| lock(&self.failed).take().unwrap_or(error))
    }

    #[cfg(test)]
    pub(super) fn recv_timeout(&self, timeout: Duration) -> io::Result<Option<Request>> {
        self.http.recv_timeout(timeout)
    }

    #[cfg(test)]
    pub(super) fn unblock(&self) {
        self.http.unblock();
    }

    #[cfg(test)]
    pub(super) fn past_the_door(&self) -> Option<SocketAddr> {
        self.http.server_addr().to_ip()
    }
}

impl Drop for BoundServer {
    fn drop(&mut self) {
        self.door.halt(Halt::Stop);
        if let Some(relay) = self.relay.take() {
            let _ = relay.join();
        }
    }
}

#[derive(Clone)]
pub(super) struct Drainer(Arc<Door>);

impl Drainer {
    pub(super) fn drain(&self, grace: Duration) {
        self.0.halt(Halt::Drain(grace));
    }
}

pub(super) enum Listen {
    Inherited {
        listener: TcpListener,
        local: SocketAddr,
    },
    Bound(String),
}

#[derive(Debug)]
pub(super) enum Refused {
    Elsewhere(SocketAddr),
    Unreadable(String),
}

impl Listen {
    pub(super) fn choose(inherited: Option<TcpListener>, address: &str) -> Result<Self, Refused> {
        let Some(listener) = inherited else {
            return Ok(Self::Bound(address.to_string()));
        };
        let local = listener
            .local_addr()
            .map_err(|e| Refused::Unreadable(e.to_string()))?;
        let mut told = address
            .to_socket_addrs()
            .map_err(|e| Refused::Unreadable(format!("{address}: {e}")))?;
        if told.any(|c| c == local) {
            Ok(Self::Inherited { listener, local })
        } else {
            Err(Refused::Elsewhere(local))
        }
    }

    pub(super) fn address(&self) -> String {
        match self {
            Self::Inherited { local, .. } => local.to_string(),
            Self::Bound(address) => address.clone(),
        }
    }

    pub(super) fn listen(&self) -> Result<BoundServer, String> {
        match self {
            Self::Inherited { listener, .. } => {
                BoundServer::over(listener.try_clone().map_err(|e| e.to_string())?)
            }
            Self::Bound(address) => BoundServer::bind(address),
        }
    }

    pub(super) fn again(self, bound: SocketAddr) -> Self {
        match self {
            Self::Bound(_) => Self::Bound(bound.to_string()),
            inherited @ Self::Inherited { .. } => inherited,
        }
    }
}

#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    sent: usize,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.sent == self.bytes.len()
    }

    fn pending(&self) -> usize {
        self.bytes.len() - self.sent
    }

    fn keep(&mut self, rest: &[u8]) {
        if !rest.is_empty() {
            self.bytes.extend_from_slice(rest);
        }
    }

    fn flush(&mut self, to: &TcpStream) -> io::Result<()> {
        self.sent += send(to, &self.bytes[self.sent..])?;
        if self.is_empty() {
            *self = Self::default();
        }
        Ok(())
    }
}

fn admit_within_caps(total: usize, same_peer: usize) -> bool {
    total < MAX_RELAY_CONNECTIONS && same_peer < MAX_RELAY_PER_PEER
}

fn send(mut to: &TcpStream, bytes: &[u8]) -> io::Result<usize> {
    match to.write(bytes) {
        Ok(sent) => Ok(sent),
        Err(e) if not_now(&e) => Ok(0),
        Err(e) => Err(e),
    }
}

fn not_now(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn reset(client: TcpStream) {
    let _ = sockopt::set_socket_linger(&client, Some(Duration::ZERO));
    drop(client);
}

fn fail_client(client: TcpStream, gate: &Gate) -> Option<Connection> {
    reset(client);
    gate.sever();
    None
}

#[derive(Debug)]
enum FrameError {
    HeaderTooLarge,
    BadRequest,
    VersionNotSupported,
    ContentTooLarge { is_head: bool },
}

impl FrameError {
    fn raw_response(&self) -> Vec<u8> {
        let (status, ct, body): (&str, &str, &[u8]) = match self {
            FrameError::HeaderTooLarge => (
                "431 Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                b"",
            ),
            FrameError::BadRequest => ("400 Bad Request", "text/plain; charset=utf-8", b""),
            FrameError::VersionNotSupported => (
                "505 HTTP Version Not Supported",
                "text/plain; charset=utf-8",
                b"",
            ),
            FrameError::ContentTooLarge { .. } => (
                "413 Payload Too Large",
                "application/json; charset=utf-8",
                CONTENT_TOO_LARGE_BODY,
            ),
        };
        let mut raw = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        if !matches!(self, FrameError::ContentTooLarge { is_head: true }) {
            raw.extend_from_slice(body);
        }
        raw
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum HeaderBodyMode {
    #[default]
    None,
    Fixed(u64),
    Chunked,
    Upgrade,
}

#[derive(Debug, Clone, Copy, Default)]
struct HeaderRouting {
    body: HeaderBodyMode,
    connection_close: bool,
    is_head: bool,
}

fn trim_bytes(bytes: &[u8], pred: impl Fn(u8) -> bool) -> &[u8] {
    let start = bytes.iter().position(|b| !pred(*b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !pred(*b))
        .map_or(start, |i| i + 1);
    &bytes[start..end]
}

fn has_illegal_header_byte(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| (b < 0x20 && b != b'\t') || b >= 0x7f)
}

fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestLineProtocol {
    Http10,
    OtherSupported,
    VersionUnsupported,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestLineInfo {
    is_head: bool,
    protocol: RequestLineProtocol,
}

impl RequestLineInfo {
    fn parse(line: &[u8]) -> Self {
        if line.iter().any(|b| *b >= 0x80) {
            return Self {
                is_head: false,
                protocol: RequestLineProtocol::Rejected,
            };
        }
        let trimmed = trim_bytes(line, |b| {
            matches!(b, b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b' ')
        });
        let mut tokens = trimmed.split(|b| *b == b' ');
        let (method, path, version) = (tokens.next(), tokens.next(), tokens.next());
        let protocol = match (path, version) {
            (Some(_), Some(b"HTTP/1.0")) => RequestLineProtocol::Http10,
            (Some(_), Some(b"HTTP/0.9" | b"HTTP/1.1")) => RequestLineProtocol::OtherSupported,
            (Some(_), Some(other)) if other.starts_with(b"HTTP/") => {
                RequestLineProtocol::VersionUnsupported
            }
            _ => RequestLineProtocol::Rejected,
        };
        Self {
            is_head: method == Some(b"HEAD"),
            protocol,
        }
    }
}

fn tiny_http_connection_closes(http10: bool, first_connection_lower: Option<&[u8]>) -> bool {
    match first_connection_lower {
        Some(v) => {
            bytes_contains(v, b"close")
                || bytes_contains(v, b"upgrade")
                || (http10 && !bytes_contains(v, b"keep-alive"))
        }
        None => http10,
    }
}

fn parse_decimal_u128(digits: &[u8]) -> Option<u128> {
    let mut value: u128 = 0;
    for byte in digits {
        value = value
            .checked_mul(10)?
            .checked_add(u128::from(byte - b'0'))?;
    }
    Some(value)
}

fn parse_header_routing(block: &[u8]) -> Result<HeaderRouting, FrameError> {
    if block.is_empty() {
        return Err(FrameError::BadRequest);
    }
    let (mut has_te, mut cl_values, mut first_connection, mut first_expect) =
        (false, Vec::new(), None, None);
    let mut request_line = RequestLineInfo::parse(b"");
    let (mut cursor, mut line_index) = (block, 0usize);
    while !cursor.is_empty() {
        let (line, rest) = match cursor.windows(2).position(|w| w == b"\r\n") {
            Some(pos) => (&cursor[..pos], &cursor[pos + 2..]),
            None => (cursor, &[][..]),
        };
        if line_index == 0 {
            if line.is_empty() {
                return Err(FrameError::BadRequest);
            }
            request_line = RequestLineInfo::parse(line);
        } else {
            if line.is_empty() || has_illegal_header_byte(line) {
                return Err(FrameError::BadRequest);
            }
            parse_header_field(
                line,
                &mut has_te,
                &mut cl_values,
                &mut first_connection,
                &mut first_expect,
            )?;
        }
        line_index += 1;
        cursor = rest;
    }
    match request_line.protocol {
        RequestLineProtocol::VersionUnsupported => return Err(FrameError::VersionNotSupported),
        RequestLineProtocol::Rejected => return Err(FrameError::BadRequest),
        RequestLineProtocol::Http10 | RequestLineProtocol::OtherSupported => {}
    }
    let expect_fails = first_expect.is_some_and(|v| !v.eq_ignore_ascii_case(b"100-continue"));
    let http10 = request_line.protocol == RequestLineProtocol::Http10;
    let mut first_connection_upgrade = false;
    let connection_closes = if let Some(connection) = first_connection {
        let lower = connection.to_ascii_lowercase();
        first_connection_upgrade = bytes_contains(&lower, b"upgrade");
        tiny_http_connection_closes(http10, Some(&lower))
    } else {
        tiny_http_connection_closes(http10, None)
    };
    let connection_close = expect_fails || connection_closes;
    if (cl_values.len() >= 2 && cl_values[1..].iter().any(|v| *v != cl_values[0]))
        || (has_te && !cl_values.is_empty())
    {
        return Err(FrameError::BadRequest);
    }
    let mut first_cl = None;
    for value in &cl_values {
        if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
            return Err(FrameError::BadRequest);
        }
        let parsed = parse_decimal_u128(value).ok_or(FrameError::ContentTooLarge {
            is_head: request_line.is_head,
        })?;
        if parsed > u128::from(MAX_RELAY_CONTENT_LENGTH) {
            return Err(FrameError::ContentTooLarge {
                is_head: request_line.is_head,
            });
        }
        first_cl.get_or_insert_with(|| u64::try_from(parsed).unwrap_or(u64::MAX));
    }
    let body = if first_connection_upgrade {
        HeaderBodyMode::Upgrade
    } else if has_te {
        HeaderBodyMode::Chunked
    } else {
        match first_cl {
            Some(0) | None => HeaderBodyMode::None,
            Some(n) => HeaderBodyMode::Fixed(n),
        }
    };
    Ok(HeaderRouting {
        body,
        connection_close,
        is_head: request_line.is_head,
    })
}

fn parse_header_field<'a>(
    line: &'a [u8],
    has_te: &mut bool,
    cl_values: &mut Vec<&'a [u8]>,
    first_connection: &mut Option<&'a [u8]>,
    first_expect: &mut Option<&'a [u8]>,
) -> Result<(), FrameError> {
    let line = trim_bytes(line, |b| matches!(b, b' ' | b'\t'));
    let colon = line
        .iter()
        .position(|b| *b == b':')
        .ok_or(FrameError::BadRequest)?;
    let field = &line[..colon];
    if field.is_empty() || field.iter().any(|b| matches!(b, b' ' | b'\t')) {
        return Err(FrameError::BadRequest);
    }
    let value = trim_bytes(&line[colon + 1..], |b| {
        matches!(b, b' ' | b'\t' | b'\r' | b'\n')
    });
    if field.eq_ignore_ascii_case(b"transfer-encoding") {
        if *has_te || !value.eq_ignore_ascii_case(b"chunked") {
            return Err(FrameError::BadRequest);
        }
        *has_te = true;
    } else if field.eq_ignore_ascii_case(b"connection") && first_connection.is_none() {
        *first_connection = Some(value);
    } else if field.eq_ignore_ascii_case(b"expect") && first_expect.is_none() {
        *first_expect = Some(value);
    } else if field.eq_ignore_ascii_case(b"content-length") {
        cl_values.push(value);
    }
    Ok(())
}

#[derive(Debug)]
enum ChunkedState {
    Size { line: Vec<u8> },
    Data { remaining: usize },
    ChunkCrlf { seen_cr: bool },
    FinalCrlf { seen_cr: bool },
}

#[derive(Debug)]
struct ChunkedBody {
    head: Vec<u8>,
    body: Vec<u8>,
    is_head: bool,
    state: ChunkedState,
}

#[derive(Debug)]
enum ClientFraming {
    Headers { buf: Vec<u8> },
    FixedBody { remaining: u64 },
    Chunked(ChunkedBody),
    Passthrough,
}

fn rewritten_chunked_head(block: &[u8]) -> Vec<u8> {
    let mut head = Vec::with_capacity(block.len() + 24);
    let mut cursor = block;
    let mut first = true;
    while !cursor.is_empty() {
        let (line, rest) = match cursor.windows(2).position(|w| w == b"\r\n") {
            Some(pos) => (&cursor[..pos], &cursor[pos + 2..]),
            None => (cursor, &[][..]),
        };
        let is_te = !first
            && line.split(|b| *b == b':').next().is_some_and(|field| {
                trim_bytes(field, |b| matches!(b, b' ' | b'\t'))
                    .eq_ignore_ascii_case(b"transfer-encoding")
            });
        if !is_te {
            head.extend_from_slice(line);
            head.extend_from_slice(b"\r\n");
        }
        first = false;
        cursor = rest;
    }
    head
}

fn feed_crlf(seen_cr: &mut bool, input: &[u8]) -> Result<Option<usize>, FrameError> {
    if *seen_cr {
        if input[0] != b'\n' {
            return Err(FrameError::BadRequest);
        }
        Ok(Some(1))
    } else if input[0] != b'\r' || (input.len() >= 2 && input[1] != b'\n') {
        Err(FrameError::BadRequest)
    } else if input.len() >= 2 {
        Ok(Some(2))
    } else {
        *seen_cr = true;
        Ok(None)
    }
}

fn feed_headers(
    buf: &mut Vec<u8>,
    input: &[u8],
    out: &mut Vec<u8>,
    close_latch: &mut bool,
) -> Result<(usize, Option<ClientFraming>), FrameError> {
    let prev_len = buf.len();
    let match_start = if prev_len == 0 {
        find_double_crlf(input)
    } else {
        let tail = &buf[prev_len.saturating_sub(3)..];
        let head_n = input.len().min(3);
        let mut overlap = [0u8; 6];
        overlap[..tail.len()].copy_from_slice(tail);
        overlap[tail.len()..tail.len() + head_n].copy_from_slice(&input[..head_n]);
        let crossing =
            find_double_crlf(&overlap[..tail.len() + head_n]).map(|p| prev_len - tail.len() + p);
        let in_input = find_double_crlf(input).map(|p| prev_len + p);
        match (crossing, in_input) {
            (Some(c), Some(i)) => Some(c.min(i)),
            (a, b) => a.or(b),
        }
    };
    let Some(start) = match_start else {
        if prev_len + input.len() > MAX_RELAY_HEADER_BYTES {
            return Err(FrameError::HeaderTooLarge);
        }
        buf.extend_from_slice(input);
        return Ok((input.len(), None));
    };
    let block_end = start + 4;
    if block_end > MAX_RELAY_HEADER_BYTES {
        return Err(FrameError::HeaderTooLarge);
    }
    let input_consumed = block_end - prev_len;
    let routing = if prev_len == 0 {
        let routing = parse_header_routing(&input[..start])?;
        if matches!(routing.body, HeaderBodyMode::Chunked) {
            let head = rewritten_chunked_head(&input[..start]);
            *close_latch |= routing.connection_close;
            return Ok((
                input_consumed,
                Some(ClientFraming::Chunked(ChunkedBody {
                    head,
                    body: Vec::new(),
                    is_head: routing.is_head,
                    state: ChunkedState::Size { line: Vec::new() },
                })),
            ));
        }
        out.extend_from_slice(&input[..block_end]);
        routing
    } else {
        buf.extend_from_slice(&input[..input_consumed]);
        let routing = parse_header_routing(&buf[..start])?;
        if matches!(routing.body, HeaderBodyMode::Chunked) {
            let head = rewritten_chunked_head(&buf[..start]);
            *close_latch |= routing.connection_close;
            return Ok((
                input_consumed,
                Some(ClientFraming::Chunked(ChunkedBody {
                    head,
                    body: Vec::new(),
                    is_head: routing.is_head,
                    state: ChunkedState::Size { line: Vec::new() },
                })),
            ));
        }
        out.extend_from_slice(buf);
        routing
    };
    *close_latch |= routing.connection_close;
    let next = match routing.body {
        HeaderBodyMode::Upgrade => ClientFraming::Passthrough,
        HeaderBodyMode::Chunked => unreachable!("chunked requests are buffered above"),
        HeaderBodyMode::None => ClientFraming::Headers { buf: Vec::new() },
        HeaderBodyMode::Fixed(n) => ClientFraming::FixedBody { remaining: n },
    };
    Ok((input_consumed, Some(next)))
}

fn feed_chunk_size(line: &mut Vec<u8>, input: &[u8]) -> Result<(usize, Option<usize>), FrameError> {
    let Some(nl) = input.iter().position(|b| *b == b'\n') else {
        if line.len() + input.len() > MAX_CHUNK_SIZE_LINE {
            return Err(FrameError::BadRequest);
        }
        line.extend_from_slice(input);
        return Ok((input.len(), None));
    };
    if line.len() + nl + 1 > MAX_CHUNK_SIZE_LINE {
        return Err(FrameError::BadRequest);
    }
    let with_lf: &[u8] = if line.is_empty() {
        &input[..=nl]
    } else {
        line.extend_from_slice(&input[..=nl]);
        line.as_slice()
    };
    let size_line = with_lf[..with_lf.len() - 1]
        .strip_suffix(b"\r")
        .ok_or(FrameError::BadRequest)?;
    if has_illegal_header_byte(size_line) {
        return Err(FrameError::BadRequest);
    }
    let hex_part = trim_bytes(size_line.split(|b| *b == b';').next().unwrap_or(b""), |b| {
        matches!(b, b' ' | b'\t' | b'\r' | b'\n')
    });
    if hex_part.is_empty() || !hex_part.iter().all(u8::is_ascii_hexdigit) {
        return Err(FrameError::BadRequest);
    }
    let size = u64::from_str_radix(
        std::str::from_utf8(hex_part).map_err(|_| FrameError::BadRequest)?,
        16,
    )
    .ok()
    .and_then(|n| usize::try_from(n).ok())
    .ok_or(FrameError::BadRequest)?;
    Ok((nl + 1, Some(size)))
}

impl ClientFraming {
    fn new() -> Self {
        Self::Headers { buf: Vec::new() }
    }

    #[cfg(test)]
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(), FrameError> {
        let mut close_latch = false;
        let mut head_done = false;
        self.feed_tracked(input, out, &mut close_latch, &mut head_done)
    }

    fn feed_tracked(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        close_latch: &mut bool,
        head_done: &mut bool,
    ) -> Result<(), FrameError> {
        let mut rest = input;
        while !rest.is_empty() {
            let consumed = self.feed_slice(rest, out, close_latch, head_done)?;
            if consumed == 0 {
                break;
            }
            rest = &rest[consumed..];
        }
        Ok(())
    }

    fn feed_slice(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        close_latch: &mut bool,
        head_done: &mut bool,
    ) -> Result<usize, FrameError> {
        match self {
            ClientFraming::Headers { buf } => {
                let (n, next) = feed_headers(buf, input, out, close_latch)?;
                if let Some(next) = next {
                    *head_done = true;
                    *self = next;
                }
                Ok(n)
            }
            ClientFraming::FixedBody { remaining } => {
                let take = usize::try_from(*remaining)
                    .unwrap_or(usize::MAX)
                    .min(input.len());
                out.extend_from_slice(&input[..take]);
                *remaining -= take as u64;
                if *remaining == 0 {
                    *self = ClientFraming::Headers { buf: Vec::new() };
                }
                Ok(take)
            }
            ClientFraming::Chunked(chunked) => {
                let mut finished = false;
                let consumed = match &mut chunked.state {
                    ChunkedState::Size { line } => {
                        let (n, size) = feed_chunk_size(line, input)?;
                        if let Some(size) = size {
                            if chunked.body.len().saturating_add(size)
                                > usize::try_from(MAX_RELAY_CONTENT_LENGTH).unwrap_or(usize::MAX)
                            {
                                return Err(FrameError::ContentTooLarge {
                                    is_head: chunked.is_head,
                                });
                            }
                            chunked.state = if size == 0 {
                                ChunkedState::FinalCrlf { seen_cr: false }
                            } else {
                                ChunkedState::Data { remaining: size }
                            };
                        }
                        n
                    }
                    ChunkedState::Data { remaining } => {
                        let take = (*remaining).min(input.len());
                        chunked.body.extend_from_slice(&input[..take]);
                        *remaining -= take;
                        if *remaining == 0 {
                            chunked.state = ChunkedState::ChunkCrlf { seen_cr: false };
                        }
                        take
                    }
                    ChunkedState::ChunkCrlf { seen_cr } => {
                        let Some(n) = feed_crlf(seen_cr, input)? else {
                            return Ok(1);
                        };
                        chunked.state = ChunkedState::Size { line: Vec::new() };
                        n
                    }
                    ChunkedState::FinalCrlf { seen_cr } => {
                        let Some(n) = feed_crlf(seen_cr, input)? else {
                            return Ok(1);
                        };
                        finished = true;
                        n
                    }
                };
                if finished {
                    let head = std::mem::take(&mut chunked.head);
                    let body = std::mem::take(&mut chunked.body);
                    out.extend_from_slice(&head);
                    out.extend_from_slice(
                        format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes(),
                    );
                    out.extend_from_slice(&body);
                    *self = ClientFraming::Headers { buf: Vec::new() };
                }
                Ok(consumed)
            }
            ClientFraming::Passthrough => {
                out.extend_from_slice(input);
                Ok(input.len())
            }
        }
    }
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeLink {
    Connecting,
    Connected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseState {
    Pending,
    Received,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientDirection {
    Open,
    Ended,
    BridgeNotified,
}

struct Open {
    client: TcpStream,
    bridge: Arc<BridgeHandle>,
    key: SocketAddr,
    gate: Arc<Gate>,
    bridge_link: BridgeLink,
    up: Pending,
    down: Pending,
    client_dir: ClientDirection,
    deadline: StreamDeadline,
    request_read_deadline: Option<Instant>,
    request_read_timeout: Duration,
    response_probe: Option<Vec<u8>>,
    abort_deadlines: Vec<(u64, Instant)>,
    framing: ClientFraming,
    bridge_used: bool,
    pending_reject: Option<Vec<u8>>,
    bridge_will_close: bool,
    down_stall_deadline: Option<Instant>,
    response_state: ResponseState,
    idle_deadline: Option<Instant>,
}

#[derive(Debug)]
enum Step {
    Keep,
    ClientGone,
    BackendEnded,
    BackendBroken,
    RefuseNow(Vec<u8>),
}

impl Open {
    fn earliest_abort_at(&self) -> Option<Instant> {
        self.abort_deadlines.iter().map(|(_, at)| *at).min()
    }

    fn arm_abort(&mut self, token: u64, until: Instant) {
        self.abort_deadlines.push((token, until));
        if self.abort_deadlines.len() > MAX_ABORT_DEADLINES
            && let Some(pos) = self
                .abort_deadlines
                .iter()
                .enumerate()
                .max_by_key(|(_, (_, at))| *at)
                .map(|(i, _)| i)
        {
            self.abort_deadlines.swap_remove(pos);
        }
    }

    fn clear_abort(&mut self, token: u64) {
        self.abort_deadlines.retain(|(armed, _)| *armed != token);
    }

    fn interest(&self) -> (PollFlags, PollFlags) {
        if self.bridge_link == BridgeLink::Connecting {
            return (PollFlags::empty(), PollFlags::OUT);
        }
        let mut client = PollFlags::empty();
        let mut bridge = PollFlags::empty();
        if self.down.is_empty() {
            bridge |= PollFlags::IN;
        } else {
            client |= PollFlags::OUT;
        }
        if !self.up.is_empty() {
            bridge |= PollFlags::OUT;
        } else if self.client_dir == ClientDirection::Open {
            client |= PollFlags::IN;
        }
        (client, bridge)
    }

    fn expired(&self, clocks: Clocks) -> bool {
        self.deadline != StreamDeadline::Unbounded
            && stream_window(self.deadline, clocks) == StreamWindow::Expired
    }

    fn request_read_expired(&self, now: Instant) -> bool {
        self.request_read_deadline.is_some_and(|at| now >= at)
    }

    fn awaiting_request_bytes(&self) -> bool {
        match &self.framing {
            ClientFraming::Headers { buf } => !buf.is_empty(),
            ClientFraming::FixedBody { .. }
            | ClientFraming::Chunked(_)
            | ClientFraming::Passthrough => true,
        }
    }

    fn update_request_read_deadline(&mut self, now: Instant) {
        if !self.awaiting_request_bytes() || self.response_probe.is_none() {
            self.request_read_deadline = None;
        } else if self.request_read_deadline.is_none() {
            self.request_read_deadline =
                Some(now.checked_add(self.request_read_timeout).unwrap_or(now));
        }
    }

    fn observe_upgrade_response(&mut self, bytes: &[u8]) {
        if !matches!(self.framing, ClientFraming::Passthrough) {
            return;
        }
        let Some(mut probe) = self.response_probe.take() else {
            return;
        };
        let room = RESPONSE_PROBE_MAX.saturating_sub(probe.len());
        probe.extend_from_slice(&bytes[..bytes.len().min(room)]);
        if let Some(nl) = probe.iter().position(|b| *b == b'\n') {
            let line = trim_bytes(&probe[..nl], |b| matches!(b, b'\r' | b' ' | b'\t'));
            let status = line
                .strip_prefix(b"HTTP/1.")
                .and_then(|rest| rest.get(2..5))
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| digits.parse::<u16>().ok());
            probe.clear();
            if status.is_some_and(|code| (200..1000).contains(&code)) {
                self.request_read_deadline = None;
                return;
            }
        }
        self.response_probe = Some(probe);
    }

    fn any_deadline_expired(&self, clocks: Clocks) -> bool {
        self.expired(clocks)
            || self.request_read_expired(clocks.monotonic)
            || self
                .earliest_abort_at()
                .is_some_and(|at| clocks.monotonic >= at)
    }

    fn wake_at(&self, clocks: Clocks) -> Option<Instant> {
        let stream = match stream_window(self.deadline, clocks) {
            StreamWindow::Unbounded => None,
            StreamWindow::Remaining(left) => clocks.monotonic.checked_add(left),
            StreamWindow::Expired => (!self.down.is_empty()).then_some(clocks.monotonic),
        };
        let read = self.request_read_deadline;
        let quiet = [self.down_stall_deadline, self.idle_deadline]
            .into_iter()
            .flatten()
            .min();
        [stream, self.earliest_abort_at(), quiet, read]
            .into_iter()
            .flatten()
            .min()
    }

    fn flush_down(&mut self, clock: &mut dyn FnMut() -> Clocks) -> Result<(), Step> {
        if self.down.is_empty() {
            return Ok(());
        }
        let now = clock().monotonic;
        if self.expired(clock()) || self.down_stall_deadline.is_some_and(|at| now >= at) {
            return Err(Step::ClientGone);
        }
        let pending = self.down.pending();
        if self.down.flush(&self.client).is_err() {
            return Err(Step::ClientGone);
        }
        if self.down.is_empty() {
            self.down_stall_deadline = None;
        } else if self.down.pending() < pending || self.down_stall_deadline.is_none() {
            self.down_stall_deadline = Some(now + DOWNSTREAM_STALL_TIMEOUT);
        }
        Ok(())
    }

    fn pump_bridge_down(
        &mut self,
        scratch: &mut [u8],
        clock: &mut dyn FnMut() -> Clocks,
    ) -> Result<(), Step> {
        match self.bridge.stream().read(scratch) {
            Ok(0) => Err(Step::BackendEnded),
            Ok(_) if self.expired(clock()) => Err(Step::ClientGone),
            Ok(read) => {
                self.observe_upgrade_response(&scratch[..read]);
                self.response_state = ResponseState::Received;
                self.idle_deadline = None;
                match send(&self.client, &scratch[..read]) {
                    Ok(sent) => {
                        self.down.keep(&scratch[sent..read]);
                        self.down_stall_deadline = if self.down.is_empty() {
                            None
                        } else {
                            Some(clock().monotonic + DOWNSTREAM_STALL_TIMEOUT)
                        };
                        Ok(())
                    }
                    Err(_) => Err(Step::ClientGone),
                }
            }
            Err(e) if not_now(&e) => Ok(()),
            Err(_) => Err(Step::BackendBroken),
        }
    }

    fn read_client_input(
        &mut self,
        scratch: &mut [u8],
        clock: &mut dyn FnMut() -> Clocks,
    ) -> Result<(), Step> {
        match (&self.client).read(scratch) {
            Ok(0) => self.client_dir = ClientDirection::Ended,
            Ok(read) => {
                if matches!(&self.framing, ClientFraming::Headers { buf } if buf.is_empty()) {
                    self.response_state = ResponseState::Pending;
                    self.idle_deadline = None;
                }
                let mut framed = Vec::with_capacity(read);
                let mut head_done = false;
                let frame_result = self.framing.feed_tracked(
                    &scratch[..read],
                    &mut framed,
                    &mut self.bridge_will_close,
                    &mut head_done,
                );
                if head_done {
                    self.response_state = ResponseState::Pending;
                    self.idle_deadline = None;
                }
                if !framed.is_empty() {
                    self.bridge_used = true;
                    match send(self.bridge.stream(), &framed) {
                        Ok(sent) => self.up.keep(&framed[sent..]),
                        Err(_) => return Err(Step::BackendBroken),
                    }
                }
                if let Err(error) = frame_result {
                    let raw = error.raw_response();
                    let headers_never_forwarded = matches!(
                        self.framing,
                        ClientFraming::Headers { .. } | ClientFraming::Chunked(_)
                    );
                    if headers_never_forwarded && !self.bridge_used {
                        return Err(Step::RefuseNow(raw));
                    }
                    self.client_dir = ClientDirection::Ended;
                    if headers_never_forwarded && !self.bridge_will_close {
                        self.pending_reject = Some(raw);
                    }
                } else {
                    let now = clock().monotonic;
                    if head_done && matches!(self.framing, ClientFraming::Passthrough) {
                        self.request_read_deadline =
                            Some(now.checked_add(UPGRADE_PREP_TIMEOUT).unwrap_or(now));
                    }
                    self.update_request_read_deadline(now);
                }
            }
            Err(e) if not_now(&e) => {}
            Err(_) => return Err(Step::ClientGone),
        }
        Ok(())
    }

    fn arm_idle_deadline(&mut self, clock: &mut dyn FnMut() -> Clocks) {
        if self.down.is_empty()
            && self.up.is_empty()
            && self.response_state == ResponseState::Received
            && matches!(&self.framing, ClientFraming::Headers { buf } if buf.is_empty())
        {
            if self.idle_deadline.is_none() {
                self.idle_deadline = Some(clock().monotonic + IDLE_KEEPALIVE_TIMEOUT);
            }
        } else {
            self.idle_deadline = None;
        }
    }

    fn turn(
        &mut self,
        client_ready: bool,
        bridge_ready: bool,
        scratch: &mut [u8],
        clock: &mut dyn FnMut() -> Clocks,
    ) -> Step {
        if self.bridge_link == BridgeLink::Connecting {
            if !bridge_ready {
                return Step::Keep;
            }
            if !matches!(sockopt::socket_error(self.bridge.stream()), Ok(Ok(()))) {
                return Step::BackendBroken;
            }
            self.bridge_link = BridgeLink::Connected;
            return Step::Keep;
        }
        if self
            .earliest_abort_at()
            .is_some_and(|at| clock().monotonic >= at)
        {
            return Step::ClientGone;
        }
        if let Err(step) = self.flush_down(clock) {
            return step;
        }
        if self.down.is_empty()
            && bridge_ready
            && let Err(step) = self.pump_bridge_down(scratch, clock)
        {
            return step;
        }
        if !self.up.is_empty() && self.up.flush(self.bridge.stream()).is_err() {
            return Step::BackendBroken;
        }
        if self.up.is_empty()
            && self.client_dir == ClientDirection::Open
            && client_ready
            && let Err(step) = self.read_client_input(scratch, clock)
        {
            return step;
        }
        if self.client_dir == ClientDirection::Ended
            && self.up.is_empty()
            && shutdown_bridge_write(self.bridge.stream(), &self.gate)
        {
            self.client_dir = ClientDirection::BridgeNotified;
        }
        self.arm_idle_deadline(clock);
        Step::Keep
    }
}
fn stream_deadline_wake(deadline: StreamDeadline, clocks: Clocks) -> Option<Instant> {
    match stream_window(deadline, clocks) {
        StreamWindow::Unbounded => None,
        StreamWindow::Remaining(left) => clocks.monotonic.checked_add(left),
        StreamWindow::Expired => Some(clocks.monotonic),
    }
}

struct Tail {
    client: TcpStream,
    until: Instant,
}

struct Drain {
    bridge: Arc<BridgeHandle>,
    key: SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrantPhase {
    Scan,
    Nonce,
    LineEnd,
    AfterGrantLineStart,
    AfterGrantLineStartCr,
    AfterGrantTrailingHeader,
    AfterGrantTrailingHeaderCr,
    Done,
}

struct UpgradeGrantFilter {
    nonce: [u8; GRANT_NONCE_LEN],
    phase: GrantPhase,
    hold: Vec<u8>,
    pos: usize,
}

impl UpgradeGrantFilter {
    fn new(nonce: &str) -> Self {
        let mut bytes = [0_u8; GRANT_NONCE_LEN];
        bytes.copy_from_slice(nonce.as_bytes());
        Self {
            nonce: bytes,
            phase: GrantPhase::Scan,
            hold: Vec::new(),
            pos: 0,
        }
    }

    fn complete(&self) -> bool {
        self.phase == GrantPhase::Done
    }

    fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        for &byte in chunk {
            self.byte(byte, &mut out);
        }
        out
    }

    fn byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        match self.phase {
            GrantPhase::Done => out.push(byte),
            GrantPhase::Scan => self.scan_byte(byte, out),
            GrantPhase::Nonce => self.nonce_byte(byte, out),
            GrantPhase::LineEnd => self.line_end_byte(byte, out),
            _ => self.after_grant_byte(byte, out),
        }
    }

    fn marker_matches(wanted: u8, got: u8) -> bool {
        if wanted.is_ascii_alphabetic() {
            wanted.eq_ignore_ascii_case(&got)
        } else {
            wanted == got
        }
    }

    fn scan_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        if self.pos < GRANT_MARKER.len() && Self::marker_matches(GRANT_MARKER[self.pos], byte) {
            self.hold.push(byte);
            self.pos += 1;
            if self.pos == GRANT_MARKER.len() {
                out.extend_from_slice(&self.hold[..2]);
                self.hold.drain(..2);
                self.phase = GrantPhase::Nonce;
                self.pos = 0;
            }
            return;
        }
        self.reject_candidate(byte, out);
    }

    fn nonce_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        if self.pos < GRANT_NONCE_LEN && byte == self.nonce[self.pos] {
            self.hold.push(byte);
            self.pos += 1;
            if self.pos == GRANT_NONCE_LEN {
                self.phase = GrantPhase::LineEnd;
                self.pos = 0;
            }
            return;
        }
        self.reject_candidate(byte, out);
    }

    fn line_end_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        match self.pos {
            0 if byte == b'\r' => {
                self.hold.push(byte);
                self.pos = 1;
            }
            1 if byte == b'\n' => {
                self.hold.clear();
                self.phase = GrantPhase::AfterGrantLineStart;
                self.pos = 0;
            }
            _ => self.reject_candidate(byte, out),
        }
    }

    fn reject_candidate(&mut self, byte: u8, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.hold);
        self.hold.clear();
        self.pos = 0;
        self.phase = GrantPhase::Scan;
        if byte == GRANT_MARKER[0] {
            self.hold.push(byte);
            self.pos = 1;
        } else {
            out.push(byte);
        }
    }

    fn after_grant_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        out.push(byte);
        self.phase = match (self.phase, byte) {
            (GrantPhase::AfterGrantLineStart, b'\r') => GrantPhase::AfterGrantLineStartCr,
            (GrantPhase::AfterGrantLineStartCr, b'\n') => GrantPhase::Done,
            (GrantPhase::AfterGrantTrailingHeader, b'\r') => GrantPhase::AfterGrantTrailingHeaderCr,
            (GrantPhase::AfterGrantTrailingHeaderCr, b'\n') => GrantPhase::AfterGrantLineStart,
            _ => GrantPhase::AfterGrantTrailingHeader,
        };
    }
}

struct SentinelFilter {
    sentinel: Vec<u8>,
    matched: usize,
    complete: bool,
}

impl SentinelFilter {
    fn new(sentinel: &str) -> Self {
        debug_assert_eq!(sentinel.len(), CLOSE_SENTINEL_LEN);
        Self {
            sentinel: sentinel.as_bytes().to_vec(),
            matched: 0,
            complete: false,
        }
    }

    fn complete(&self) -> bool {
        self.complete
    }

    fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        for &byte in chunk {
            if self.complete {
                break;
            }
            if byte == self.sentinel[self.matched] {
                self.matched += 1;
                if self.matched == self.sentinel.len() {
                    self.complete = true;
                    self.matched = 0;
                }
                continue;
            }
            out.extend_from_slice(&self.sentinel[..self.matched]);
            self.matched = 0;
            if byte == self.sentinel[0] {
                self.matched = 1;
            } else {
                out.push(byte);
            }
        }
        out
    }
}

struct Closing {
    open: Open,
    filter: SentinelFilter,
    deadline: Instant,
}

fn closing_deadline_passed(closing: &Closing) -> bool {
    Clocks::now().monotonic >= closing.deadline || closing.open.expired(Clocks::now())
}

struct Upgrading {
    open: Open,
    filter: UpgradeGrantFilter,
    done: mpsc::Sender<UpgradeOutcome>,
    started: Instant,
}

impl Upgrading {
    fn handshake_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= UPGRADE_HANDSHAKE_TIMEOUT
    }

    fn expired_reason(&self, clocks: Clocks) -> Option<UpgradeRefused> {
        if self.handshake_expired(clocks.monotonic) {
            Some(UpgradeRefused::Missing)
        } else if self.open.any_deadline_expired(clocks) {
            Some(UpgradeRefused::Severed)
        } else {
            None
        }
    }
}

enum Connection {
    Open(Open),
    Upgrading(Upgrading),
    Tail(Tail),
    Drain(Drain),
    Closing(Closing),
    Rejecting(Rejecting),
}

struct Rejecting {
    client: TcpStream,
    gate: Arc<Gate>,
    down: Pending,
    deadline: Instant,
    stream_deadline: StreamDeadline,
}

#[derive(Debug, Clone, Copy)]
enum Source {
    Wake,
    Listener,
    Client(u64),
    Bridge(u64),
}

struct Sources {
    random: std::fs::File,
}

impl Sources {
    fn probe() -> Option<Self> {
        let mut sources = Self {
            random: std::fs::File::open("/dev/urandom").ok()?,
        };
        let address = sources.draw().ok()?;
        rustix::net::bind(&socket().ok()?, &SocketAddrV4::new(address, 0)).ok()?;
        Some(sources)
    }

    fn draw(&mut self) -> io::Result<Ipv4Addr> {
        let mut drawn = [0u8; 3];
        self.random.read_exact(&mut drawn)?;
        Ok(Ipv4Addr::new(127, 1 + drawn[0] % 254, drawn[1], drawn[2]))
    }
}

struct Relay {
    listener: Option<TcpListener>,
    backend: SocketAddr,
    sources: Option<Sources>,
    woken: UnixStream,
    door: Arc<Door>,
    peers: Arc<PeerTable>,
    connections: HashMap<u64, Connection>,
    next: u64,
    scratch: Box<[u8]>,
    accept_after: Option<Instant>,
    said_paused: bool,
    stopping: Option<Stopping>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.peers.clear();
        for (_, connection) in self.connections.drain() {
            match connection {
                Connection::Open(open)
                | Connection::Upgrading(Upgrading { open, .. })
                | Connection::Closing(Closing { open, .. }) => {
                    drop(open.bridge);
                    open.gate.sever();
                }
                Connection::Rejecting(r) => r.gate.sever(),
                Connection::Tail(_) => {}
                Connection::Drain(d) => drop(d.bridge),
            }
        }
    }
}

fn register_conn<'a>(
    id: u64,
    conn: &'a Connection,
    clocks: Clocks,
    sources: &mut Vec<Source>,
    fds: &mut Vec<PollFd<'a>>,
    sooner: &mut impl FnMut(Instant),
) -> usize {
    let mut push = |src: Source, sock: &'a TcpStream, flags: PollFlags| {
        sources.push(src);
        fds.push(PollFd::new(sock, flags));
    };
    let mut opt = |at: Option<Instant>| {
        if let Some(at) = at {
            sooner(at);
        }
    };
    match conn {
        Connection::Open(open) => {
            opt(open.wake_at(clocks));
            let (client, bridge) = open.interest();
            if !client.is_empty() {
                push(Source::Client(id), &open.client, client);
            }
            if !bridge.is_empty() {
                push(Source::Bridge(id), open.bridge.stream(), bridge);
            }
            usize::from(open.bridge_link == BridgeLink::Connecting)
        }
        Connection::Upgrading(up) => {
            opt(up.open.wake_at(clocks));
            opt(stream_deadline_wake(up.open.deadline, clocks));
            opt(Some(up.started + UPGRADE_HANDSHAKE_TIMEOUT));
            let flags = if up.open.down.is_empty() {
                PollFlags::IN
            } else {
                PollFlags::OUT | PollFlags::IN
            };
            push(Source::Client(id), &up.open.client, flags);
            if up.open.down.is_empty() {
                push(Source::Bridge(id), up.open.bridge.stream(), PollFlags::IN);
            }
            0
        }
        Connection::Closing(c) => {
            opt(c.open.wake_at(clocks));
            opt(stream_deadline_wake(c.open.deadline, clocks));
            opt(Some(c.deadline));
            if !c.open.down.is_empty() {
                push(Source::Client(id), &c.open.client, PollFlags::OUT);
            }
            if c.open.down.is_empty() && !c.filter.complete() {
                push(Source::Bridge(id), c.open.bridge.stream(), PollFlags::IN);
            }
            0
        }
        Connection::Rejecting(r) => {
            opt(Some(r.deadline));
            opt(stream_deadline_wake(r.stream_deadline, clocks));
            push(Source::Client(id), &r.client, PollFlags::OUT);
            0
        }
        Connection::Tail(t) => {
            opt(Some(t.until));
            push(Source::Client(id), &t.client, PollFlags::IN);
            0
        }
        Connection::Drain(d) => {
            push(Source::Bridge(id), d.bridge.stream(), PollFlags::IN);
            0
        }
    }
}

impl Relay {
    fn run(mut self) -> io::Result<()> {
        let mut wait_sources: Vec<Source> = Vec::new();
        let mut ready: Vec<Source> = Vec::new();
        let mut turns: Vec<(u64, bool, bool)> = Vec::new();
        loop {
            if self.stopping.is_none()
                && let Some(&halt) = self.door.halt.get()
            {
                self.stop(Instant::now(), halt);
            }
            if let Some(stopping) = self.stopping
                && (self.connections.is_empty() || stopping.until() <= Instant::now())
            {
                return Ok(());
            }
            self.wait(&mut wait_sources, &mut ready)?;
            let now = Instant::now();
            let mut accept = false;
            turns.clear();
            for source in ready.drain(..) {
                match source {
                    Source::Wake => {
                        while matches!((&self.woken).read(&mut self.scratch), Ok(r) if r > 0) {}
                    }
                    Source::Listener => accept = true,
                    Source::Client(id) => turns.push((id, true, false)),
                    Source::Bridge(id) => match turns.last_mut() {
                        Some(turn) if turn.0 == id => turn.2 = true,
                        _ => turns.push((id, false, true)),
                    },
                }
            }
            let asks = std::mem::take(&mut *lock(&self.door.asks));
            for (id, ask) in asks {
                self.asked(id, ask, now);
            }
            for &(id, client_ready, bridge_ready) in &turns {
                self.turn(id, client_ready, bridge_ready, now);
            }
            self.expire(now);
            if accept {
                self.accept(now)?;
            }
        }
    }

    fn stop(&mut self, now: Instant, halt: Halt) {
        self.listener = None;
        let stopping = match halt {
            Halt::Stop => Stopping::Stop(now + STOP_GRACE),
            Halt::Drain(grace) => Stopping::Drain(now + grace),
        };
        let _ = self.door.until.set(stopping.until());
        self.stopping = Some(stopping);
        let ids: Vec<u64> = self.connections.keys().copied().collect();
        for &id in &ids {
            if matches!(self.connections.get(&id), Some(Connection::Upgrading(_)))
                && let Some(Connection::Upgrading(up)) = self.connections.remove(&id)
            {
                self.upgrade_fail(up, UpgradeRefused::Draining);
            }
        }
        for id in ids {
            if let Some(Connection::Open(open)) = self.connections.get_mut(&id)
                && open.client_dir == ClientDirection::Open
            {
                open.client_dir = ClientDirection::Ended;
            }
            self.turn(id, false, false, now);
        }
    }

    fn wait(&self, sources: &mut Vec<Source>, ready: &mut Vec<Source>) -> io::Result<()> {
        let clocks = Clocks::now();
        let now = clocks.monotonic;
        sources.clear();
        ready.clear();
        sources.push(Source::Wake);
        let mut fds = Vec::with_capacity(self.connections.len() * 2 + 2);
        fds.push(PollFd::new(&self.woken, PollFlags::IN));
        let mut connecting = 0;
        let paused = self.accept_after.filter(|a| *a > now);
        let mut deadline = match (paused, self.stopping.map(Stopping::until)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let mut sooner = |at: Instant| {
            deadline = Some(deadline.map_or(at, |s| s.min(at)));
        };
        for (&id, conn) in &self.connections {
            connecting += register_conn(id, conn, clocks, sources, &mut fds, &mut sooner);
        }
        if let Some(listener) = &self.listener
            && paused.is_none()
            && connecting < CONNECTING_MAX
        {
            sources.push(Source::Listener);
            fds.push(PollFd::new(listener, PollFlags::IN));
        }
        let timeout = deadline
            .map(|at| Timespec::try_from(at.saturating_duration_since(now)))
            .transpose()
            .map_err(|_| io::Error::other("a deadline too far away"))?;
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {}
            Err(Errno::INTR) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        ready.extend(
            fds.iter()
                .zip(sources.iter().copied())
                .filter(|(fd, _)| !fd.revents().is_empty())
                .map(|(_, s)| s),
        );
        Ok(())
    }

    fn accept(&mut self, now: Instant) -> io::Result<()> {
        self.accept_after = None;
        for _ in 0..ACCEPT_BATCH {
            let Some(listener) = &self.listener else {
                break;
            };
            let paused = match listener.accept() {
                Ok((client, peer)) => match self.admit(client, peer, now) {
                    Ok(()) => {
                        self.said_paused = false;
                        continue;
                    }
                    Err(e) => e,
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                Err(e) if exhausted(&e) => e,
                Err(e) => return Err(e),
            };
            if !std::mem::replace(&mut self.said_paused, true) {
                eprintln!("serve: accepting paused: {paused}");
            }
            self.accept_after = Some(now + ACCEPT_PAUSE);
            break;
        }
        Ok(())
    }

    fn admit(&mut self, client: TcpStream, peer: SocketAddr, now: Instant) -> io::Result<()> {
        let same_peer = lock(&self.peers.clients)
            .values()
            .filter(|c| c.peer.ip() == peer.ip())
            .count();
        if !admit_within_caps(self.connections.len(), same_peer) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "relay connection cap reached",
            ));
        }
        client.set_nonblocking(true)?;
        let _ = client.set_nodelay(true);
        let source = self.sources.as_mut().map(Sources::draw).transpose()?;
        let (bridge_stream, connected) = bridge_to(self.backend, source)?;
        let _ = bridge_stream.set_nodelay(true);
        let key = bridge_stream.local_addr()?;
        let bridge_eof = Arc::new(AtomicBool::new(false));
        let bridge = Arc::new(BridgeHandle::new(bridge_stream, Arc::clone(&bridge_eof)));
        let id = self.id();
        let gate = Arc::new(Gate::with_bridge(Arc::downgrade(&bridge), bridge_eof));
        self.peers.insert(
            key,
            Client {
                peer,
                abort: TransportAbort {
                    connection: id,
                    gate: Arc::clone(&gate),
                    door: Arc::clone(&self.door),
                },
            },
        );
        self.connections.insert(
            id,
            Connection::Open(Open {
                client,
                bridge,
                key,
                gate,
                bridge_link: if connected {
                    BridgeLink::Connected
                } else {
                    BridgeLink::Connecting
                },
                up: Pending::default(),
                down: Pending::default(),
                client_dir: ClientDirection::Open,
                deadline: StreamDeadline::Unbounded,
                request_read_deadline: Some(now.checked_add(REQUEST_READ_TIMEOUT).unwrap_or(now)),
                request_read_timeout: REQUEST_READ_TIMEOUT,
                response_probe: Some(Vec::new()),
                abort_deadlines: Vec::new(),
                framing: ClientFraming::new(),
                bridge_used: false,
                pending_reject: None,
                bridge_will_close: false,
                down_stall_deadline: None,
                response_state: ResponseState::Pending,
                idle_deadline: None,
            }),
        );
        Ok(())
    }

    fn id(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        id
    }

    fn turn(&mut self, id: u64, client_ready: bool, bridge_ready: bool, now: Instant) {
        let Some(connection) = self.connections.remove(&id) else {
            return;
        };
        let next = match connection {
            Connection::Open(open) => self.step(open, client_ready, bridge_ready, now),
            Connection::Upgrading(up) => {
                self.upgrading_turn_with_clock(up, client_ready, bridge_ready, &mut Clocks::now)
            }
            Connection::Tail(tail) => self.tail(tail, now),
            Connection::Drain(drain) => self.drain(drain),
            Connection::Closing(c) => self.closing_turn(c, client_ready, bridge_ready, now),
            Connection::Rejecting(r) => self.rejecting_turn(r, client_ready, now),
        };
        if let Some(next) = next {
            self.connections.insert(id, next);
        }
    }

    fn step(
        &mut self,
        mut open: Open,
        client_ready: bool,
        bridge_ready: bool,
        now: Instant,
    ) -> Option<Connection> {
        match open.turn(
            client_ready,
            bridge_ready,
            &mut self.scratch,
            &mut Clocks::now,
        ) {
            Step::Keep => Some(Connection::Open(open)),
            Step::ClientGone => self.client_gone(open),
            Step::BackendEnded => {
                if let Some(raw) = open.pending_reject.take() {
                    self.start_reject(open, &raw, now)
                } else {
                    self.peers.remove(&open.key);
                    drop(open.bridge);
                    self.ended(open.client, &open.gate, now)
                }
            }
            Step::BackendBroken => {
                self.peers.remove(&open.key);
                drop(open.bridge);
                fail_client(open.client, &open.gate)
            }
            Step::RefuseNow(raw) => self.start_reject(open, &raw, now),
        }
    }

    fn start_reject(&mut self, open: Open, raw: &[u8], now: Instant) -> Option<Connection> {
        self.peers.remove(&open.key);
        let stream_deadline = open.deadline;
        let expired = open.expired(Clocks::now());
        drop(open.bridge);
        if expired {
            return fail_client(open.client, &open.gate);
        }
        match send(&open.client, raw) {
            Ok(sent) if sent == raw.len() => self.ended(open.client, &open.gate, now),
            Ok(sent) => {
                let mut down = Pending::default();
                down.keep(&raw[sent..]);
                Some(Connection::Rejecting(Rejecting {
                    client: open.client,
                    gate: open.gate,
                    down,
                    deadline: now + RELAY_REJECT_DEADLINE,
                    stream_deadline,
                }))
            }
            Err(_) => fail_client(open.client, &open.gate),
        }
    }

    fn rejecting_turn(
        &mut self,
        mut r: Rejecting,
        client_ready: bool,
        now: Instant,
    ) -> Option<Connection> {
        let expired = now >= r.deadline
            || stream_window(r.stream_deadline, Clocks::now()) == StreamWindow::Expired;
        if expired || (client_ready && !r.down.is_empty() && r.down.flush(&r.client).is_err()) {
            return fail_client(r.client, &r.gate);
        }
        if r.down.is_empty() {
            return self.ended(r.client, &r.gate, now);
        }
        Some(Connection::Rejecting(r))
    }

    fn client_gone(&mut self, open: Open) -> Option<Connection> {
        reset(open.client);
        if open.bridge_link != BridgeLink::Connecting
            && (open.client_dir == ClientDirection::BridgeNotified
                || shutdown_bridge_write(open.bridge.stream(), &open.gate))
        {
            open.gate.sever();
            Some(Connection::Drain(Drain {
                bridge: open.bridge,
                key: open.key,
            }))
        } else {
            self.peers.remove(&open.key);
            drop(open.bridge);
            open.gate.sever();
            None
        }
    }

    fn drain_and_end(&mut self, mut open: Open, now: Instant) -> Option<Connection> {
        if open.client_dir != ClientDirection::BridgeNotified
            && !shutdown_bridge_write(open.bridge.stream(), &open.gate)
        {
            self.peers.remove(&open.key);
            drop(open.bridge);
            return self.ended(open.client, &open.gate, now);
        }
        open.client_dir = ClientDirection::BridgeNotified;
        let drained = self.id();
        self.connections.insert(
            drained,
            Connection::Drain(Drain {
                bridge: open.bridge,
                key: open.key,
            }),
        );
        self.ended(open.client, &open.gate, now)
    }

    fn ended(&mut self, client: TcpStream, gate: &Gate, now: Instant) -> Option<Connection> {
        let _ = client.shutdown(Shutdown::Write);
        gate.sever();
        self.tail(
            Tail {
                client,
                until: now + LINGER,
            },
            now,
        )
    }

    fn tail(&mut self, tail: Tail, now: Instant) -> Option<Connection> {
        if matches!(self.stopping, Some(Stopping::Stop(_))) || tail.until <= now {
            return None;
        }
        match (&tail.client).read(&mut self.scratch) {
            Ok(0) => None,
            Ok(_) => Some(Connection::Tail(tail)),
            Err(e) if not_now(&e) => Some(Connection::Tail(tail)),
            Err(_) => None,
        }
    }

    fn drain(&mut self, drain: Drain) -> Option<Connection> {
        match drain.bridge.stream().read(&mut self.scratch) {
            Ok(r) if r > 0 => Some(Connection::Drain(drain)),
            Err(e) if not_now(&e) => Some(Connection::Drain(drain)),
            Ok(_) | Err(_) => {
                self.peers.remove(&drain.key);
                None
            }
        }
    }

    fn asked(&mut self, id: u64, ask: Ask, now: Instant) {
        match ask {
            Ask::BeginUpgrade { nonce, begin, done } => {
                self.begin_upgrade(id, &nonce, &begin, done);
                return;
            }
            Ask::BeginTerminalClose {
                sentinel,
                deadline,
                ack,
            } => {
                self.begin_terminal_close(id, &sentinel, deadline, &ack);
                return;
            }
            _ => {}
        }
        let Some(connection) = self.connections.remove(&id) else {
            return;
        };
        let next = match (ask, connection) {
            (Ask::Bound(deadline), Connection::Open(mut open)) => {
                if open.deadline == StreamDeadline::Unbounded {
                    open.deadline = deadline;
                    open.gate.reach(Reached::Bound);
                    Some(Connection::Open(open))
                } else {
                    self.client_gone(open)
                }
            }
            (Ask::Abort, Connection::Open(open)) => self.client_gone(open),
            (Ask::Abort, Connection::Tail(tail)) => {
                reset(tail.client);
                None
            }
            (Ask::Abort, Connection::Rejecting(r)) => fail_client(r.client, &r.gate),
            (Ask::Finish(last), Connection::Open(open)) => self.finish(open, last, now),
            (Ask::AbortAt { token, until }, Connection::Open(mut open)) => {
                if until <= Clocks::now().monotonic {
                    self.client_gone(open)
                } else {
                    open.arm_abort(token, until);
                    Some(Connection::Open(open))
                }
            }
            (
                Ask::ClearAbortAt { token },
                mut conn @ (Connection::Open(_) | Connection::Upgrading(_)),
            ) => {
                match &mut conn {
                    Connection::Open(o) | Connection::Upgrading(Upgrading { open: o, .. }) => {
                        o.clear_abort(token);
                    }
                    _ => unreachable!(),
                }
                Some(conn)
            }
            (Ask::Bound(deadline), Connection::Upgrading(mut up)) => {
                if up.open.deadline == StreamDeadline::Unbounded {
                    up.open.deadline = deadline;
                    up.open.gate.reach(Reached::Bound);
                }
                Some(Connection::Upgrading(up))
            }
            (Ask::AbortAt { token, until }, Connection::Upgrading(mut up)) => {
                if until <= Clocks::now().monotonic {
                    self.upgrade_fail(up, UpgradeRefused::Severed)
                } else {
                    up.open.arm_abort(token, until);
                    Some(Connection::Upgrading(up))
                }
            }
            (Ask::Abort, Connection::Upgrading(up)) => {
                self.upgrade_fail(up, UpgradeRefused::Severed)
            }
            (_, conn) => Some(conn),
        };
        if let Some(next) = next {
            self.connections.insert(id, next);
        }
    }

    fn begin_upgrade(
        &mut self,
        id: u64,
        nonce: &str,
        begin_tx: &mpsc::Sender<Result<(), UpgradeRefused>>,
        done_tx: mpsc::Sender<UpgradeOutcome>,
    ) {
        let Some(connection) = self.connections.remove(&id) else {
            let _ = begin_tx.send(Err(UpgradeRefused::Missing));
            let _ = done_tx.send(UpgradeOutcome::Refused(UpgradeRefused::Missing));
            return;
        };
        let reason = if self.door.halt.get().is_some() {
            Some(UpgradeRefused::Draining)
        } else if matches!(&connection, Connection::Open(o) if !o.gate.severed()) {
            None
        } else {
            Some(UpgradeRefused::Severed)
        };
        if let Some(reason) = reason {
            self.connections.insert(id, connection);
            let _ = begin_tx.send(Err(reason));
            return;
        }
        let Connection::Open(open) = connection else {
            unreachable!("checked Open above");
        };
        self.connections.insert(
            id,
            Connection::Upgrading(Upgrading {
                open,
                filter: UpgradeGrantFilter::new(nonce),
                done: done_tx,
                started: Instant::now(),
            }),
        );
        let _ = begin_tx.send(Ok(()));
    }

    fn begin_terminal_close(
        &mut self,
        id: u64,
        sentinel: &str,
        deadline: Instant,
        ack_tx: &mpsc::Sender<Result<(), ()>>,
    ) {
        let mut open = match self.connections.remove(&id) {
            Some(Connection::Open(open)) if !open.gate.severed() => open,
            Some(other) => {
                self.connections.insert(id, other);
                let _ = ack_tx.send(Err(()));
                return;
            }
            None => {
                let _ = ack_tx.send(Err(()));
                return;
            }
        };
        self.peers.remove(&open.key);
        if open.client_dir == ClientDirection::Open {
            open.client_dir = ClientDirection::Ended;
        }
        open.up = Pending::default();
        if open.client_dir != ClientDirection::BridgeNotified
            && !shutdown_bridge_write(open.bridge.stream(), &open.gate)
        {
            let _ = self.client_gone(open);
            let _ = ack_tx.send(Err(()));
            return;
        }
        open.client_dir = ClientDirection::BridgeNotified;
        open.abort_deadlines.clear();
        self.connections.insert(
            id,
            Connection::Closing(Closing {
                open,
                filter: SentinelFilter::new(sentinel),
                deadline,
            }),
        );
        let _ = ack_tx.send(Ok(()));
    }

    fn closing_turn(
        &mut self,
        mut closing: Closing,
        _client_ready: bool,
        bridge_ready: bool,
        _now: Instant,
    ) -> Option<Connection> {
        let flush_down = |c: &mut Closing| {
            c.open.down.is_empty()
                || (!closing_deadline_passed(c) && c.open.down.flush(&c.open.client).is_ok())
        };
        if !flush_down(&mut closing) {
            return self.client_gone(closing.open);
        }
        if closing.open.down.is_empty() && !closing.filter.complete() && bridge_ready {
            match closing.open.bridge.stream().read(&mut self.scratch) {
                Err(e) if not_now(&e) => {}
                Ok(0) | Err(_) => return self.client_gone(closing.open),
                Ok(read) => {
                    let filtered = closing.filter.feed(&self.scratch[..read]);
                    if closing_deadline_passed(&closing) {
                        return self.client_gone(closing.open);
                    }
                    match send(&closing.open.client, &filtered) {
                        Ok(sent) => closing.open.down.keep(&filtered[sent..]),
                        Err(_) => return self.client_gone(closing.open),
                    }
                }
            }
        }
        if !flush_down(&mut closing) || closing_deadline_passed(&closing) {
            return self.client_gone(closing.open);
        }
        if closing.filter.complete() && closing.open.down.is_empty() {
            return self.drain_and_end(closing.open, Clocks::now().monotonic);
        }
        Some(Connection::Closing(closing))
    }

    fn upgrading_turn_with_clock(
        &mut self,
        mut up: Upgrading,
        client_ready: bool,
        bridge_ready: bool,
        clock: &mut impl FnMut() -> Clocks,
    ) -> Option<Connection> {
        let step = (|| -> Result<(), UpgradeRefused> {
            let check = |up: &Upgrading, clock: &mut dyn FnMut() -> Clocks| {
                up.expired_reason(clock()).map_or(Ok(()), Err)
            };
            let flush = |up: &mut Upgrading, clock: &mut dyn FnMut() -> Clocks| {
                if !up.open.down.is_empty() {
                    check(up, clock)?;
                    up.open
                        .down
                        .flush(&up.open.client)
                        .map_err(|_| UpgradeRefused::Severed)?;
                }
                Ok(())
            };
            check(&up, clock)?;
            flush(&mut up, clock)?;
            if client_ready {
                if !matches!(sockopt::socket_error(&up.open.client), Ok(Ok(()))) {
                    return Err(UpgradeRefused::Severed);
                }
                loop {
                    let want = (MAX_UPGRADE_TAIL.saturating_sub(up.open.up.pending()) + 1)
                        .min(self.scratch.len());
                    match up.open.client.read(&mut self.scratch[..want]) {
                        Ok(0) => return Err(UpgradeRefused::Severed),
                        Ok(n) if up.open.up.pending().saturating_add(n) > MAX_UPGRADE_TAIL => {
                            return Err(UpgradeRefused::Severed);
                        }
                        Ok(n) => up.open.up.keep(&self.scratch[..n]),
                        Err(e) if not_now(&e) => break,
                        Err(_) => return Err(UpgradeRefused::Severed),
                    }
                }
            }
            if up.open.down.is_empty() && bridge_ready {
                match up.open.bridge.stream().read(&mut self.scratch) {
                    Ok(0) => return Err(UpgradeRefused::Missing),
                    Ok(read) => {
                        let filtered = up.filter.feed(&self.scratch[..read]);
                        check(&up, clock)?;
                        match send(&up.open.client, &filtered) {
                            Ok(sent) => up.open.down.keep(&filtered[sent..]),
                            Err(_) => return Err(UpgradeRefused::Severed),
                        }
                    }
                    Err(e) if not_now(&e) => {}
                    Err(_) => return Err(UpgradeRefused::Missing),
                }
            }
            flush(&mut up, clock)?;
            check(&up, clock)
        })();
        if let Err(reason) = step {
            return self.upgrade_fail(up, reason);
        }
        if up.filter.complete() && up.open.down.is_empty() {
            return self.upgrade_grant(up);
        }
        Some(Connection::Upgrading(up))
    }

    fn upgrade_grant(&mut self, up: Upgrading) -> Option<Connection> {
        let mut open = up.open;
        open.request_read_deadline = None;
        let Open {
            client,
            up: pending_up,
            bridge,
            key,
            ..
        } = open;
        let _ = bridge.stream().shutdown(Shutdown::Write);
        drop(bridge);
        self.peers.remove(&key);
        let trailing = pending_up.bytes[pending_up.sent..].to_vec();
        match up
            .done
            .send(UpgradeOutcome::Granted(UpgradeLease { client, trailing }))
        {
            Err(mpsc::SendError(UpgradeOutcome::Granted(lease))) => {
                reset(lease.client);
                None
            }
            Ok(()) | Err(mpsc::SendError(_)) => None,
        }
    }

    fn upgrade_fail(&mut self, up: Upgrading, reason: UpgradeRefused) -> Option<Connection> {
        reset(up.open.client);
        drop(up.open.bridge);
        up.open.gate.sever();
        self.peers.remove(&up.open.key);
        let _ = up.done.send(UpgradeOutcome::Refused(reason));
        None
    }

    fn finish(&mut self, open: Open, last: &[u8], now: Instant) -> Option<Connection> {
        let in_order = open.bridge_link == BridgeLink::Connected
            && open.down.is_empty()
            && !unread(open.bridge.stream(), &mut self.scratch)
            && matches!(send(&open.client, last), Ok(sent) if sent == last.len());
        if !in_order {
            return self.client_gone(open);
        }
        self.drain_and_end(open, now)
    }

    fn expire(&mut self, now: Instant) {
        let late: Vec<u64> = self
            .connections
            .iter()
            .filter(|(_, conn)| match conn {
                Connection::Open(o) => {
                    o.earliest_abort_at().is_some_and(|at| now >= at)
                        || o.request_read_expired(now)
                        || o.down_stall_deadline.is_some_and(|at| now >= at)
                        || o.idle_deadline.is_some_and(|at| now >= at)
                        || (!o.down.is_empty() && o.expired(Clocks::now()))
                }
                Connection::Upgrading(u) => {
                    u.open.earliest_abort_at().is_some_and(|at| now >= at)
                        || u.open.request_read_expired(now)
                        || u.open.expired(Clocks::now())
                        || u.handshake_expired(now)
                }
                Connection::Tail(t) => t.until <= now,
                Connection::Closing(c) => c.deadline <= now || c.open.expired(Clocks::now()),
                Connection::Rejecting(r) => {
                    r.deadline <= now
                        || stream_window(r.stream_deadline, Clocks::now()) == StreamWindow::Expired
                }
                Connection::Drain(_) => false,
            })
            .map(|(&id, _)| id)
            .collect();
        for id in late {
            let next = match self.connections.remove(&id) {
                Some(Connection::Open(o)) if o.request_read_expired(now) => {
                    self.peers.remove(&o.key);
                    drop(o.bridge);
                    fail_client(o.client, &o.gate)
                }
                Some(Connection::Open(o)) => self.client_gone(o),
                Some(Connection::Upgrading(u)) => {
                    let reason = u
                        .expired_reason(Clocks::now())
                        .unwrap_or(UpgradeRefused::Severed);
                    self.upgrade_fail(u, reason);
                    None
                }
                Some(Connection::Closing(c)) => self.client_gone(c.open),
                Some(Connection::Rejecting(r)) => fail_client(r.client, &r.gate),
                Some(Connection::Tail(_)) | None => None,
                Some(d @ Connection::Drain(_)) => Some(d),
            };
            if let Some(next) = next {
                self.connections.insert(id, next);
            }
        }
    }
}

fn unread(mut bridge: &TcpStream, scratch: &mut [u8]) -> bool {
    match bridge.read(scratch) {
        Ok(0) => false,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
        Ok(_) | Err(_) => true,
    }
}

fn exhausted(error: &io::Error) -> bool {
    matches!(
        Errno::from_io_error(error),
        Some(Errno::MFILE | Errno::NFILE | Errno::NOBUFS | Errno::NOMEM)
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn socket() -> io::Result<OwnedFd> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType};
    Ok(rustix::net::socket_with(
        AddressFamily::INET,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn socket() -> io::Result<OwnedFd> {
    use rustix::net::{AddressFamily, SocketType};
    let s = rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&s, rustix::io::FdFlags::CLOEXEC)?;
    rustix::io::ioctl_fionbio(&s, true)?;
    Ok(s)
}

fn bridge_to(backend: SocketAddr, source: Option<Ipv4Addr>) -> io::Result<(TcpStream, bool)> {
    let s = socket()?;
    if let Some(src) = source {
        rustix::net::bind(&s, &SocketAddrV4::new(src, 0))?;
    }
    let connected = match rustix::net::connect(&s, &backend) {
        Ok(()) => true,
        Err(Errno::INPROGRESS) => false,
        Err(e) => return Err(e.into()),
    };
    Ok((TcpStream::from(s), connected))
}

#[cfg(test)]
mod tests;
