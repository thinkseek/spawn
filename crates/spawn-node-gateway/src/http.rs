//! Synchronous HTTP/1.1 server over `std::net` with explicit body framing,
//! streamed file responses, protocol upgrades (`101`), and graceful drain.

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

/// Maximum request-line + header byte budget.
pub const MAX_HEAD: u64 = 16 * 1024;
/// Maximum header count per request.
pub const MAX_HEADERS: usize = 64;
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_mins(1);
/// Default `Cache-Control` applied when a response sets none.
pub const DEFAULT_CACHE_CONTROL: &str = "no-store, no-transform";
const MAX_REQUESTS_PER_CONNECTION: usize = 1000;
const BACKLOG_PER_WORKER: usize = 256;
const MIN_BACKLOG: usize = 1024;
const ACCEPT_LOOK: Duration = Duration::from_millis(250);
const READ_LOOK: Duration = Duration::from_millis(250);
/// Early read cut-off headroom during admin-bridge drain.
pub const DRAIN_HEADROOM: Duration = Duration::from_secs(1);
const IDLE_LOOK: Duration = Duration::from_millis(250);

/// Connection deadlines bounding idle, head, body, and refusal drain waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Maximum idle wait between requests (and before the first).
    pub idle: Duration,
    /// Deadline from first byte to end of request head.
    pub head: Duration,
    /// Base body deadline added to `len / body_min_rate`.
    pub body_base: Duration,
    /// Minimum accepted upload rate in bytes per second.
    pub body_min_rate: u64,
    /// Maximum unread body bytes discarded after a refusal.
    pub drain_bytes: u64,
    /// Maximum time spent discarding an unread refused body.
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
    /// Deadline budget for a body of `len` bytes.
    pub fn body(&self, len: u64) -> Duration {
        self.body_base + Duration::from_secs(len / self.body_min_rate.max(1))
    }
}

#[derive(Clone, Copy)]
struct BodyProgress {
    started: Instant,
    base: Duration,
    min_rate: u64,
    bytes: u64,
}

impl BodyProgress {
    fn deadline(self) -> Instant {
        let extra = self
            .base
            .saturating_add(Duration::from_secs(self.bytes / self.min_rate.max(1)));
        self.started
            .checked_add(extra)
            .unwrap_or_else(|| self.started + Duration::from_hours(1))
    }
}

/// Socket reader enforcing per-read stall timeout, request deadline, and drain cut-off.
pub struct TimedStream {
    stream: TcpStream,
    deadline: Cell<Option<Instant>>,
    progress: Cell<Option<BodyProgress>>,
    last_read_timeout: Option<Duration>,
    stop: Arc<Stop>,
}

impl TimedStream {
    fn set_deadline(&self, after: Duration) {
        self.deadline.set(Some(Instant::now() + after));
        self.progress.set(None);
    }

    fn set_body_progress(&self, timeouts: Timeouts) {
        self.deadline.set(None);
        self.progress.set(Some(BodyProgress {
            started: Instant::now(),
            base: timeouts.body_base,
            min_rate: timeouts.body_min_rate,
            bytes: 0,
        }));
    }
}

impl Read for TimedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let stalled = Instant::now() + READ_TIMEOUT;
        let progress = self.progress.get();
        loop {
            let now = Instant::now();
            let mut until = stalled;
            if let Some(deadline) = self.deadline.get() {
                until = until.min(deadline);
            }
            if let Some(p) = progress {
                until = until.min(p.deadline());
            }
            if let Some(cut) = self.stop.cut() {
                until = until.min(cut);
            }
            if now >= until {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline passed"));
            }
            let timeout = until.saturating_duration_since(now).min(READ_LOOK);
            if self.last_read_timeout != Some(timeout) {
                self.stream.set_read_timeout(Some(timeout))?;
                self.last_read_timeout = Some(timeout);
            }
            match self.stream.read(buf) {
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Ok(read) => {
                    if let Some(mut p) = self.progress.get() {
                        p.bytes = p.bytes.saturating_add(read as u64);
                        self.progress.set(Some(p));
                    }
                    return Ok(read);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Parsed HTTP/1.x request head with lazy, `Content-Length`-bounded body reader.
pub struct Request<'a> {
    /// HTTP request method (`GET`, `POST`, etc.).
    pub method: String,
    /// Exact raw request target.
    pub target: String,
    /// All header lines in wire order, preserving duplicates.
    pub headers: Vec<(String, String)>,
    /// TCP peer IP address.
    pub peer: IpAddr,
    body: io::Take<&'a mut BufReader<TimedStream>>,
    writer: &'a mut TcpStream,
    continue_pending: bool,
    timeouts: Timeouts,
}

impl Request<'_> {
    /// Case-insensitive values for header `name` in wire order.
    pub fn header_values<'s, 'n>(
        &'s self,
        name: &'n str,
    ) -> impl Iterator<Item = &'s str> + use<'s, 'n> {
        self.headers
            .iter()
            .filter(move |(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Count of header lines matching `name`.
    pub fn header_count(&self, name: &str) -> usize {
        self.header_values(name).count()
    }

    /// Single value of header `name`, or `None` when absent or repeated.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut iter = self.header_values(name);
        let first = iter.next()?;
        iter.next().is_none().then_some(first)
    }

    /// True if any comma-separated token of header `name` equals `token` (ASCII case-insensitive).
    pub fn has_header_token(&self, name: &str, token: &str) -> bool {
        self.header_values(name).any(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
    }

    /// Framed body reader; sends `100 Continue` on first access if pending.
    pub fn body(&mut self) -> &mut impl BufRead {
        if self.continue_pending {
            self.continue_pending = false;
            let _ = self.writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        &mut self.body
    }

    /// Framed body bytes still unread.
    pub fn body_remaining(&self) -> u64 {
        self.body.limit()
    }

    /// Arms a small fixed deadline for reading a body prefix such as a meta line.
    pub(crate) fn arm_meta_deadline(&mut self) {
        self.body
            .get_mut()
            .get_mut()
            .set_deadline(self.timeouts.head);
    }

    /// Rearms the progress-rate deadline for the rest of the framed body.
    pub(crate) fn arm_body_progress(&mut self) {
        self.body
            .get_mut()
            .get_mut()
            .set_body_progress(self.timeouts);
    }
}

/// Response payload representation.
pub enum Body {
    /// In-memory byte buffer payload.
    Bytes(Vec<u8>),
    /// Streamed slice of an open file.
    File {
        /// Open file handle to stream from.
        file: File,
        /// Start byte offset in `file`.
        offset: u64,
        /// Exact byte count to stream.
        len: u64,
    },
}

/// Framed HTTP response (`Content-Length` is emitted from `body`).
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Additional response headers.
    pub headers: Vec<(String, String)>,
    /// Payload bytes or streamed file slice.
    pub body: Body,
}

impl Response {
    /// Builds an in-memory response with empty headers.
    pub fn bytes(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Body::Bytes(body),
        }
    }

    /// Appends a response header.
    #[must_use]
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    /// First value of header `name`.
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

fn capture_gateway_response(target: &str, response: &Response) {
    if response.status < 500 {
        return;
    }
    let summary = match &response.body {
        Body::Bytes(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| {
                    v.get("error")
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

/// Bidirectional stream socket handed off after HTTP `101 Switching Protocols`.
pub trait BridgeSocket: Read + Write + AsFd + Send + 'static {
    /// Toggles non-blocking mode on the underlying socket.
    fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()>;
    /// Half-closes the write side (`Shutdown::Write`).
    fn shutdown_write(&self) -> io::Result<()>;
    /// Shuts down both read and write directions.
    fn shutdown_both(&self) -> io::Result<()>;
}

macro_rules! impl_bridge_socket {
    ($ty:path) => {
        impl BridgeSocket for $ty {
            fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
                <$ty>::set_nonblocking(self, nonblocking)
            }
            fn shutdown_write(&self) -> io::Result<()> {
                <$ty>::shutdown(self, std::net::Shutdown::Write)
            }
            fn shutdown_both(&self) -> io::Result<()> {
                <$ty>::shutdown(self, std::net::Shutdown::Both)
            }
        }
    };
}

impl_bridge_socket!(TcpStream);
impl_bridge_socket!(std::os::unix::net::UnixStream);

/// Callback invoked after HTTP `101` flushes with the raw upgraded socket and buffered tail.
pub type UpgradeCallback = Box<dyn FnOnce(Box<dyn BridgeSocket>, Vec<u8>) + Send>;

/// Headers and handoff callback for a validated HTTP `101` upgrade.
pub struct UpgradeResponse {
    /// Headers emitted with `HTTP/1.1 101 Switching Protocols`.
    pub headers: Vec<(String, String)>,
    /// Callback receiving the upgraded socket and any leftover buffered bytes.
    pub on_upgrade: UpgradeCallback,
}

/// Outcome returned by [`Handler::handle_or_upgrade`].
pub enum HandleOutcome {
    /// Standard HTTP response handled inline on the worker.
    Response(Response),
    /// Protocol upgrade (`101`) taking ownership of the socket.
    Upgrade(UpgradeResponse),
}

/// Per-worker request handler.
pub trait Handler: Send {
    /// Handles a standard HTTP request.
    fn handle(&mut self, request: &mut Request<'_>) -> Response;

    /// Handles a request that may upgrade to another protocol.
    fn handle_or_upgrade(&mut self, request: &mut Request<'_>) -> HandleOutcome {
        HandleOutcome::Response(self.handle(request))
    }

    /// Builds the refusal sent when the request head is malformed.
    fn malformed(&mut self, peer: IpAddr) -> Response;
}

#[derive(Debug, Default)]
struct Stop {
    asked: AtomicBool,
    until: OnceLock<Instant>,
    cut: OnceLock<Instant>,
    headroom: Duration,
}

impl Stop {
    fn cutting_early(headroom: Duration) -> Self {
        Self {
            headroom,
            ..Self::default()
        }
    }

    fn ask(&self, until: Instant) {
        let headroom = self
            .headroom
            .min(until.saturating_duration_since(Instant::now()) / 4);
        let _ = self.until.set(until);
        let _ = self.cut.set(until.checked_sub(headroom).unwrap_or(until));
        self.asked.store(true, Ordering::Release);
    }

    fn cut(&self) -> Option<Instant> {
        self.asked().then(|| self.cut.get().copied()).flatten()
    }

    fn asked(&self) -> bool {
        self.asked.load(Ordering::Acquire)
    }

    fn waits(&self, first: bool) -> bool {
        !self.asked() || (first && self.until.get().is_some_and(|u| Instant::now() < *u))
    }
}

/// Running HTTP server handle with address lookup and graceful drain.
pub struct Server {
    addr: SocketAddr,
    stop: Arc<Stop>,
    accepting: JoinHandle<()>,
    workers: Vec<JoinHandle<()>>,
}

impl Server {
    /// Bound socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting and drains active/queued connections up to `within`.
    pub fn drain(self, within: Duration) -> bool {
        let until = Instant::now() + within;
        self.stop.ask(until);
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

/// Serves `listener` with `workers` threads using handlers produced by `make`.
pub fn spawn<H: Handler + 'static, F: Fn() -> H>(
    listener: TcpListener,
    workers: usize,
    timeouts: Timeouts,
    make: F,
) -> io::Result<Server> {
    spawn_cutting_early(listener, workers, timeouts, Duration::ZERO, make)
}

/// Capacity of the shared accept channel for `workers` worker threads: one
/// [`BACKLOG_PER_WORKER`] slot per worker, clamped to at least one worker and
/// floored at [`MIN_BACKLOG`].
fn accept_capacity(workers: usize) -> usize {
    workers
        .max(1)
        .saturating_mul(BACKLOG_PER_WORKER)
        .max(MIN_BACKLOG)
}

/// Like [`spawn`], reserving `headroom` before the drain deadline to cut off streaming reads.
pub fn spawn_cutting_early<H: Handler + 'static, F: Fn() -> H>(
    listener: TcpListener,
    workers: usize,
    timeouts: Timeouts,
    headroom: Duration,
    make: F,
) -> io::Result<Server> {
    let capacity = accept_capacity(workers);
    let workers = workers.max(1);
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(Stop::cutting_early(headroom));
    let (sender, receiver) = sync_channel::<TcpStream>(capacity);
    let receiver = Arc::new(Mutex::new(receiver));
    let mut threads = Vec::with_capacity(workers);
    for index in 0..workers {
        let (rx, st, handler) = (Arc::clone(&receiver), Arc::clone(&stop), make());
        threads.push(
            std::thread::Builder::new()
                .name(format!("gateway-worker-{index}"))
                .spawn(move || worker(&rx, handler, timeouts, &st))?,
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
        if stop.asked() {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) if stream.set_nonblocking(false).is_ok() => {
                match sender.try_send(stream) {
                    Ok(()) => {}
                    Err(TrySendError::Full(stream)) => write_overload_503(stream),
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(err) => {
                eprintln!("spawn-node-gateway: accept: {err}");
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
        let Ok(stream) = receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv()
        else {
            return;
        };
        if let Err(err) = connection(stream, &mut handler, timeouts, stop)
            && !matches!(
                err.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
            )
        {
            eprintln!("spawn-node-gateway: connection: {err}");
        }
    }
}

enum Head {
    Request {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        http10: bool,
    },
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
        progress: Cell::new(None),
        last_read_timeout: None,
        stop: Arc::clone(stop),
    });
    for served in 0..MAX_REQUESTS_PER_CONNECTION {
        if !next_request(&mut reader, timeouts.idle, stop, served == 0)? {
            return Ok(());
        }
        reader.get_ref().set_deadline(timeouts.head);
        let head = read_head(&mut reader)?;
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
                return write_response(&mut writer, handler.malformed(peer), true, false);
            }
        };
        let framed = framed_length(&headers);
        let expect_continue = headers.iter().any(|(n, v)| {
            n.eq_ignore_ascii_case("Expect") && v.eq_ignore_ascii_case("100-continue")
        });
        let head_only = method == "HEAD";
        reader.get_ref().set_body_progress(timeouts);
        let mut request = Request {
            method,
            target: target.clone(),
            headers,
            peer,
            body: (&mut reader).take(framed.unwrap_or(0)),
            writer: &mut writer,
            continue_pending: expect_continue,
            timeouts,
        };
        let wants_close = http10 || request.has_header_token("Connection", "close");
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
                reader.get_ref().set_deadline(timeouts.drain_time);
                let _ = io::copy(&mut reader.take(timeouts.drain_bytes), &mut io::sink());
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
    let _scope = spawn_core::server_error::enter_request_scope(target);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handler.handle_or_upgrade(request)
    })) {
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
    let mut head = String::from("HTTP/1.1 101 Switching Protocols\r\n");
    append_headers(&mut head, &upgrade.headers, true)?;
    head.push_str("\r\n");
    writer.write_all(head.as_bytes())?;
    writer.flush()?;
    let leftover = reader.buffer().to_vec();
    let raw = reader.into_inner().stream;
    let _ = raw.set_read_timeout(None);
    let _ = raw.set_write_timeout(None);
    (upgrade.on_upgrade)(Box::new(raw), leftover);
    Ok(())
}

fn next_request(
    reader: &mut BufReader<TimedStream>,
    idle: Duration,
    stop: &Stop,
    first: bool,
) -> io::Result<bool> {
    let until = Instant::now() + idle;
    loop {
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
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(err) if is_idle_end(&err) => return Ok(false),
            Err(err) => return Err(err),
        }
    }
}

fn framed_length(headers: &[(String, String)]) -> Option<u64> {
    let mut lengths = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("Content-Length"));
    let chunked = headers
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case("Transfer-Encoding"));
    match (lengths.next(), lengths.next(), chunked) {
        (None, None, false) => Some(0),
        (Some((_, v)), None, false)
            if !v.is_empty() && v.len() <= 19 && v.bytes().all(|b| b.is_ascii_digit()) =>
        {
            v.parse().ok()
        }
        _ => None,
    }
}

fn read_head(reader: &mut BufReader<TimedStream>) -> io::Result<Head> {
    let mut budget = reader.by_ref().take(MAX_HEAD);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = match budget.read_until(b'\n', &mut line) {
            Ok(read) => read,
            Err(err) if is_idle_end(&err) => return Ok(Head::Closed),
            Err(err) => return Err(err),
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
    let Some((method, target, http10)) = strip_eol(&line).and_then(parse_request_line) else {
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
            return Ok(Head::Request {
                method,
                target,
                headers,
                http10,
            });
        }
        if headers.len() == MAX_HEADERS {
            return Ok(Head::Malformed);
        }
        let Some(header) = parse_header(text) else {
            return Ok(Head::Malformed);
        };
        headers.push(header);
    }
}

fn is_idle_end(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::UnexpectedEof
    )
}

fn strip_eol(line: &[u8]) -> Option<&str> {
    let line = line.strip_suffix(b"\n")?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    line.iter()
        .all(|&b| b == b'\t' || (b' '..=b'~').contains(&b))
        .then(|| std::str::from_utf8(line).ok())
        .flatten()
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
    if name.is_empty() || !name.bytes().all(is_token_byte) {
        return None;
    }
    Some((
        name.to_string(),
        value.trim_matches([' ', '\t']).to_string(),
    ))
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn append_headers(
    head: &mut String,
    headers: &[(String, String)],
    reject_crlf: bool,
) -> io::Result<()> {
    for (name, value) in headers {
        if reject_crlf && (name.contains(['\r', '\n']) || value.contains(['\r', '\n'])) {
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
    Ok(())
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
    append_headers(&mut head, &response.headers, false)?;
    if response.header_value("Cache-Control").is_none() {
        head.push_str("Cache-Control: ");
        head.push_str(DEFAULT_CACHE_CONTROL);
        head.push_str("\r\n");
    }
    if close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    match response.body {
        _ if head_only => stream.write_all(head.as_bytes())?,
        Body::Bytes(bytes) => {
            if bytes.is_empty() {
                stream.write_all(head.as_bytes())?;
            } else if bytes.len() <= 16 * 1024 {
                let mut combined = head.into_bytes();
                combined.extend_from_slice(&bytes);
                stream.write_all(&combined)?;
            } else {
                stream.write_all(head.as_bytes())?;
                stream.write_all(&bytes)?;
            }
        }
        Body::File {
            mut file,
            offset,
            len,
        } => {
            let mut out = io::BufWriter::with_capacity(64 * 1024, &mut *stream);
            out.write_all(head.as_bytes())?;
            file.seek(SeekFrom::Start(offset))?;
            if io::copy(&mut file.take(len), &mut out)? != len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "artifact shorter than its length",
                ));
            }
            out.flush()?;
        }
    }
    if close {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_timeouts_match_documented_gateway_limits() {
        let timeouts = Timeouts::default();
        assert_eq!(timeouts.idle, Duration::from_secs(65));
        assert_eq!(timeouts.head, Duration::from_secs(10));
        assert_eq!(timeouts.body_base, Duration::from_secs(10));
        assert_eq!(timeouts.body_min_rate, 256 * 1024);
        assert_eq!(timeouts.drain_bytes, 4 * 1024 * 1024);
        assert_eq!(timeouts.drain_time, Duration::from_secs(2));
    }

    #[test]
    fn accept_capacity_scales_with_workers_and_floors_at_minimum() {
        // 64 gateway workers: 64 * 256 = 16384.
        assert_eq!(accept_capacity(64), 16_384);
        // 16 admin workers: 16 * 256 = 4096.
        assert_eq!(accept_capacity(16), 4_096);
        // Zero workers are clamped to one, but the global floor wins.
        assert_eq!(accept_capacity(0), MIN_BACKLOG);
        assert_eq!(accept_capacity(0), 1024);
        // Two workers would yield 512 slots, below the 1024 floor.
        assert_eq!(accept_capacity(2), MIN_BACKLOG);
        assert_eq!(accept_capacity(2), 1024);
    }

    #[test]
    fn overload_503_wire_shape_is_unsigned_and_closes_connection() {
        // The accept-backlog overload path is deliberately unsigned and must
        // stay distinct from the signed `503 busy` protocol refusal.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            write_overload_503(stream);
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).unwrap();
        server.join().unwrap();

        let text = String::from_utf8(raw).unwrap();
        let (head, body) = text
            .split_once("\r\n\r\n")
            .expect("overload response must have a head/body separator");
        let mut lines = head.split("\r\n");
        assert_eq!(lines.next(), Some("HTTP/1.1 503 Service Unavailable"));

        let mut headers: Vec<(String, String)> = Vec::new();
        for line in lines {
            let (name, value) = line.split_once(':').expect("header line");
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
        let header_value = |name: &str| {
            headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };

        assert_eq!(body, "{\"error\":\"service unavailable\"}");
        assert_eq!(header_value("content-type"), Some("application/json"));
        assert_eq!(
            header_value("content-length"),
            Some(body.len().to_string().as_str())
        );
        assert_eq!(header_value("connection"), Some("close"));

        // No diagnostic unavailable-reason header and no node signature
        // headers: this is the unsigned overload surface, not the signed
        // `503 busy` refusal.
        assert!(header_value("x-spawn-unavailable-reason").is_none());
        assert!(header_value("spawn-primary-key").is_none());
        assert!(header_value("spawn-primary-sig").is_none());
        assert!(
            !headers
                .iter()
                .any(|(name, _)| name.starts_with("spawn-") || name.starts_with("x-spawn-")),
            "overload response must not carry any Spawn-* header: {headers:?}"
        );
    }
}
