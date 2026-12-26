//! `GET /api/stream`: Server-Sent Events stream of the fleet log.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::event::GlobalPosition;
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;
use tiny_http::{Method, Request};

use super::auth_token::{AuthPrincipal, Clocks, StreamDeadline, StreamWindow, stream_window};
use super::lock::lock;
use super::stall::RecentStall;
use super::transport::TransportAbort;
use super::{AccessDenied, BAD_REQUEST, not_allowed, parameter, refuse, respond_error};

pub(super) const SSE_SLOTS: usize = 64;
pub(super) const REPLAY_MAX: usize = 500;
pub(super) const STREAMS_PER_PEER: usize = 16;
pub(super) const KEEPALIVE: Duration = Duration::from_secs(15);
pub(super) const PROBE: Duration = Duration::from_millis(500);
pub(super) const PROBE_FRAME: &str = ":\n\n";
pub(super) const CLIENT_BUFFER: usize = 256;
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const RESTART_RETRY: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(250);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
const NO_FLOOR: i64 = -1;
const END_WRITE: Duration = Duration::from_millis(100);
const CHUNKED_END: &str = "0\r\n\r\n";
const WRITER_EXIT: Duration = Duration::from_secs(5);

struct PollWait {
    deadline: Option<Instant>,
    zero_timeout: bool,
}

impl PollWait {
    fn new(page_empty: bool, now: Instant) -> Self {
        Self {
            deadline: page_empty.then(|| now + POLL),
            zero_timeout: !page_empty,
        }
    }

    fn timeout(&self, now: Instant) -> Duration {
        if self.zero_timeout {
            Duration::ZERO
        } else {
            self.deadline
                .map_or(Duration::ZERO, |d| d.saturating_duration_since(now))
        }
    }

    fn repage_after(&self, wake: &spawn_postgres::Hear, now: Instant) -> bool {
        wake.event_wake || wake.drained == 0 || self.deadline.is_none_or(|d| now >= d)
    }

    fn note_drained(&mut self, drained: usize) {
        self.zero_timeout = drained >= spawn_postgres::HEAR_BATCH_MAX;
    }
}

pub(super) fn is_stream(request: &Request) -> bool {
    let url = request.url();
    url.split_once('?').map_or(url, |(path, _)| path) == "/api/stream"
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) id: Option<i64>,
    pub(crate) event: String,
    pub(crate) data: String,
}

impl Frame {
    fn of(entry: &spawn_postgres::LogEntry) -> Self {
        Self {
            id: Some(i64::try_from(entry.position.0).unwrap_or(i64::MAX)),
            event: sse_word(&entry.event_name),
            data: json!({
                "id": entry.position.0,
                "agent_id": entry.agent_id,
                "session_id": entry.session_id,
                "execution_id": entry.execution_id,
                "source": entry.source,
                "event_name": entry.event_name,
                "detail": entry.detail,
                "recorded_at_ms": entry.recorded_at.0,
            })
            .to_string(),
        }
    }

    pub(super) fn note(event: &str, data: &Value) -> Self {
        Self {
            id: None,
            event: event.to_string(),
            data: data.to_string(),
        }
    }

    pub(super) fn render(&self) -> String {
        let id = self.id.map_or_else(String::new, |id| format!("id: {id}\n"));
        format!("{id}event: {}\ndata: {}\n\n", self.event, self.data)
    }
}

fn sse_word(name: &str) -> String {
    let word: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
    if word.is_empty() {
        "message".to_string()
    } else {
        word
    }
}

struct PublishedFrame {
    frame: Arc<Frame>,
    rendered: OnceLock<String>,
    chunked: OnceLock<String>,
}

impl PublishedFrame {
    fn new(frame: Arc<Frame>) -> Self {
        Self {
            frame,
            rendered: OnceLock::new(),
            chunked: OnceLock::new(),
        }
    }

    fn sse_text(&self) -> &str {
        self.rendered.get_or_init(|| self.frame.render())
    }

    fn chunked_text(&self) -> &str {
        self.chunked.get_or_init(|| encode_chunk(self.sse_text()))
    }
}

struct Subscriber {
    send: SyncSender<Arc<PublishedFrame>>,
    alive: Arc<AtomicBool>,
    floor: Arc<AtomicI64>,
}

pub(crate) struct Subscription {
    receive: Receiver<Arc<PublishedFrame>>,
    alive: Arc<AtomicBool>,
    floor: Arc<AtomicI64>,
    restarting: Arc<AtomicBool>,
}

impl Subscription {
    pub(crate) fn floor(&self, sent: i64) {
        self.floor.store(sent.max(0), Ordering::Release);
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<Arc<Frame>, RecvTimeoutError> {
        self.receive
            .recv_timeout(timeout)
            .map(|p| Arc::clone(&p.frame))
    }

    pub(crate) fn restarting(&self) -> bool {
        self.restarting.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn try_iter(&self) -> impl Iterator<Item = Arc<Frame>> + '_ {
        self.receive.try_iter().map(|p| Arc::clone(&p.frame))
    }

    #[cfg(test)]
    pub(super) fn recv(&self) -> Result<Arc<Frame>, std::sync::mpsc::RecvError> {
        self.receive.recv().map(|p| Arc::clone(&p.frame))
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

pub(crate) struct Hub {
    subscribers: Mutex<Vec<Subscriber>>,
    wake: Condvar,
    started: AtomicBool,
    stopped: AtomicBool,
    restarting: Arc<AtomicBool>,
    buffer: usize,
}

#[cfg(test)]
struct Started<'a>(&'a AtomicBool);

#[cfg(test)]
impl Drop for Started<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct ArcStarted(Arc<Hub>);

impl Drop for ArcStarted {
    fn drop(&mut self) {
        self.0.started.store(false, Ordering::Release);
    }
}

impl Hub {
    pub(crate) fn new(buffer: usize) -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
            wake: Condvar::new(),
            started: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            restarting: Arc::new(AtomicBool::new(false)),
            buffer,
        }
    }

    pub(crate) fn subscribe(&self) -> Subscription {
        let (send, receive) = std::sync::mpsc::sync_channel(self.buffer);
        let alive = Arc::new(AtomicBool::new(true));
        let floor = Arc::new(AtomicI64::new(NO_FLOOR));
        let mut subs = lock(&self.subscribers);
        if !self.restarting.load(Ordering::Acquire) {
            subs.push(Subscriber {
                send,
                alive: Arc::clone(&alive),
                floor: Arc::clone(&floor),
            });
            self.wake.notify_all();
        }
        Subscription {
            receive,
            alive,
            floor,
            restarting: Arc::clone(&self.restarting),
        }
    }

    pub(crate) fn close_all(&self) {
        self.restarting.store(true, Ordering::Release);
        lock(&self.subscribers).clear();
        self.wake.notify_all();
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _guard = lock(&self.subscribers);
        self.wake.notify_all();
    }

    fn wait_for_subscriber(&self, timeout: Duration) {
        let subs = lock(&self.subscribers);
        if !subs.is_empty() || self.stopped.load(Ordering::Acquire) {
            return;
        }
        let _ = self.wake.wait_timeout(subs, timeout);
    }

    pub(super) fn start_floor(&self) -> Option<i64> {
        let mut subs = lock(&self.subscribers);
        subs.retain(|s| s.alive.load(Ordering::Acquire));
        let floors: Vec<i64> = subs
            .iter()
            .map(|s| s.floor.load(Ordering::Acquire))
            .collect();
        (!floors.contains(&NO_FLOOR))
            .then(|| floors.into_iter().min())
            .flatten()
    }

    pub(super) fn subscribers(&self) -> usize {
        let mut subs = lock(&self.subscribers);
        subs.retain(|s| s.alive.load(Ordering::Acquire));
        subs.len()
    }

    pub(super) fn publish(&self, frame: &Arc<Frame>) {
        let mut subs = lock(&self.subscribers);
        if subs.is_empty() {
            return;
        }
        let published = Arc::new(PublishedFrame::new(Arc::clone(frame)));
        subs.retain(|s| {
            s.alive.load(Ordering::Acquire)
                && match s.send.try_send(Arc::clone(&published)) {
                    Ok(()) => true,
                    Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
                }
        });
    }

    fn spawn_listener(&self, body: impl FnOnce() + Send + 'static) {
        if let Err(error) = std::thread::Builder::new()
            .name("serve-stream-listen".to_string())
            .spawn(body)
        {
            eprintln!("serve: the stream's listener did not start: {error}");
            self.started.store(false, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub(super) fn start<S: StoreHandle + 'static>(
        &'static self,
        open: impl Fn() -> Result<S, String> + Send + 'static,
    ) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        self.spawn_listener(move || {
            let _started = Started(&self.started);
            listen(self, &open, &|| self.stopped.load(Ordering::Acquire));
        });
    }

    pub(crate) fn start_arc<S: StoreHandle + 'static>(
        self: &Arc<Self>,
        open: impl Fn() -> Result<S, String> + Send + 'static,
    ) {
        if self.stopped.load(Ordering::Acquire) || self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let hub = Arc::clone(self);
        self.spawn_listener(move || {
            let guard = ArcStarted(Arc::clone(&hub));
            listen(&hub, &open, &|| hub.stopped.load(Ordering::Acquire));
            drop(guard);
        });
    }

    #[cfg(test)]
    pub(super) fn started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }
}

pub(crate) trait StoreHandle {
    fn store(&self) -> &PostgresStore;
    fn mark_broken(&self) {}
}

impl StoreHandle for PostgresStore {
    fn store(&self) -> &PostgresStore {
        self
    }
}

impl StoreHandle for super::PooledStore {
    fn store(&self) -> &PostgresStore {
        self
    }
    fn mark_broken(&self) {
        super::PooledStore::mark_broken(self);
    }
}

impl StoreHandle for super::ipc::CheckedOutConn {
    fn store(&self) -> &PostgresStore {
        self
    }
    fn mark_broken(&self) {
        super::ipc::CheckedOutConn::mark_broken(self);
    }
}

pub(crate) fn restart(after_event_id: i64) -> String {
    format!(
        "retry: {}\n{}",
        RESTART_RETRY.as_millis(),
        Frame::note("restart", &json!({ "after_event_id": after_event_id })).render()
    )
}

pub(crate) fn resync(reason: &str, after_event_id: i64, latest_event_id: Option<i64>) -> Frame {
    Frame::note(
        "resync",
        &json!({"reason": reason, "after_event_id": after_event_id, "latest_event_id": latest_event_id}),
    )
}

fn latest(store: &PostgresStore) -> Result<i64, StoreError> {
    store
        .position_before(spawn_core::time::Timestamp(i64::MAX))
        .map(|p| i64::try_from(p.0).unwrap_or(i64::MAX))
}

fn after(store: &PostgresStore, after: i64, limit: usize) -> Result<Vec<Arc<Frame>>, StoreError> {
    store
        .log_after(GlobalPosition(after.unsigned_abs()), limit)
        .map(|entries| entries.iter().map(|e| Arc::new(Frame::of(e))).collect())
}

pub(super) fn cost() -> Frame {
    Frame::note("cost", &json!({}))
}

pub(super) fn listen<S: StoreHandle>(
    hub: &Hub,
    open: &dyn Fn() -> Result<S, String>,
    stop: &dyn Fn() -> bool,
) {
    let (mut cursor, mut backoff, mut said) = (None, BACKOFF_MIN, None);
    while !stop() {
        if hub.subscribers() == 0 {
            cursor = None;
            hub.wait_for_subscriber(Duration::from_millis(50));
            continue;
        }
        let failed = (|| -> Result<(), String> {
            let handle = open()?;
            let store = handle.store();
            let result = (|| -> Result<(), String> {
                let mut listener = store.listen_with_cost().map_err(|e| e.to_string())?;
                let schema = store.cost_record_schema().map_err(|e| e.to_string())?;
                (backoff, said) = (BACKOFF_MIN, None);
                hub.publish(&Arc::new(cost()));
                while !stop() {
                    if hub.subscribers() == 0 {
                        cursor = None;
                        return Ok(());
                    }
                    let Some(from) = cursor.or_else(|| hub.start_floor()) else {
                        let wake = listener
                            .hear(Duration::from_millis(50), &schema)
                            .map_err(|e| e.to_string())?;
                        if wake.cost_changed {
                            hub.publish(&Arc::new(cost()));
                        }
                        continue;
                    };
                    cursor = Some(from);
                    let page = after(store, from, REPLAY_MAX + 1).map_err(|e| e.to_string())?;
                    if page.len() > REPLAY_MAX {
                        let now = latest(store).map_err(|e| e.to_string())?;
                        hub.publish(&Arc::new(resync("stream_reset", from, Some(now))));
                        cursor = Some(now);
                        continue;
                    }
                    for frame in &page {
                        hub.publish(frame);
                        cursor = frame.id.or(cursor);
                    }
                    let mut poll = PollWait::new(page.is_empty(), Instant::now());
                    loop {
                        let wake = listener
                            .hear(poll.timeout(Instant::now()), &schema)
                            .map_err(|e| e.to_string())?;
                        if wake.cost_changed {
                            hub.publish(&Arc::new(cost()));
                        }
                        if poll.repage_after(&wake, Instant::now()) {
                            break;
                        }
                        poll.note_drained(wake.drained);
                    }
                }
                Ok(())
            })();
            if result.is_err() {
                handle.mark_broken();
            }
            result
        })();
        if let Err(error) = failed {
            if said.as_ref() != Some(&error) {
                eprintln!("serve: the stream's listener: {error}; connecting again");
            }
            said = Some(error);
            let until = Instant::now() + backoff;
            while Instant::now() < until && !stop() {
                std::thread::sleep(Duration::from_millis(50));
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }
}

pub(crate) fn cursor(last_event_id: Option<&str>, query: &str) -> Result<Option<i64>, String> {
    let (after, alias) = (
        parameter(query, "after"),
        parameter(query, "after_event_id"),
    );
    if after.is_some() && alias.is_some() {
        return Err(format!(
            "{BAD_REQUEST}give the cursor as ?after= or ?after_event_id=, not both"
        ));
    }
    let parse = |text: &str| {
        text.parse::<i64>()
            .ok()
            .filter(|id| *id >= 0)
            .ok_or_else(|| format!("{BAD_REQUEST}bad event id {text:?}"))
    };
    let named = after.or(alias);
    if let Some(text) = named {
        parse(text)?;
    }
    last_event_id
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or(named)
        .map(parse)
        .transpose()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmitOutcome {
    Sent,
    Expired,
    WriteFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Expired,
    Resynced,
    Failed,
    Restarted,
}

fn encode_chunk(text: &str) -> String {
    format!("{:x}\r\n{text}\r\n", text.len())
}

fn emit_raw_bounded(writer: &mut TimedWriter, text: &str, deadline: StreamDeadline) -> EmitOutcome {
    let sent = match stream_window(deadline, Clocks::now()) {
        StreamWindow::Expired => return EmitOutcome::Expired,
        StreamWindow::Unbounded => writer.emit(text).is_ok(),
        StreamWindow::Remaining(rem) => writer.emit_within(text, rem).is_ok(),
    };
    if sent {
        EmitOutcome::Sent
    } else {
        EmitOutcome::WriteFailed
    }
}

fn emit_sse_bounded(
    writer: &mut TimedWriter,
    text: &str,
    chunked: bool,
    deadline: StreamDeadline,
) -> EmitOutcome {
    if text.is_empty() {
        return EmitOutcome::Sent;
    }
    if chunked {
        emit_raw_bounded(writer, &encode_chunk(text), deadline)
    } else {
        emit_raw_bounded(writer, text, deadline)
    }
}

fn finish_chunked(mut writer: TimedWriter, chunked: bool, ended: Ended) {
    let end = if chunked { CHUNKED_END } else { "" };
    if ended == Ended::Expired {
        writer.end_at_deadline(end);
    } else if chunked {
        let _ = writer.emit_within(end, END_WRITE);
    }
}

fn stream_head(chunked: bool) -> String {
    if chunked {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
             Cache-Control: no-cache, no-store\r\nConnection: close\r\n\
             Transfer-Encoding: chunked\r\nX-Accel-Buffering: no\r\n\r\n{}",
            encode_chunk("retry: 3000\n\n")
        )
    } else {
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-cache, no-store\r\nConnection: close\r\n\
         X-Accel-Buffering: no\r\n\r\nretry: 3000\n\n"
            .to_string()
    }
}

fn outcome_to_ended(outcome: EmitOutcome, on_sent: Ended) -> Ended {
    match outcome {
        EmitOutcome::Sent => on_sent,
        EmitOutcome::Expired => Ended::Expired,
        EmitOutcome::WriteFailed => Ended::Failed,
    }
}

fn pump_live_frames(
    live: &Subscription,
    writer: &mut TimedWriter,
    mut sent: i64,
    keepalive: Duration,
    chunked: bool,
    deadline: StreamDeadline,
) -> Ended {
    let probe = PROBE.min(keepalive);
    let mut said = Instant::now();
    loop {
        let wait = match stream_window(deadline, Clocks::now()) {
            StreamWindow::Expired => return Ended::Expired,
            StreamWindow::Unbounded => probe,
            StreamWindow::Remaining(rem) => probe.min(rem),
        };
        match live.receive.recv_timeout(wait) {
            Ok(published) => {
                if published.frame.id.is_some_and(|id| id <= sent) {
                    continue;
                }
                sent = published.frame.id.unwrap_or(sent);
                let wire = if chunked {
                    published.chunked_text()
                } else {
                    published.sse_text()
                };
                match emit_raw_bounded(writer, wire, deadline) {
                    EmitOutcome::Sent => said = Instant::now(),
                    EmitOutcome::Expired => return Ended::Expired,
                    EmitOutcome::WriteFailed => return Ended::Failed,
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                match stream_window(deadline, Clocks::now()) {
                    StreamWindow::Expired => return Ended::Expired,
                    StreamWindow::Remaining(left) if left <= probe => continue,
                    StreamWindow::Remaining(_) | StreamWindow::Unbounded => {}
                }
                let text = if said.elapsed() >= keepalive {
                    said = Instant::now();
                    ": keepalive\n\n"
                } else {
                    PROBE_FRAME
                };
                match emit_sse_bounded(writer, text, chunked, deadline) {
                    EmitOutcome::Sent => {}
                    EmitOutcome::Expired => return Ended::Expired,
                    EmitOutcome::WriteFailed => return Ended::Failed,
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let (text, ended) = if live.restarting() {
                    (restart(sent), Ended::Restarted)
                } else {
                    (
                        resync("slow_consumer", sent, None).render(),
                        Ended::Resynced,
                    )
                };
                return outcome_to_ended(emit_sse_bounded(writer, &text, chunked, deadline), ended);
            }
        }
    }
}

fn deadline_expired(deadline: StreamDeadline) -> bool {
    stream_window(deadline, Clocks::now()) == StreamWindow::Expired
}

pub(super) fn stream(
    request: Request,
    query: &str,
    principal: &AuthPrincipal,
    shared: &super::Shared,
) -> Result<(), String> {
    let deadline = principal.stream_deadline(Instant::now());
    let Some(client) = shared.peers.client(&request) else {
        return Ok(());
    };
    let abort = Some(client.abort);
    let pools = shared.pools.clone();
    let open_reader = || -> Result<super::PooledStore, String> {
        match &pools {
            Ok(Some(pools)) => super::checkout_pooled(&pools.reader),
            _ => super::open_store(),
        }
    };
    let fallback_hub;
    let hub = if let Ok(Some(ref active_pools)) = pools {
        if *request.method() == Method::Get
            && cursor(super::header(&request, "Last-Event-ID"), query).is_ok()
            && !deadline_expired(deadline)
        {
            active_pools.ensure_stream_listener();
        }
        &active_pools.events_hub
    } else {
        fallback_hub = Hub::new(CLIENT_BUFFER);
        &fallback_hub
    };
    serve_stream(
        request,
        query,
        deadline,
        hub,
        &open_reader,
        KEEPALIVE,
        abort,
    )
}

pub(super) fn serve_stream<S: StoreHandle>(
    request: Request,
    query: &str,
    deadline: StreamDeadline,
    hub: &Hub,
    open: &dyn Fn() -> Result<S, String>,
    keepalive: Duration,
    abort: Option<TransportAbort>,
) -> Result<(), String> {
    if *request.method() != Method::Get {
        return request
            .respond(not_allowed("GET"))
            .map_err(|e| e.to_string());
    }
    let wanted = match cursor(super::header(&request, "Last-Event-ID"), query) {
        Ok(w) => w,
        Err(error) => return respond_error(request, 400, &error),
    };
    if deadline_expired(deadline) {
        return refuse(request, AccessDenied::Unauthorized, None);
    }
    let live = hub.subscribe();
    let store = match open() {
        Ok(s) => s,
        Err(error) => {
            let status = if error.starts_with(super::BUSY) {
                503
            } else {
                500
            };
            return respond_error(request, status, &error);
        }
    };
    let (first, sent) = match catch_up(store.store(), wanted) {
        Ok(caught) => caught,
        Err(error) => {
            store.mark_broken();
            return respond_error(request, 500, &error);
        }
    };
    drop(store);
    if deadline_expired(deadline) {
        return refuse(request, AccessDenied::Unauthorized, None);
    }
    live.floor(sent);
    if let Some(abort) = &abort {
        abort.bound(deadline);
    }
    let chunked = *request.http_version() >= tiny_http::HTTPVersion(1, 1);
    let mut writer = TimedWriter::new(request.into_writer(), WRITE_TIMEOUT, abort);
    if emit_raw_bounded(&mut writer, &stream_head(chunked), deadline) != EmitOutcome::Sent {
        return Ok(());
    }
    for frame in &first {
        match emit_sse_bounded(&mut writer, &frame.render(), chunked, deadline) {
            EmitOutcome::Sent => {}
            EmitOutcome::Expired => {
                finish_chunked(writer, chunked, Ended::Expired);
                return Ok(());
            }
            EmitOutcome::WriteFailed => return Ok(()),
        }
    }
    match pump_live_frames(&live, &mut writer, sent, keepalive, chunked, deadline) {
        Ended::Failed => {}
        ended @ (Ended::Expired | Ended::Resynced | Ended::Restarted) => {
            finish_chunked(writer, chunked, ended);
        }
    }
    Ok(())
}

pub(super) struct TimedWriter {
    chunks: Option<SyncSender<Vec<u8>>>,
    done: Receiver<std::io::Result<()>>,
    timeout: Duration,
    abort: Option<TransportAbort>,
}

impl TimedWriter {
    pub(super) fn new(
        mut writer: Box<dyn Write + Send>,
        timeout: Duration,
        abort: Option<TransportAbort>,
    ) -> Self {
        let (chunks, take) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        let (report, done) = std::sync::mpsc::sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("serve-stream-write".to_string())
            .spawn(move || {
                for chunk in take {
                    let written = writer.write_all(&chunk).and_then(|()| writer.flush());
                    let failed = written.is_err();
                    if report.send(written).is_err() || failed {
                        return;
                    }
                }
            });
        Self {
            chunks: Some(chunks),
            done,
            timeout,
            abort,
        }
    }

    pub(super) fn emit(&mut self, text: &str) -> std::io::Result<()> {
        self.emit_within(text, self.timeout)
    }

    pub(super) fn emit_within(&mut self, text: &str, timeout: Duration) -> std::io::Result<()> {
        let gone =
            || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the stream's writer ended");
        if self.abort.as_ref().is_some_and(TransportAbort::severed) {
            return Err(gone());
        }
        self.chunks
            .as_ref()
            .ok_or_else(gone)?
            .try_send(text.as_bytes().to_vec())
            .map_err(|_| gone())?;
        match self.done.recv_timeout(self.timeout.min(timeout)) {
            Ok(written) => written,
            Err(RecvTimeoutError::Timeout) => {
                self.chunks = None;
                if let Some(abort) = &self.abort {
                    abort.abort();
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the page took no write in time",
                ))
            }
            Err(RecvTimeoutError::Disconnected) => Err(gone()),
        }
    }

    pub(super) fn end_at_deadline(mut self, last: &'static str) {
        match &self.abort {
            Some(abort) => abort.finish(last.as_bytes()),
            None if last.is_empty() => {}
            None => {
                let _ = self.emit_within(last, END_WRITE);
            }
        }
    }

    fn close(&mut self) {
        self.chunks = None;
        if self.abort.is_none() {
            return;
        }
        let until = Instant::now() + WRITER_EXIT;
        loop {
            match self
                .done
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    eprintln!("serve: a stream's writer did not end within {WRITER_EXIT:?}");
                    return;
                }
            }
        }
    }
}

impl Drop for TimedWriter {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) fn catch_up_store(
    store: &PostgresStore,
    wanted: Option<i64>,
) -> Result<(Vec<Arc<Frame>>, i64), StoreError> {
    let now = latest(store)?;
    let mut frames = Vec::new();
    let mut sent = now;
    if let Some(wanted) = wanted {
        if wanted > now {
            frames.push(Arc::new(resync("cursor_ahead", wanted, Some(now))));
        } else {
            let page = after(store, wanted, REPLAY_MAX + 1)?;
            if page.len() > REPLAY_MAX {
                frames.push(Arc::new(resync("behind", wanted, Some(now))));
            } else {
                sent = page.last().and_then(|f| f.id).unwrap_or(wanted).max(now);
                frames.extend(page);
            }
        }
    }
    let replayed = frames.iter().filter(|f| f.id.is_some()).count();
    let ready = ready_payload(now, replayed, super::stall::recent());
    frames.insert(0, Arc::new(Frame::note("ready", &ready)));
    Ok((frames, sent))
}

fn ready_payload(now: i64, replayed: usize, stall: Option<RecentStall>) -> Value {
    let mut ready = json!({"latest_event_id": now, "replayed": replayed});
    if let Some(stall) = stall {
        ready["recent_stall"] = json!(stall);
    }
    ready
}

pub(super) fn catch_up(
    store: &PostgresStore,
    wanted: Option<i64>,
) -> Result<(Vec<Arc<Frame>>, i64), String> {
    catch_up_store(store, wanted).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
