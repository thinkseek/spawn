//! A small synchronous HTTP/1.1 server over `std::net`, just what the
//! gateway's five routes need: the request target exactly as sent (never
//! decoded), every header with its repeats, a body read only when the
//! handler asks for it and never past its `Content-Length`, and responses
//! that always carry a `Content-Length` (a file body is streamed, never
//! buffered).
//!
//! Not `tiny_http`: when a request with a large declared `Content-Length` is
//! answered unread, its reader's drop allocates the whole remainder at once
//! (an attacker's 2^40 bytes abort the process), and a malformed
//! `Content-Length` is silently taken for no body. Here a request the
//! handler did not read to its end closes the connection, and the
//! `Content-Length` is the handler's to judge.
//!
//! A drain ([`crate::http::Server::drain`], SIGTERM) stops the accept loop
//! within `ACCEPT_LOOK` (250 ms), so its listener is closed: under socket
//! activation that is this process's copy only, and systemd's keeps the
//! queue, so a node that connects while the gateway restarts waits for the
//! next one and is never refused. Each connection already taken (one still
//! queued for a worker included) is owed one answer: its first request is
//! read and answered until the drain's deadline, saying `Connection:
//! close`. One idle between requests is closed within `IDLE_LOOK` (250 ms),
//! and no request after the one under way is read.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The request line and headers together: at most this many bytes.
pub const MAX_HEAD: u64 = 16 * 1024;
/// At most this many header lines.
pub const MAX_HEADERS: usize = 64;
/// One read that waits longer than this (a stalled body) fails.
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// A peer that does not read its answer for this long is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_mins(1);
/// What every answer carries unless it says otherwise: no cache and no
/// proxy keeps or rewrites a gateway answer (signed bodies would no longer
/// match their signature, and refusals and grants are for one request).
pub const DEFAULT_CACHE_CONTROL: &str = "no-store, no-transform";
/// Requests served on one kept-alive connection before it is closed.
const MAX_REQUESTS_PER_CONNECTION: usize = 1000;
/// Connections waiting for a worker, per worker; past the channel bound
/// (`max(MIN_BACKLOG, workers * BACKLOG_PER_WORKER)`), a new connection is
/// closed at once.
const BACKLOG_PER_WORKER: usize = 256;
/// Minimum socket queue capacity so a 1C/1G gateway (`workers = 6`) absorbs
/// simultaneous bursts (1,000+ connections) cleanly without dropping sockets.
const MIN_BACKLOG: usize = 1024;
/// How long the accept loop waits for a connection before it looks at its
/// stop flag again: a drain is seen within this.
const ACCEPT_LOOK: Duration = Duration::from_millis(250);
/// How long one wait of a read lasts before its deadlines (and a drain's
/// cut-off) are looked at again.
const READ_LOOK: Duration = Duration::from_millis(250);
/// At most this much of a drain's grace an admin listener keeps back from
/// reading ([`spawn_cutting_early`]): a body still streaming is cut off
/// this long before the deadline, so its handler cleans up (a scratch file
/// removed) and answers before the process exits. A server from [`spawn`]
/// keeps none: it reads for the whole grace.
pub const DRAIN_HEADROOM: Duration = Duration::from_secs(1);
/// How long one wait for a kept-alive connection's next request lasts
/// before the stop flag is looked at again: a drain closes an idle
/// connection within this.
const IDLE_LOOK: Duration = Duration::from_millis(250);

/// How long a connection may take, so that slow or idle peers cannot hold
/// the workers: every wait is bounded by a deadline, not only per read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Between requests (and before the first): a kept-alive connection
    /// idle this long is closed.
    pub idle: Duration,
    /// From a request's first byte to the end of its head.
    pub head: Duration,
    /// A body's deadline: this, plus its length at `body_min_rate`.
    pub body_base: Duration,
    /// The slowest upload taken, in bytes per second.
    pub body_min_rate: u64,
    /// After a refusal that left the body unread: at most this many body
    /// bytes are read and discarded (after the answer is written), so the
    /// client reads the answer instead of a reset...
    pub drain_bytes: u64,
    /// ...for at most this long.
    pub drain_time: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(65),
            head: Duration::from_secs(10),
            body_base: Duration::from_secs(10),
            body_min_rate: 256 * 1024,
            drain_bytes: 4 * 1024 * 1024,
            drain_time: Duration::from_secs(2),
        }
    }
}

impl Timeouts {
    /// The time a body of `len` bytes may take.
    pub fn body(&self, len: u64) -> Duration {
        self.body_base + Duration::from_secs(len / self.body_min_rate.max(1))
    }
}

/// The socket's read side under a deadline: each read waits at most until
/// the deadline, at most [`READ_TIMEOUT`] without a byte, and never past a
/// drain's cut-off ([`Stop::cut`]); past any of them, reads fail with
/// `TimedOut`.
pub struct TimedStream {
    stream: TcpStream,
    deadline: Cell<Option<Instant>>,
    stop: Arc<Stop>,
}

impl TimedStream {
    fn set_deadline(&self, after: Duration) {
        self.deadline.set(Some(Instant::now() + after));
    }
}

impl Read for TimedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let stalled = Instant::now() + READ_TIMEOUT;
        loop {
            let mut until = stalled;
            if let Some(deadline) = self.deadline.get() {
                until = until.min(deadline);
            }
            if let Some(cut) = self.stop.cut() {
                until = until.min(cut);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline passed"));
            }
            // Short looks, so a drain asked meanwhile is seen.
            self.stream.set_read_timeout(Some(left.min(READ_LOOK)))?;
            match self.stream.read(buf) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                other => return other,
            }
        }
    }
}

/// One request: the head parsed, the body still on the socket.
pub struct Request<'a> {
    /// HTTP request method (`GET`, `POST`, etc.).
    pub method: String,
    /// The request target, byte for byte.
    pub target: String,
    /// Every header line, in order, repeats kept.
    pub headers: Vec<(String, String)>,
    /// The TCP peer.
    pub peer: IpAddr,
    body: io::Take<&'a mut BufReader<TimedStream>>,
    writer: &'a mut TcpStream,
    continue_pending: bool,
}

impl Request<'_> {
    /// The values of header `name` (case-insensitive), in order.
    pub fn header_values<'s>(&'s self, name: &'s str) -> impl Iterator<Item = &'s str> + 's {
        self.headers
            .iter()
            .filter(move |(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// How many times header `name` was sent.
    pub fn header_count(&self, name: &str) -> usize {
        self.header_values(name).count()
    }

    /// The single value of header `name`; `None` when absent or repeated.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut found = None;
        for (field, value) in &self.headers {
            if field.eq_ignore_ascii_case(name) {
                if found.is_some() {
                    return None;
                }
                found = Some(value.as_str());
            }
        }
        found
    }

    /// The body, at most its framed `Content-Length` (nothing when the
    /// request is not framed by exactly one canonical `Content-Length`).
    /// The first call answers an `Expect: 100-continue`.
    pub fn body(&mut self) -> &mut impl BufRead {
        if self.continue_pending {
            self.continue_pending = false;
            // A failure shows when the body is read.
            let _ = self.writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        &mut self.body
    }

    /// Body bytes framed but not read yet.
    pub fn body_remaining(&self) -> u64 {
        self.body.limit()
    }
}

/// A response body.
pub enum Body {
    /// In-memory byte buffer payload.
    Bytes(Vec<u8>),
    /// `len` bytes of `file` from `offset`, streamed.
    File {
        /// Open file handle to stream from.
        file: File,
        /// Byte offset inside `file` to start streaming from.
        offset: u64,
        /// Exact byte length to stream.
        len: u64,
    },
}

/// One response; `Content-Length` is always written from the body.
pub struct Response {
    /// HTTP status code (e.g., `200`, `400`).
    pub status: u16,
    /// Additional response headers `(name, value)` beyond `Content-Length`.
    pub headers: Vec<(String, String)>,
    /// Response payload bytes or streamed file body.
    pub body: Body,
}

impl Response {
    /// Builds a response with an in-memory byte payload and empty header list.
    pub fn bytes(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Body::Bytes(body),
        }
    }

    /// Appends a header `(name, value)` to the response builder.
    #[must_use]
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    /// The first value of header `name`.
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn content_length(&self) -> u64 {
        match &self.body {
            Body::Bytes(bytes) => bytes.len() as u64,
            Body::File { len, .. } => *len,
        }
    }
}

/// The reason phrase of a status.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// Record a gateway response at status `>= 500` into the shared redacted
/// server-error spool (issue #444). JSON error bodies carry an `error` word
/// (the admin and ledger handlers all use `{"error": ...}`); any other byte
/// body is used lossily as the summary, and a streamed file body gets a
/// bounded placeholder. The core helper always redacts and bounds the
/// summary and computes the stable fingerprint; spool failures are swallowed.
fn capture_gateway_response(target: &str, response: &Response) {
    if response.status < 500 {
        return;
    }
    let summary = match &response.body {
        Body::Bytes(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| text.into_owned())
        }
        Body::File { .. } => format!("streaming response with status {}", response.status),
    };
    spawn_core::server_error::capture_http(
        spawn_core::server_error::Service::SpawnNodeGateway,
        target,
        response.status,
        &summary,
    );
}

/// Bidirectional stream socket handed off after an HTTP `101 Switching Protocols`
/// upgrade so higher-level bridges can remain agnostic of `TcpStream` vs test
/// sockets without referencing `std::net` outside `http.rs`.
pub trait BridgeSocket: Read + Write + AsFd + Send + 'static {
    /// Toggles non-blocking I/O mode on the underlying socket.
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;

    /// Half-closes the write direction cleanly (`Shutdown::Write`).
    fn shutdown_write(&self) -> io::Result<()>;

    /// Shuts down both read and write directions to unblock peers immediately.
    fn shutdown_both(&self) -> io::Result<()>;
}

impl BridgeSocket for TcpStream {
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        TcpStream::set_nonblocking(self, nonblocking)
    }

    fn shutdown_write(&self) -> io::Result<()> {
        TcpStream::shutdown(self, std::net::Shutdown::Write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        TcpStream::shutdown(self, std::net::Shutdown::Both)
    }
}

impl BridgeSocket for std::os::unix::net::UnixStream {
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        std::os::unix::net::UnixStream::set_nonblocking(self, nonblocking)
    }

    fn shutdown_write(&self) -> io::Result<()> {
        std::os::unix::net::UnixStream::shutdown(self, std::net::Shutdown::Write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        std::os::unix::net::UnixStream::shutdown(self, std::net::Shutdown::Both)
    }
}

/// Callback run after HTTP `101 Switching Protocols` flushes with the raw
/// upgraded socket (blocking mode, deadlines cleared) and any buffered tail.
pub type UpgradeCallback = Box<dyn FnOnce(Box<dyn BridgeSocket>, Vec<u8>) + Send>;

/// Callback and response headers for a validated HTTP `101 Switching Protocols`
/// upgrade handed off outside the HTTP worker pool.
pub struct UpgradeResponse {
    /// Headers appended to `HTTP/1.1 101 Switching Protocols\r\n`.
    pub headers: Vec<(String, String)>,
    /// Invoked once the `101` head has flushed, receiving the raw upgraded socket
    /// (blocking mode, deadlines cleared) plus any already-buffered bytes.
    pub on_upgrade: UpgradeCallback,
}

/// Outcome returned by [`Handler::handle_or_upgrade`].
pub enum HandleOutcome {
    /// Standard framed HTTP response handled inline on the keep-alive worker.
    Response(Response),
    /// Protocol upgrade (`101 Switching Protocols`) taking ownership of the socket.
    Upgrade(UpgradeResponse),
}

/// What a worker does with requests. Each worker thread owns one (its own
/// database connection, say).
pub trait Handler: Send {
    /// The answer to a parsed request.
    fn handle(&mut self, request: &mut Request<'_>) -> Response;

    /// Handles a parsed request that may legitimately upgrade the connection.
    /// Defaults to [`Self::handle`].
    fn handle_or_upgrade(&mut self, request: &mut Request<'_>) -> HandleOutcome {
        HandleOutcome::Response(self.handle(request))
    }

    /// The answer to bytes that are not an HTTP/1.x request head (the
    /// connection is closed after it).
    fn malformed(&mut self, peer: IpAddr) -> Response;
}

/// A drain as the accept loop and the workers see it: asked or not, and
/// until when the connections taken before it are served.
#[derive(Debug, Default)]
struct Stop {
    asked: AtomicBool,
    until: OnceLock<Instant>,
    cut: OnceLock<Instant>,
    /// How much of a drain's grace is kept back from reading (zero: reads
    /// go on until its deadline).
    headroom: Duration,
}

impl Stop {
    /// A stop whose drains keep `headroom` back from reading.
    fn cutting_early(headroom: Duration) -> Self {
        Self {
            headroom,
            ..Self::default()
        }
    }

    /// Ask the drain, the connections taken served until `until`; reads
    /// stop a little before it (the stop's headroom, at most a quarter of
    /// the grace), or at it when the headroom is zero.
    fn ask(&self, until: Instant) {
        let headroom = self
            .headroom
            .min(until.saturating_duration_since(Instant::now()) / 4);
        let _ = self.until.set(until);
        let _ = self.cut.set(until.checked_sub(headroom).unwrap_or(until));
        self.asked.store(true, Ordering::Release);
    }

    /// When reads stop during a drain (none before one).
    fn cut(&self) -> Option<Instant> {
        if self.asked() {
            self.cut.get().copied()
        } else {
            None
        }
    }

    fn asked(&self) -> bool {
        self.asked.load(Ordering::Acquire)
    }

    /// Whether a connection's next request is still waited for: always
    /// before a drain; during one only its `first` (a connection taken
    /// before the drain is owed one answer, however long it waited for a
    /// worker), and only until the drain's deadline.
    fn waits(&self, first: bool) -> bool {
        !self.asked()
            || (first
                && self
                    .until
                    .get()
                    .is_some_and(|until| Instant::now() < *until))
    }
}

/// A running server ([`spawn`]): its address, and its drain.
pub struct Server {
    addr: SocketAddr,
    stop: Arc<Stop>,
    accepting: JoinHandle<()>,
    workers: Vec<JoinHandle<()>>,
}

impl Server {
    /// The address served.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Drain (module doc): take no more connections, answer one request of
    /// each taken (queued ones included) until `within` has passed, each
    /// answer saying `Connection: close`. Returns whether every worker
    /// ended within `within`; one that did not is left to the process's
    /// exit.
    pub fn drain(self, within: Duration) -> bool {
        let until = Instant::now() + within;
        self.stop.ask(until);
        // Within ACCEPT_LOOK; its sender goes with it, so each worker ends
        // once the connections queued are served.
        let _ = self.accepting.join();
        for worker in self.workers {
            while !worker.is_finished() {
                if Instant::now() >= until {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = worker.join();
        }
        true
    }
}

/// Serve `listener` with `workers` threads, each with the handler `make`
/// gives it; returns the running server. The threads run until it is
/// drained or the process exits.
pub fn spawn<H, F>(
    listener: TcpListener,
    workers: usize,
    timeouts: Timeouts,
    make: F,
) -> io::Result<Server>
where
    H: Handler + 'static,
    F: Fn() -> H,
{
    spawn_cutting_early(listener, workers, timeouts, Duration::ZERO, make)
}

/// [`spawn`], its drains keeping `headroom` (at most a quarter of the
/// grace) back from reading: a body still streaming then is cut off, so
/// its handler answers before the grace ends. Only the admin bridge's
/// listener does ([`DRAIN_HEADROOM`]); the nodes' reads for the whole grace.
pub fn spawn_cutting_early<H, F>(
    listener: TcpListener,
    workers: usize,
    timeouts: Timeouts,
    headroom: Duration,
    make: F,
) -> io::Result<Server>
where
    H: Handler + 'static,
    F: Fn() -> H,
{
    let workers = workers.max(1);
    let capacity = workers.saturating_mul(BACKLOG_PER_WORKER).max(MIN_BACKLOG);
    spawn_with_backlog(listener, workers, capacity, timeouts, headroom, make)
}

fn spawn_with_backlog<H, F>(
    listener: TcpListener,
    workers: usize,
    capacity: usize,
    timeouts: Timeouts,
    headroom: Duration,
    make: F,
) -> io::Result<Server>
where
    H: Handler + 'static,
    F: Fn() -> H,
{
    let addr = listener.local_addr()?;
    // The accept loop waits at most ACCEPT_LOOK at a time, then looks at
    // its stop flag; an accept never blocks it.
    listener.set_nonblocking(true)?;
    let stop = Arc::new(Stop::cutting_early(headroom));
    let (sender, receiver) = sync_channel::<TcpStream>(capacity);
    let receiver = Arc::new(Mutex::new(receiver));
    let mut threads = Vec::with_capacity(workers);
    for index in 0..workers {
        let receiver = Arc::clone(&receiver);
        let stop = Arc::clone(&stop);
        let handler = make();
        threads.push(
            std::thread::Builder::new()
                .name(format!("gateway-worker-{index}"))
                .spawn(move || worker(&receiver, handler, timeouts, &stop))?,
        );
    }
    let accept_stop = Arc::clone(&stop);
    let accepting = std::thread::Builder::new()
        .name("gateway-accept".into())
        .spawn(move || accept(&listener, &sender, &accept_stop))?;
    Ok(Server {
        addr,
        stop,
        accepting,
        workers: threads,
    })
}

fn write_overload_503(mut stream: TcpStream) {
    const BODY: &[u8] = b"{\"error\":\"service unavailable\"}";
    // Issue #444/R2 P1#8: the backlog is full before any request head is
    // read, so there is no caller route to attribute. The static
    // `/overload` route and a stable summary fold every queue-full
    // rejection (in both serving binaries) into one bounded alert shape;
    // `capture_http` only enqueues onto the bounded async sink and never
    // blocks this write path (R2 P1#4).
    spawn_core::server_error::capture_http(
        spawn_core::server_error::Service::SpawnNodeGateway,
        "/overload",
        503,
        "busy: gateway worker backlog full",
    );
    let head = format!(
        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        BODY.len()
    );
    let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_nodelay(true);
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(BODY);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn accept(listener: &TcpListener, sender: &SyncSender<TcpStream>, stop: &Stop) {
    while !stop.asked() {
        match spawn_host::systemd::readable(listener.as_fd(), ACCEPT_LOOK) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                eprintln!("spawn-node-gateway: accept: {error}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        }
        // A drain begun during the wait leaves a queued connection in the
        // socket's queue (systemd's, under socket activation) for the next
        // process, not taken here and dropped.
        if stop.asked() {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                // The listener does not block; a connection must (some
                // systems hand the mode on): its reads wait with timeouts.
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                match sender.try_send(stream) {
                    Ok(()) => {}
                    Err(TrySendError::Full(stream)) => write_overload_503(stream),
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => {
                eprintln!("spawn-node-gateway: accept: {error}");
                // EMFILE and its kin: do not spin.
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn worker<H: Handler>(
    receiver: &Mutex<Receiver<TcpStream>>,
    mut handler: H,
    timeouts: Timeouts,
    stop: &Arc<Stop>,
) {
    loop {
        let stream = {
            let receiver = receiver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            receiver.recv()
        };
        let Ok(stream) = stream else { return };
        if let Err(error) = connection(stream, &mut handler, timeouts, stop)
            && !matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
            )
        {
            eprintln!("spawn-node-gateway: connection: {error}");
        }
    }
}

/// The head of one request, or why there is none.
enum Head {
    Request {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        http10: bool,
    },
    /// The peer closed between requests.
    Closed,
    Malformed,
}

fn connection<H: Handler>(
    stream: TcpStream,
    handler: &mut H,
    timeouts: Timeouts,
    stop: &Arc<Stop>,
) -> io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_nodelay(true)?;
    let peer = stream.peer_addr()?.ip();
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(TimedStream {
        stream,
        deadline: Cell::new(None),
        stop: Arc::clone(stop),
    });
    for served in 0..MAX_REQUESTS_PER_CONNECTION {
        // Idle until a request's first byte (a drain ends the wait, but
        // for the first request of a connection taken before it), then the
        // whole head within its deadline.
        if !next_request(&mut reader, timeouts.idle, stop, served == 0)? {
            return Ok(());
        }
        reader.get_ref().set_deadline(timeouts.head);
        let head = read_head(&mut reader)?;
        // Admitted again now the request is here, before anything handles
        // it: a drain asked while it was awaited or read lets in only a
        // connection's first, and only before the deadline.
        if !stop.waits(served == 0) {
            return Ok(());
        }
        let (method, target, headers, http10) = match head {
            Head::Request {
                method,
                target,
                headers,
                http10,
            } => (method, target, headers, http10),
            Head::Closed => return Ok(()),
            Head::Malformed => {
                let response = handler.malformed(peer);
                return write_response(&mut writer, response, true, false);
            }
        };
        let framed = framed_length(&headers);
        let expect_continue = headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("Expect") && value.eq_ignore_ascii_case("100-continue")
        });
        let wants_close = http10
            || headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("Connection")
                    && value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("close"))
            });
        reader
            .get_ref()
            .set_deadline(timeouts.body(framed.unwrap_or(0)));
        // A `HEAD` answer says its length but carries no body.
        let head_only = method == "HEAD";
        let mut request = Request {
            method,
            target,
            headers,
            peer,
            body: (&mut reader).take(framed.unwrap_or(0)),
            writer: &mut writer,
            continue_pending: expect_continue,
        };
        let target = request.target.clone();
        let (outcome, panicked) = invoke_handler(handler, &mut request, &target);
        let unread = framed.is_none() || request.body_remaining() > 0;
        let response = match outcome {
            HandleOutcome::Upgrade(upgrade) if !unread && !head_only => {
                drop(request);
                return complete_upgrade(upgrade, &mut writer, reader);
            }
            HandleOutcome::Upgrade(_) => {
                Response::bytes(400, br#"{"error":"invalid upgrade framing"}"#.to_vec())
                    .header("Content-Type", "application/json")
            }
            HandleOutcome::Response(response) => response,
        };
        if !panicked {
            capture_gateway_response(&target, &response);
        }
        let body_coming = unread && !request.continue_pending;
        let close = wants_close || unread || stop.asked();
        drop(request);
        write_response(&mut writer, response, close, head_only)?;
        if close {
            if body_coming {
                drain(&mut reader, timeouts);
            }
            return Ok(());
        }
    }
    Ok(())
}

fn invoke_handler<H: Handler>(
    handler: &mut H,
    request: &mut Request<'_>,
    target: &str,
) -> (HandleOutcome, bool) {
    // Issue #444 & R2 P1#3/P2#6: isolate per-request route TLS and catch panics cleanly.
    let _scope = spawn_core::server_error::enter_request_scope(target);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handler.handle_or_upgrade(request)
    }));
    match caught {
        Ok(outcome) => (outcome, false),
        Err(payload) => {
            let redacted = spawn_core::server_error::capture_panic(
                spawn_core::server_error::Service::SpawnNodeGateway,
                target,
                &*payload,
            );
            eprintln!(
                "spawn-node-gateway: handler panicked on {}; answered 500: {redacted}",
                spawn_core::server_error::sanitize_route(target),
            );
            (
                HandleOutcome::Response(
                    Response::bytes(500, br#"{"error":"internal server error"}"#.to_vec())
                        .header("Content-Type", "application/json"),
                ),
                true,
            )
        }
    }
}

fn complete_upgrade(
    upgrade: UpgradeResponse,
    writer: &mut TcpStream,
    reader: BufReader<TimedStream>,
) -> io::Result<()> {
    write_upgrade_response(writer, &upgrade.headers)?;
    let leftover = reader.buffer().to_vec();
    let raw = reader.into_inner().stream;
    let _ = raw.set_read_timeout(None);
    let _ = raw.set_write_timeout(None);
    (upgrade.on_upgrade)(Box::new(raw), leftover);
    Ok(())
}

/// Wait at most `idle` for a connection's next request, looking at `stop`
/// every `IDLE_LOOK`: whether its first byte came. An idle connection, or
/// a peer that closed or went away, ends the wait; so does a drain, but
/// for a connection's `first` request, which is waited for until the
/// drain's deadline ([`Stop::waits`]). A request that comes during a look
/// the drain began in is admitted or not after its head is read
/// ([`connection`]).
fn next_request(
    reader: &mut BufReader<TimedStream>,
    idle: Duration,
    stop: &Stop,
    first: bool,
) -> io::Result<bool> {
    let until = Instant::now() + idle;
    loop {
        // Past a drain's cut-off nothing more is read: an idle connection
        // closes now, not when the grace ends.
        if !stop.waits(first) || stop.cut().is_some_and(|cut| Instant::now() >= cut) {
            return Ok(false);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        reader.get_ref().set_deadline(left.min(IDLE_LOOK));
        match reader.fill_buf() {
            Ok([]) => return Ok(false),
            Ok(_) => return Ok(true),
            // This look is over, not the wait: look at the flag again.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) if is_idle_end(&error) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
}

/// Reads and discards what the client still sends of a refused body, up to
/// [`Timeouts::drain_bytes`] and [`Timeouts::drain_time`], after the answer
/// is written and the write side shut: a client still writing its upload
/// (Go's `net/http`) then reads the signed refusal instead of `broken
/// pipe`, and a peer cannot keep the worker past the bound.
fn drain(reader: &mut BufReader<TimedStream>, timeouts: Timeouts) {
    reader.get_ref().set_deadline(timeouts.drain_time);
    let _ = io::copy(&mut reader.take(timeouts.drain_bytes), &mut io::sink());
}

/// The body length of a request framed by exactly one `Content-Length` of
/// ASCII digits (no sign, no space) and no `Transfer-Encoding`; a request
/// with neither frames an empty body.
fn framed_length(headers: &[(String, String)]) -> Option<u64> {
    let mut lengths = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Content-Length"));
    let chunked = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("Transfer-Encoding"));
    match (lengths.next(), lengths.next(), chunked) {
        (None, None, false) => Some(0),
        (Some((_, value)), None, false)
            if !value.is_empty()
                && value.len() <= 19
                && value.bytes().all(|b| b.is_ascii_digit()) =>
        {
            value.parse().ok()
        }
        _ => None,
    }
}

fn read_head(reader: &mut BufReader<TimedStream>) -> io::Result<Head> {
    let mut budget = reader.by_ref().take(MAX_HEAD);
    let mut line = Vec::new();
    // Tolerate empty lines before a request line (RFC 9112 §2.2).
    loop {
        line.clear();
        let read = match budget.read_until(b'\n', &mut line) {
            Ok(read) => read,
            Err(error) if is_idle_end(&error) => return Ok(Head::Closed),
            Err(error) => return Err(error),
        };
        if read == 0 {
            return Ok(if budget.limit() == 0 {
                Head::Malformed
            } else {
                Head::Closed
            });
        }
        if line != b"\r\n" && line != b"\n" {
            break;
        }
    }
    let Some(request_line) = strip_eol(&line) else {
        return Ok(Head::Malformed);
    };
    let Some((method, target, http10)) = parse_request_line(request_line) else {
        return Ok(Head::Malformed);
    };
    let mut headers = Vec::new();
    loop {
        line.clear();
        budget.read_until(b'\n', &mut line)?;
        let Some(text) = strip_eol(&line) else {
            return Ok(Head::Malformed);
        };
        if text.is_empty() {
            break;
        }
        if headers.len() == MAX_HEADERS {
            return Ok(Head::Malformed);
        }
        let Some(header) = parse_header(text) else {
            return Ok(Head::Malformed);
        };
        headers.push(header);
    }
    Ok(Head::Request {
        method,
        target,
        headers,
        http10,
    })
}

/// The peer went quiet or away before sending a new request.
fn is_idle_end(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::UnexpectedEof
    )
}

/// A line without its `\r\n` (or bare `\n`); `None` when it has no end
/// (the head's budget ran out) or holds a byte that is not visible ASCII,
/// space or tab.
fn strip_eol(line: &[u8]) -> Option<&str> {
    let line = line.strip_suffix(b"\n")?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line
        .iter()
        .all(|&b| b == b'\t' || (b' '..=b'~').contains(&b))
    {
        std::str::from_utf8(line).ok()
    } else {
        None
    }
}

fn parse_request_line(line: &str) -> Option<(String, String, bool)> {
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let http10 = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ => return None,
    };
    if method.is_empty() || !method.bytes().all(is_token_byte) || target.is_empty() {
        return None;
    }
    Some((method.to_string(), target.to_string(), http10))
}

fn parse_header(line: &str) -> Option<(String, String)> {
    let (name, value) = line.split_once(':')?;
    // No obs-fold, no space before the colon.
    if name.is_empty() || !name.bytes().all(is_token_byte) {
        return None;
    }
    Some((
        name.to_string(),
        value.trim_matches(|c| c == ' ' || c == '\t').to_string(),
    ))
}

/// RFC 9110 `tchar`.
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn write_upgrade_response(stream: &mut TcpStream, headers: &[(String, String)]) -> io::Result<()> {
    let mut head = String::from("HTTP/1.1 101 Switching Protocols\r\n");
    for (name, value) in headers {
        if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "upgrade header contains newline",
            ));
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

fn write_response(
    stream: &mut TcpStream,
    response: Response,
    close: bool,
    head_only: bool,
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\n",
        response.status,
        reason(response.status),
        response.content_length()
    );
    for (name, value) in &response.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    if response.header_value("Cache-Control").is_none() {
        head.push_str("Cache-Control: ");
        head.push_str(DEFAULT_CACHE_CONTROL);
        head.push_str("\r\n");
    }
    if close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    let mut out = io::BufWriter::with_capacity(64 * 1024, &mut *stream);
    out.write_all(head.as_bytes())?;
    match response.body {
        _ if head_only => {}
        Body::Bytes(bytes) => out.write_all(&bytes)?,
        Body::File {
            mut file,
            offset,
            len,
        } => {
            file.seek(SeekFrom::Start(offset))?;
            let copied = io::copy(&mut file.take(len), &mut out)?;
            if copied != len {
                // The file shrank under us: the framing is broken, so is
                // the connection.
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "artifact shorter than its length",
                ));
            }
        }
    }
    out.flush()?;
    drop(out);
    if close {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn only_one_plain_content_length_frames_a_body() {
        assert_eq!(framed_length(&headers(&[])), Some(0));
        assert_eq!(
            framed_length(&headers(&[("content-length", "12")])),
            Some(12)
        );
        for bad in [
            headers(&[("Content-Length", "+1")]),
            headers(&[("Content-Length", "1 2")]),
            headers(&[("Content-Length", "")]),
            headers(&[("Content-Length", "99999999999999999999")]),
            headers(&[("Content-Length", "1"), ("Content-Length", "1")]),
            headers(&[("Transfer-Encoding", "chunked")]),
            headers(&[("Content-Length", "1"), ("Transfer-Encoding", "chunked")]),
        ] {
            assert_eq!(framed_length(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn heads_are_strict() {
        assert!(parse_request_line("GET /node/v1/spec HTTP/1.1").is_some());
        assert!(parse_request_line("GET  /node/v1/spec HTTP/1.1").is_none());
        assert!(parse_request_line("GET /node/v1/spec HTTP/2.0").is_none());
        assert!(parse_request_line("G(T /x HTTP/1.1").is_none());
        assert_eq!(
            parse_header("Spawn-Node-Seq:  7 "),
            Some(("Spawn-Node-Seq".into(), "7".into()))
        );
        assert!(parse_header(" folded").is_none());
        assert!(parse_header("Bad Name: x").is_none());
        assert_eq!(strip_eol(b"abc\r\n"), Some("abc"));
        assert_eq!(strip_eol(b"abc"), None);
        assert_eq!(strip_eol(b"a\x00c\r\n"), None);
    }

    /// #606/#623 guard: an upload that keeps trickling bytes (so no single
    /// read stalls for `READ_TIMEOUT`) but stays under `body_min_rate` is
    /// cut off at its body deadline, never left to hang the worker.
    #[test]
    fn a_body_slower_than_body_min_rate_is_cut_off_at_its_deadline() {
        use std::sync::mpsc::sync_channel;

        struct ReadBody(SyncSender<(io::Result<usize>, Duration)>);
        impl Handler for ReadBody {
            fn handle(&mut self, request: &mut Request<'_>) -> Response {
                let started = Instant::now();
                let mut sink = Vec::new();
                let read = request.body().read_to_end(&mut sink);
                let _ = self.0.send((read, started.elapsed()));
                Response {
                    status: 400,
                    headers: Vec::new(),
                    body: Body::Bytes(Vec::new()),
                }
            }
            fn malformed(&mut self, _peer: IpAddr) -> Response {
                Response {
                    status: 400,
                    headers: Vec::new(),
                    body: Body::Bytes(Vec::new()),
                }
            }
        }

        let timeouts = Timeouts {
            body_base: Duration::from_millis(300),
            body_min_rate: 1024 * 1024,
            ..Timeouts::default()
        };
        // 64 KiB at 1 MiB/s: a 300 ms deadline in all.
        assert_eq!(timeouts.body(64 * 1024), Duration::from_millis(300));
        let (tx, rx) = sync_channel(1);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let server = spawn(listener, 1, timeouts, move || ReadBody(tx.clone())).expect("spawn");
        let mut client = TcpStream::connect(server.addr()).expect("connect");
        write!(
            client,
            "PUT /artifact HTTP/1.1\r\nHost: localhost\r\nContent-Length: 65536\r\n\r\n"
        )
        .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let trickle = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) && client.write_all(b"x").is_ok() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        };
        let (read, took) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the slow body is cut off within its deadline, never left hanging");
        stop.store(true, Ordering::Relaxed);
        trickle.join().unwrap();
        assert!(read.is_err(), "a short body must fail, got {read:?}");
        assert!(took < Duration::from_secs(3), "cut off after {took:?}");
        assert!(server.drain(Duration::from_secs(2)));
    }

    #[test]
    fn default_idle_timeout_is_65_seconds() {
        assert_eq!(Timeouts::default().idle, Duration::from_secs(65));
    }

    #[test]
    fn backlog_overflow_returns_503_without_stalling_server() {
        use std::sync::mpsc::sync_channel;

        struct GateHandler {
            entered: SyncSender<()>,
            release: Receiver<()>,
        }

        impl Handler for GateHandler {
            fn handle(&mut self, request: &mut Request<'_>) -> Response {
                if request.target == "/block" {
                    let _ = self.entered.send(());
                    let _ = self.release.recv();
                }
                Response {
                    status: 200,
                    headers: Vec::new(),
                    body: Body::Bytes(b"ok".to_vec()),
                }
            }
            fn malformed(&mut self, _peer: IpAddr) -> Response {
                Response {
                    status: 400,
                    headers: Vec::new(),
                    body: Body::Bytes(Vec::new()),
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let (entered_tx, entered_rx) = sync_channel::<()>(4);
        let (release_tx, release_rx) = sync_channel::<()>(4);
        let release_rx = Arc::new(Mutex::new(release_rx));
        let server = spawn_with_backlog(
            listener,
            1,
            1,
            Timeouts::default(),
            Duration::ZERO,
            move || GateHandler {
                entered: entered_tx.clone(),
                release: {
                    let (tx, rx) = sync_channel::<()>(1);
                    let shared = Arc::clone(&release_rx);
                    std::thread::spawn(move || {
                        let _ = shared.lock().unwrap().recv();
                        let _ = tx.send(());
                    });
                    rx
                },
            },
        )
        .expect("spawn server");
        let addr = server.addr();

        let send = |path: &str| {
            let mut s = TcpStream::connect(addr).expect("connect");
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write!(
                s,
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            s.flush().unwrap();
            s
        };

        let mut req1 = send("/block");
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker entered");
        let mut req2 = send("/queued");
        std::thread::sleep(Duration::from_millis(30));

        // Backlog (capacity=1) is now full while the sole worker is blocked.
        // Subsequent connections must receive an explicit 503 immediately.
        for _ in 0..3 {
            let mut s = TcpStream::connect(addr).expect("connect overflow");
            s.set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let _ = write!(
                s,
                "GET /overflow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            );
            let mut raw = String::new();
            s.read_to_string(&mut raw).expect("read 503");
            assert!(
                raw.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
                "expected explicit 503, got {raw:?}"
            );
            assert!(raw.contains("\"service unavailable\""), "{raw:?}");
        }

        release_tx.send(()).unwrap();
        let mut b1 = String::new();
        let mut b2 = String::new();
        req1.read_to_string(&mut b1).unwrap();
        req2.read_to_string(&mut b2).unwrap();
        assert!(b1.starts_with("HTTP/1.1 200 OK"), "{b1:?}");
        assert!(b2.starts_with("HTTP/1.1 200 OK"), "{b2:?}");
    }

    /// SIGTERM's drain: the request under way is answered with
    /// `Connection: close`, a kept-alive connection idle between requests is
    /// closed, every worker ends within the grace, and no connection is
    /// taken afterwards (the listener this process held is closed).
    #[test]
    fn a_drain_answers_the_request_under_way_with_connection_close_and_takes_no_more() {
        use std::sync::mpsc::sync_channel;

        struct Held {
            entered: SyncSender<()>,
            release: Arc<Mutex<Receiver<()>>>,
        }

        impl Handler for Held {
            fn handle(&mut self, request: &mut Request<'_>) -> Response {
                if request.target == "/held" {
                    let _ = self.entered.send(());
                    let _ = self.release.lock().unwrap().recv();
                }
                Response::bytes(200, b"ok".to_vec())
            }
            fn malformed(&mut self, _peer: IpAddr) -> Response {
                Response::bytes(400, Vec::new())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let (entered_tx, entered_rx) = sync_channel::<()>(4);
        let (release_tx, release_rx) = sync_channel::<()>(4);
        let release = Arc::new(Mutex::new(release_rx));
        let server = spawn_with_backlog(
            listener,
            2,
            16,
            Timeouts::default(),
            Duration::ZERO,
            move || Held {
                entered: entered_tx.clone(),
                release: Arc::clone(&release),
            },
        )
        .expect("spawn server");
        let addr = server.addr();

        // One kept-alive client, answered once and idle since.
        let mut idle = TcpStream::connect(addr).expect("connect");
        idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(idle, "GET /quick HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut first = Vec::new();
        let mut byte = [0u8; 1];
        while !first.ends_with(b"\r\n\r\nok") {
            idle.read_exact(&mut byte).expect("the first answer");
            first.push(byte[0]);
        }
        assert!(
            !String::from_utf8_lossy(&first).contains("Connection: close"),
            "kept alive before the drain"
        );
        // One under way.
        let mut held = TcpStream::connect(addr).expect("connect");
        held.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(held, "GET /held HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the held request is under way");

        let draining = std::thread::spawn(move || server.drain(Duration::from_secs(10)));
        let mut rest = Vec::new();
        idle.read_to_end(&mut rest)
            .expect("the idle connection is closed, not left to its 65 s");
        assert!(rest.is_empty(), "{rest:?}");
        release_tx.send(()).unwrap();
        let mut answer = String::new();
        held.read_to_string(&mut answer)
            .expect("the held answer, then the close");
        assert!(
            answer.starts_with("HTTP/1.1 200 OK\r\n")
                && answer.contains("\r\nConnection: close\r\n"),
            "{answer:?}"
        );
        assert!(
            draining.join().unwrap(),
            "every worker ended within the grace"
        );
        assert!(
            TcpStream::connect(addr).is_err(),
            "nothing takes a connection after the drain"
        );
    }

    /// A connection taken before the drain but still queued behind a busy
    /// worker is owed its answer: once the worker is free it reads that
    /// connection's first request and answers it with `Connection: close`,
    /// within the grace.
    #[test]
    fn a_drain_answers_a_connection_still_queued_for_a_worker() {
        use std::sync::mpsc::sync_channel;

        struct Held {
            entered: SyncSender<()>,
            release: Arc<Mutex<Receiver<()>>>,
        }

        impl Handler for Held {
            fn handle(&mut self, request: &mut Request<'_>) -> Response {
                if request.target == "/held" {
                    let _ = self.entered.send(());
                    let _ = self.release.lock().unwrap().recv();
                }
                Response::bytes(200, b"ok".to_vec())
            }
            fn malformed(&mut self, _peer: IpAddr) -> Response {
                Response::bytes(400, Vec::new())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let (entered_tx, entered_rx) = sync_channel::<()>(4);
        let (release_tx, release_rx) = sync_channel::<()>(4);
        let release = Arc::new(Mutex::new(release_rx));
        // One worker: the queued client waits for it in the channel.
        let server = spawn_with_backlog(
            listener,
            1,
            16,
            Timeouts::default(),
            Duration::ZERO,
            move || Held {
                entered: entered_tx.clone(),
                release: Arc::clone(&release),
            },
        )
        .expect("spawn server");
        let addr = server.addr();

        let mut held = TcpStream::connect(addr).expect("connect");
        held.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(held, "GET /held HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the held request is under way");
        let mut queued = TcpStream::connect(addr).expect("connect");
        queued
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(queued, "GET /queued HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        // Accepted (the loop looks every ACCEPT_LOOK) and queued: the one
        // worker is held.
        std::thread::sleep(ACCEPT_LOOK * 3);

        let draining = std::thread::spawn(move || server.drain(Duration::from_secs(10)));
        // The drain is asked before the worker is free.
        std::thread::sleep(ACCEPT_LOOK * 2);
        release_tx.send(()).unwrap();
        for (name, stream) in [("held", &mut held), ("queued", &mut queued)] {
            let mut answer = String::new();
            stream
                .read_to_string(&mut answer)
                .unwrap_or_else(|error| panic!("the {name} answer, then the close: {error}"));
            assert!(
                answer.starts_with("HTTP/1.1 200 OK\r\n")
                    && answer.contains("\r\nConnection: close\r\n")
                    && answer.ends_with("\r\n\r\nok"),
                "{name}: {answer:?}"
            );
        }
        assert!(
            draining.join().unwrap(),
            "every worker ended within the grace"
        );
    }

    /// One connection served by [`connection`] on its own thread against
    /// `stop`: the client's end, the requests handled, and the thread.
    fn served_against(
        stop: &Arc<Stop>,
    ) -> (
        TcpStream,
        Arc<std::sync::atomic::AtomicUsize>,
        JoinHandle<()>,
    ) {
        struct Counting(Arc<std::sync::atomic::AtomicUsize>);

        impl Handler for Counting {
            fn handle(&mut self, _request: &mut Request<'_>) -> Response {
                self.0.fetch_add(1, Ordering::AcqRel);
                Response::bytes(200, b"ok".to_vec())
            }
            fn malformed(&mut self, _peer: IpAddr) -> Response {
                Response::bytes(400, Vec::new())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (stream, _) = listener.accept().expect("accept");
        let handled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (counted, stop) = (Arc::clone(&handled), Arc::clone(stop));
        let serving = std::thread::spawn(move || {
            let _ = connection(stream, &mut Counting(counted), Timeouts::default(), &stop);
        });
        (client, handled, serving)
    }

    /// What the server wrote until it closed (a reset counts as closed).
    fn answered(client: &mut TcpStream) -> String {
        let mut rest = Vec::new();
        let _ = client.read_to_end(&mut rest);
        String::from_utf8_lossy(&rest).into_owned()
    }

    /// A kept-alive connection's next request that comes while the worker
    /// waits for it, after the drain was asked, is never handled: the
    /// connection closes unanswered.
    #[test]
    fn a_kept_alive_request_coming_after_the_drain_is_asked_is_not_handled() {
        let stop = Arc::new(Stop::default());
        let (mut client, handled, serving) = served_against(&stop);
        write!(client, "GET /one HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut first = Vec::new();
        let mut byte = [0u8; 1];
        while !first.ends_with(b"\r\n\r\nok") {
            client.read_exact(&mut byte).expect("the first answer");
            first.push(byte[0]);
        }
        // The worker waits for the next request, inside one IDLE_LOOK.
        std::thread::sleep(IDLE_LOOK / 5);
        stop.ask(Instant::now() + Duration::from_mins(1));
        let _ = write!(client, "GET /two HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let rest = answered(&mut client);
        serving.join().expect("no panic");
        assert!(!rest.contains("HTTP/1.1"), "{rest:?}");
        assert_eq!(
            handled.load(Ordering::Acquire),
            1,
            "only the request before the drain"
        );
    }

    /// A connection's first request that comes after the drain's deadline,
    /// while the worker waits for it, is never handled; one that comes
    /// before the deadline is answered, with `Connection: close`.
    #[test]
    fn a_first_request_is_handled_only_when_it_comes_before_the_drain_deadline() {
        let stop = Arc::new(Stop::default());
        let (mut late, handled, serving) = served_against(&stop);
        // The worker waits for the first request, inside one IDLE_LOOK; the
        // deadline passes before that look ends, and then the request comes.
        std::thread::sleep(IDLE_LOOK / 10);
        stop.ask(Instant::now() + IDLE_LOOK / 5);
        std::thread::sleep(IDLE_LOOK / 2);
        let _ = write!(late, "GET /late HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let rest = answered(&mut late);
        serving.join().expect("no panic");
        assert!(!rest.contains("HTTP/1.1"), "{rest:?}");
        assert_eq!(handled.load(Ordering::Acquire), 0, "past the deadline");

        let stop = Arc::new(Stop::default());
        let (mut on_time, handled, serving) = served_against(&stop);
        stop.ask(Instant::now() + Duration::from_mins(1));
        write!(on_time, "GET /first HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let answer = answered(&mut on_time);
        serving.join().expect("no panic");
        assert!(
            answer.starts_with("HTTP/1.1 200 OK\r\n")
                && answer.contains("\r\nConnection: close\r\n")
                && answer.ends_with("\r\n\r\nok"),
            "{answer:?}"
        );
        assert_eq!(handled.load(Ordering::Acquire), 1, "the first, in time");
    }

    /// A connection that sent nothing is closed at the drain's cut-off, not
    /// left looping until the grace ends (an admin listener's headroom).
    #[test]
    fn an_idle_connection_closes_at_the_drain_cut_off() {
        let stop = Arc::new(Stop::cutting_early(DRAIN_HEADROOM));
        let (mut idle, handled, serving) = served_against(&stop);
        let asked = Instant::now();
        // A 4 s grace: reads stop 1 s before it ends.
        stop.ask(asked + Duration::from_secs(4));
        let rest = answered(&mut idle);
        let closed = asked.elapsed();
        serving.join().expect("no panic");
        assert!(rest.is_empty(), "{rest:?}");
        assert_eq!(handled.load(Ordering::Acquire), 0);
        assert!(
            closed < Duration::from_millis(3600),
            "closed at the cut-off (3 s), not the grace's end: {closed:?}"
        );
    }

    /// Without a headroom (the nodes' listener) reads go on for the whole
    /// grace; with one, they stop that much (at most a quarter of the
    /// grace) before it.
    #[test]
    fn only_a_listener_with_a_headroom_stops_reading_before_the_grace_ends() {
        let until = Instant::now() + Duration::from_secs(8);
        let nodes = Stop::default();
        nodes.ask(until);
        assert_eq!(nodes.cut(), Some(until), "the whole grace");
        let admin = Stop::cutting_early(DRAIN_HEADROOM);
        admin.ask(until);
        assert_eq!(
            admin.cut(),
            Some(until.checked_sub(DRAIN_HEADROOM).unwrap())
        );
        let short = Stop::cutting_early(DRAIN_HEADROOM);
        let soon = Instant::now() + Duration::from_secs(2);
        short.ask(soon);
        let cut = short.cut().unwrap();
        assert!(
            cut < soon && cut >= soon.checked_sub(Duration::from_millis(500)).unwrap(),
            "a quarter at most"
        );
    }

    #[test]
    fn a_drain_waits_for_a_first_request_only_until_its_deadline() {
        let stop = Stop::default();
        assert!(stop.waits(true) && stop.waits(false), "before a drain");
        stop.ask(Instant::now() + Duration::from_mins(1));
        assert!(stop.asked());
        assert!(stop.waits(true), "a connection's first request, in time");
        assert!(!stop.waits(false), "no request after the first");
        let late = Stop::default();
        late.ask(Instant::now());
        assert!(!late.waits(true), "past the deadline nothing is waited for");
    }

    /// Serializes the #444 gateway boundary test against any other test
    /// touching the process-global server-error sink.
    static PR444_SERVER_ERROR_LOCK: Mutex<()> = Mutex::new(());

    /// Unique temp spool for the #444 gateway boundary test; on drop it
    /// uninstalls the global sink and removes the active file, its rotation
    /// backup and the cross-process advisory lock sibling.
    struct Pr444BoundarySpool {
        path: std::path::PathBuf,
        backup: std::path::PathBuf,
        lock: std::path::PathBuf,
    }

    impl Pr444BoundarySpool {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "gateway-server-error-boundary-{tag}-{}-{nanos}.jsonl",
                std::process::id()
            ));
            let backup = std::path::PathBuf::from(format!("{}.1", path.display()));
            let lock = std::path::PathBuf::from(format!("{}.lock", path.display()));
            Self { path, backup, lock }
        }

        fn path(&self) -> &std::path::Path {
            &self.path
        }
    }

    impl Drop for Pr444BoundarySpool {
        fn drop(&mut self) {
            spawn_core::server_error::uninstall();
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(&self.backup);
            let _ = std::fs::remove_file(&self.lock);
        }
    }

    /// Minimal [`Handler`] exercising the #444 boundary's panic, 5xx and
    /// 200 arms.
    struct Pr444BoundaryMock;

    impl Handler for Pr444BoundaryMock {
        fn handle(&mut self, request: &mut Request<'_>) -> Response {
            match request.target.as_str() {
                "/__pr444_panic__" => panic!("boundary mock panic detail panicky-xyz"),
                "/__pr444_500__" => Response::bytes(
                    500,
                    br#"{"error":"upstream failed: postgres://u:hunter2gw@db:5432/fleet"}"#
                        .to_vec(),
                )
                .header("Content-Type", "application/json"),
                "/__pr444_200__" => Response::bytes(200, b"ok".to_vec()),
                _ => Response::bytes(404, b"not found".to_vec()),
            }
        }

        fn malformed(&mut self, _peer: IpAddr) -> Response {
            Response::bytes(400, Vec::new())
        }
    }

    /// Drive one raw request through the central [`connection`] boundary
    /// with the #444 mock on a fresh loopback connection; returns the raw
    /// HTTP answer text.
    fn pr444_boundary_one_request(raw: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let (stream, _) = listener.accept().expect("accept");
        let stop = Arc::new(Stop::default());
        let serving = std::thread::spawn(move || {
            let _ = connection(stream, &mut Pr444BoundaryMock, Timeouts::default(), &stop);
        });
        let mut client = client;
        client.write_all(raw.as_bytes()).expect("write request");
        let answer = answered(&mut client);
        serving.join().expect("connection thread finishes");
        answer
    }

    /// Issue #444: the central connection boundary turns a handler panic
    /// into a safe HTTP 500 and a redacted `server_error` spool record, and
    /// captures ordinary >=500 JSON responses; a 200 records nothing. The
    /// process-global sink is shared with the whole test binary, so this
    /// test holds a serial lock and uses a unique temp spool it removes.
    #[test]
    #[allow(clippy::too_many_lines)] // three boundary arms plus redaction and site assertions
    fn server_error_boundary_captures_panics_and_5xx() {
        use spawn_core::server_error::{self, Service, Spool};

        let _lock = PR444_SERVER_ERROR_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = Pr444BoundarySpool::new("boundary");
        server_error::install(Spool::new(tmp.path().to_path_buf()));
        server_error::install_panic_hook();

        // One fresh connection per request via the module-level helper;
        // `Connection: close` with an empty framed body lets `connection`
        // return right after the answer.
        let panic_answer = pr444_boundary_one_request(
            "GET /__pr444_panic__ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            panic_answer.starts_with("HTTP/1.1 500 Internal Server Error\r\n"),
            "a panic must become a safe 500 with the reason phrase: {panic_answer:?}"
        );
        assert!(
            panic_answer.contains(r#"{"error":"internal server error"}"#),
            "the client gets the generic safe body: {panic_answer:?}"
        );
        assert!(
            !panic_answer.contains("panicky-xyz"),
            "the panic detail must never reach the client: {panic_answer:?}"
        );

        let five_hundred = pr444_boundary_one_request(
            "GET /__pr444_500__ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            five_hundred.starts_with("HTTP/1.1 500 Internal Server Error\r\n"),
            "{five_hundred:?}"
        );
        assert!(
            five_hundred.contains("hunter2gw"),
            "the handler's own error body is still sent to the client"
        );

        let ok_answer = pr444_boundary_one_request(
            "GET /__pr444_200__ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            ok_answer.starts_with("HTTP/1.1 200 OK\r\n"),
            "{ok_answer:?}"
        );

        // R2 P1#8: the queue-full 503 write attributes the static
        // `/overload` route rather than any caller path (the non-stalling
        // write itself is covered by
        // `backlog_overflow_returns_503_without_stalling_server`).
        server_error::capture_http(
            Service::SpawnNodeGateway,
            "/overload",
            503,
            "busy: gateway worker backlog full",
        );
        // The bounded sink appends on a background flusher; the barrier makes
        // every enqueued line durable in the temp spool before we read it.
        server_error::flush_sink();
        let records = server_error::read_records(tmp.path()).expect("spool records readable");
        let panic_record = records
            .iter()
            .find(|record| record.route == "/__pr444_panic__")
            .expect("the panic produced a spool record");
        assert_eq!(panic_record.service, Service::SpawnNodeGateway);
        assert_eq!(panic_record.status, 500);
        assert!(
            panic_record.summary.contains("panic:") && panic_record.summary.contains("panicky-xyz"),
            "the panic summary carries the message: {}",
            panic_record.summary
        );
        assert!(
            panic_record.summary.contains("http.rs:"),
            "the panic site is attached: {}",
            panic_record.summary
        );
        assert_eq!(panic_record.fingerprint.len(), 16);

        let error_record = records
            .iter()
            .find(|record| record.route == "/__pr444_500__")
            .expect("the 500 response produced a spool record");
        assert_eq!(error_record.service, Service::SpawnNodeGateway);
        assert_eq!(error_record.status, 500);
        assert!(
            error_record.summary.contains("[redacted]"),
            "the DSN password must be redacted: {}",
            error_record.summary
        );
        assert!(
            !error_record.summary.contains("hunter2gw"),
            "the secret must never reach the spool: {}",
            error_record.summary
        );

        assert!(
            records
                .iter()
                .all(|record| record.route != "/__pr444_200__"),
            "a 200 response is not captured: {records:?}"
        );

        let overload_record = records
            .iter()
            .find(|record| record.route == "/overload")
            .expect("the queue-full overload captures the static /overload route");
        assert_eq!(overload_record.service, Service::SpawnNodeGateway);
        assert_eq!(overload_record.status, 503);
        assert!(
            overload_record.summary.contains("backlog full"),
            "the stable overload summary is kept: {}",
            overload_record.summary
        );
    }
}
