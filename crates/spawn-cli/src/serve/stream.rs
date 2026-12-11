//! `GET /api/stream`: the log as it is written, as Server-Sent Events
//! (issue #91 P1a), so a page follows the fleet without polling.
//!
//! - Its own slots. A stream lives as long as its page, so it never holds
//!   one of the requests' [`super::MAX_IN_FLIGHT`] slots: `serve` hands a
//!   `GET /api/stream` one of [`SSE_SLOTS`] instead, and answers 503 when
//!   those are all taken ([`is_stream`], `serve_requests`). One client
//!   address that is not loopback holds at most [`STREAMS_PER_PEER`] of
//!   them (503 `too many streams from this address` past that), so a far
//!   client cannot take them all; loopback clients count only toward
//!   [`SSE_SLOTS`]. Every other request is served exactly as before,
//!   however many pages stream.
//! - One listener. A single background thread ([`Hub::start`]) holds `LISTEN
//!   spawn_events` on a connection of the read-only `spawn_reader` login
//!   (`open_store`'s), reads each new event once through the reader's
//!   `log_after` and fans it out to every stream. A notification is only a
//!   hint: the thread also reads every [`POLL`] while anyone streams, from
//!   its own cursor, so nothing a lost notification would have announced is
//!   missed. A connection that fails is made again after a pause that
//!   doubles from [`BACKOFF_MIN`] to [`BACKOFF_MAX`]; the events written
//!   meanwhile are read from the cursor when it is back (at most
//!   [`REPLAY_MAX`]; past that every stream is told `resync`).
//! - Bounded fan-out. Each stream has a channel of [`CLIENT_BUFFER`]
//!   frames; the listener only ever `try_send`s, so a slow or dead page
//!   never stalls it, nor PostgreSQL: a stream whose channel is full is
//!   dropped, told `resync` and closed (the page reconnects with its
//!   cursor).
//! - The read guard is every API read's (`access`: the bearer header or
//!   `?token=`, `SPAWN_SERVE_LOCAL_OPEN`, `SPAWN_SERVE_OPEN_NETWORKS`), and
//!   only GET is taken (405 otherwise).
//! - Catch-up. `Last-Event-ID` (the browser's own reconnect), else
//!   `?after=<id>` (the cursor `/api/events` and `/api/sessions/<id>` take;
//!   `?after_event_id=<id>` is its alias, both at once a 400, as is a value
//!   that is no whole number at least 0) replays the events after that id, at most
//!   [`REPLAY_MAX`], before the live ones, none twice; a cursor further
//!   behind than that (or one the log never reached: a reset log) is told
//!   `event: resync` and the stream goes on live from now. Without a cursor
//!   it starts live. Every `resync` is `{"reason", "after_event_id",
//!   "latest_event_id"}` ([`resync`]): `reason` `behind` (past
//!   [`REPLAY_MAX`]), `cursor_ahead` (past the log's end), `stream_reset`
//!   (the listener fell more than [`REPLAY_MAX`] behind, a long reconnect)
//!   or `slow_consumer` (its channel overflowed; `latest_event_id` null),
//!   `after_event_id` the cursor it could not go on from.
//! - No event after a catch-up is skipped: each stream hands the listener
//!   the id it caught up to, its own floor ([`Subscription::floor`]), and a
//!   listener with no cursor (nobody streamed) starts, once every stream
//!   there is has handed its floor, from the lowest ([`Hub::start_floor`]),
//!   never from the log's end, which may already hold a stream's first
//!   live event. A floor leaves with its stream: one that connected and
//!   dropped moves no later stream's start.
//! - A page that stops reading ends its stream after [`WRITE_TIMEOUT`]
//!   ([`TimedWriter`]), and its connection is reset then
//!   ([`TransportAbort::abort`]): the write that waited is not finished
//!   later. A page that is gone (closed, reset: `SO_LINGER=0`) is found
//!   by the next write (the front door says so,
//!   [`TransportAbort::severed`]), and a quiet stream writes a 3-byte comment
//!   probe `:` every [`PROBE`] (500 ms: few wakeups for a phone's PWA, and
//!   well inside the page's `retry: 3000`), so a gone page frees its slot,
//!   its writer and its socket within about a second, never after a whole
//!   [`KEEPALIVE`]
//!   (N252: 64 reset streams held every slot ~16 s, and the pages'
//!   3-second reconnects found 503). The probe reads nothing: the database
//!   is not asked. A stream that ends is pruned from the hub at once;
//!   a listener whose thread ends (a panic included) is started again by
//!   the next stream.
//! - Frames: first `retry: 3000` and `event: ready` (`{"latest_event_id",
//!   "replayed"}`), then one per event, `id: <event id>\nevent: <its
//!   name>\ndata: <json>\n\n`, the JSON what `/api/events` lists for it
//!   (`{id, agent_id, session_id, execution_id, source, event_name, detail,
//!   recorded_at_ms}`), the probe comment `:` every [`PROBE`] with nothing
//!   to say, and the comment `: keepalive` in its place every
//!   [`KEEPALIVE`] of quiet; and `event: cost` (`{}`, no id: no event of
//!   the log, [`cost`]) once a cost fold changed the cost record
//!   (`/api/hardware`'s tokens and dollars). The fold notifies `spawn_cost`
//!   with the record's schema as it commits, after the `model.usage`
//!   frames it folded (which may reach a page before the fold); the
//!   listener hears its own schema's on its own connection, and sends one
//!   each time it starts listening (a fold before, unheard: a page's first
//!   read, a lost connection). A stream opened with
//!   [`AuthPrincipal::ReadOnlyViewer`] closes automatically at its
//!   `expires_at_ms` deadline so expired viewer
//!   tokens receive no post-expiry events or probes. A stream opened by a
//!   device (`sd1.`) closes `DEVICE_STREAM_WINDOW` after it opens, so a
//!   device revoked meanwhile receives nothing past that; the page reconnects
//!   from its cursor and is verified again, against the store itself
//!   ([`AuthPrincipal::stream_deadline`]). That window is measured on the
//!   monotonic clock, so setting the system's time does not lengthen it.
//! - The deadline is the connection's, not only the stream's: the front
//!   door holds it too ([`TransportAbort::bound`], before the stream's
//!   first byte), and passes nothing on past it. A stream ends in order at
//!   its deadline (the chunked end `0`, then the close) only when nothing
//!   of it is still on its way to the page: the end is the front door's to
//!   give ([`TransportAbort::finish`]), and it gives it only then. A frame
//!   written in time that the page had not been handed by the deadline (it
//!   waits at the front door, or on the way there) is dropped and the
//!   connection reset, with no end in order; so is a write that still
//!   waits for the page at the deadline. No byte of such a frame reaches
//!   the page afterwards, whenever it reads again. A quiet stream writes
//!   its last probe at least [`PROBE`] before its deadline, so none is on
//!   its way to the page when the deadline comes.
//! - A restart ([`Hub::close_all`], SIGTERM's drain) ends every stream in
//!   order: what its channel holds is sent, then `retry: 250` and `event:
//!   restart` (`{"after_event_id"}`, [`restart`]) and the end. The page
//!   reconnects a quarter second later, into the socket's queue that the
//!   next serve takes over, and its `Last-Event-ID` (the restart frame
//!   carries no id) replays what came meanwhile, at most [`REPLAY_MAX`].

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::event::GlobalPosition;
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;
use tiny_http::{Method, Request};

use super::auth_token::{AuthPrincipal, Clocks, StreamDeadline, StreamWindow, stream_window};
use super::stall::RecentStall;
use super::transport::TransportAbort;
use super::{AccessDenied, BAD_REQUEST, json_response, not_allowed, parameter, refuse};

/// Streams served at once, beside the requests' own slots.
pub(super) const SSE_SLOTS: usize = 64;
/// The most events one catch-up replays (and the listener reads after a
/// reconnect) before it says `resync` instead.
pub(super) const REPLAY_MAX: usize = 500;
/// The streams one client address that is not loopback holds at once (as
/// `nodes/relay.rs`'s `PER_PEER`).
pub(super) const STREAMS_PER_PEER: usize = 16;
/// Between two keepalive comments of a quiet stream.
pub(super) const KEEPALIVE: Duration = Duration::from_secs(15);
/// Between two probe comments (`:`) of a quiet stream: each is a write,
/// which fails once the page is gone, so the stream ends and frees its slot
/// (module doc).
pub(super) const PROBE: Duration = Duration::from_millis(500);
/// A probe on the wire: a comment line and a blank line, which a browser's
/// `EventSource` reads as nothing.
pub(super) const PROBE_FRAME: &str = ":\n\n";
/// The frames a stream's channel holds before the stream is dropped.
pub(super) const CLIENT_BUFFER: usize = 256;
/// The listener's read of the log while anyone streams, notified or not.
const POLL: Duration = Duration::from_millis(250);

/// The wait budget of one log re-page cycle in [`listen`] (R2-3).
///
/// After a non-empty catch-up page the first `hear` is a non-blocking drain
/// (`Duration::ZERO`) of notices already queued; that pass then re-pages the
/// authoritative log immediately (its `deadline` is `None`, so
/// [`PollWait::repage_after`] always ends the cycle). For an empty page the
/// cycle opens an ABSOLUTE deadline `POLL` ahead: every `hear` waits only for
/// the time left on that deadline, and a pass holding only cost/foreign
/// notices shrinks the next wait (`note_drained`) instead of restarting a
/// fresh `POLL`. Continuous cost-only notices less than `POLL` apart can
/// therefore never starve the event-log re-page past `POLL`.
struct PollWait {
    /// Absolute end of the quiet wait; `None` for the non-empty-page drain
    /// that re-pages after its first pass.
    deadline: Option<Instant>,
    /// The next `hear` uses `Duration::ZERO`: the initial non-empty drain,
    /// or an immediate re-drain after a full [`spawn_postgres::HEAR_BATCH_MAX`]
    /// batch left more notices buffered.
    zero_timeout: bool,
}

impl PollWait {
    fn new(page_empty: bool, now: Instant) -> Self {
        Self {
            deadline: page_empty.then(|| now + POLL),
            zero_timeout: !page_empty,
        }
    }

    /// The timeout to pass to the next [`spawn_postgres::Listener::hear`].
    fn timeout(&self, now: Instant) -> Duration {
        if self.zero_timeout {
            Duration::ZERO
        } else {
            self.deadline.map_or(Duration::ZERO, |deadline| {
                deadline.saturating_duration_since(now)
            })
        }
    }

    /// Whether the cycle must re-page the committed watermark after this
    /// pass: an `spawn_events` notice, a quiet timeout with no notices at
    /// all, or the absolute `POLL` deadline reached even though every pass
    /// so far held only cost/foreign notices.
    fn repage_after(&self, wake: &spawn_postgres::Hear, now: Instant) -> bool {
        wake.event_wake || wake.drained == 0 || self.deadline.is_none_or(|deadline| now >= deadline)
    }

    /// Record a pass that did not end the cycle. A full batch may have left
    /// more notices buffered, so drain again without waiting; a partial batch
    /// returns to the deadline-bounded quiet wait.
    fn note_drained(&mut self, drained: usize) {
        self.zero_timeout = drained >= spawn_postgres::HEAR_BATCH_MAX;
    }
}

/// The longest one write to a page may take: a page that stops reading
/// (its socket buffer full) ends its stream after this, never holding a
/// stream slot until the kernel gives up on the connection.
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How soon a page comes back after its stream ended for a restart
/// ([`restart`]): the next serve takes its connection from the socket's
/// queue.
pub(super) const RESTART_RETRY: Duration = Duration::from_millis(250);
/// The listener's pauses after a failed connection.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Whether a request is a stream's (it takes one of [`SSE_SLOTS`]).
pub(super) fn is_stream(request: &Request) -> bool {
    let url = request.url();
    url.split_once('?').map_or(url, |(path, _)| path) == "/api/stream"
}

/// One SSE frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) id: Option<i64>,
    pub(crate) event: String,
    pub(crate) data: String,
}

impl Frame {
    /// An event of the log as `/api/events` lists it.
    fn of(entry: &spawn_postgres::LogEntry) -> Self {
        let id = i64::try_from(entry.position.0).unwrap_or(i64::MAX);
        Self {
            id: Some(id),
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

    /// A frame of Spawn's own (`ready`, `resync`), with no id.
    pub(super) fn note(event: &str, data: &Value) -> Self {
        Self {
            id: None,
            event: event.to_string(),
            data: data.to_string(),
        }
    }

    /// As the wire carries it. `data` is one line of JSON (serde never
    /// writes a raw line end), so one `data:` field holds it.
    pub(super) fn render(&self) -> String {
        let id = self.id.map_or_else(String::new, |id| format!("id: {id}\n"));
        format!("{id}event: {}\ndata: {}\n\n", self.event, self.data)
    }
}

/// An event name as an SSE `event:` field: no line end or control
/// character can end the field early (a name is the engine's or Spawn's,
/// never a person's, but the wire is not trusted to that).
fn sse_word(name: &str) -> String {
    let word: String = name
        .chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect();
    if word.is_empty() {
        "message".to_string()
    } else {
        word
    }
}

/// Shared hub-published frame caching wire SSE text and chunked wire bytes
/// across subscribers so multi-tab fan-out renders each event at most once.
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

/// A stream's floor not handed yet (its catch-up not read).
const NO_FLOOR: i64 = -1;

/// One stream's place in the hub: its channel's sending end, whether the
/// stream still reads it (its [`Subscription`] not dropped), and the id its
/// catch-up reached ([`Subscription::floor`]; [`NO_FLOOR`] until then).
struct Subscriber {
    send: SyncSender<Arc<PublishedFrame>>,
    alive: Arc<AtomicBool>,
    floor: Arc<AtomicI64>,
}

/// A stream's end of its channel. Dropping it (the stream ended, however
/// it ended) marks it gone at once, so the hub prunes it at its next look
/// rather than at its next frame.
pub(crate) struct Subscription {
    receive: Receiver<Arc<PublishedFrame>>,
    alive: Arc<AtomicBool>,
    floor: Arc<AtomicI64>,
    /// The hub's: set once serve restarts ([`Hub::close_all`]).
    restarting: Arc<AtomicBool>,
}

impl Subscription {
    /// This stream caught up to `sent`: a listener with no cursor starts
    /// no later than the lowest floor of the streams there are, so no
    /// event after this stream's catch-up is skipped. The floor is this
    /// stream's own and leaves the hub with it: a stream gone before the
    /// listener read its floor moves no one's start.
    pub(crate) fn floor(&self, sent: i64) {
        self.floor.store(sent.max(0), Ordering::Release);
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<Arc<Frame>, RecvTimeoutError> {
        self.receive
            .recv_timeout(timeout)
            .map(|published| Arc::clone(&published.frame))
    }

    fn recv_published_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Arc<PublishedFrame>, RecvTimeoutError> {
        self.receive.recv_timeout(timeout)
    }

    /// Whether the channel ended because serve restarts
    /// ([`Hub::close_all`]), not because this stream fell behind: it is told
    /// `event: restart` ([`restart`]), not `resync`.
    pub(crate) fn restarting(&self) -> bool {
        self.restarting.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn try_iter(&self) -> impl Iterator<Item = Arc<Frame>> + '_ {
        self.receive
            .try_iter()
            .map(|published| Arc::clone(&published.frame))
    }

    #[cfg(test)]
    pub(super) fn recv(&self) -> Result<Arc<Frame>, std::sync::mpsc::RecvError> {
        self.receive
            .recv()
            .map(|published| Arc::clone(&published.frame))
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

/// The streams' fan-out: each stream's channel and floor, and the
/// listener's state.
pub(crate) struct Hub {
    subscribers: Mutex<Vec<Subscriber>>,
    wake: Condvar,
    started: AtomicBool,
    stopped: AtomicBool,
    /// Set once by [`Hub::close_all`]; every [`Subscription`] reads it.
    restarting: Arc<AtomicBool>,
    buffer: usize,
}

/// Clears the hub's `started` when the listener's thread ends, a panic
/// included, so the next stream starts it again.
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

    /// A new stream's channel. Once serve restarts ([`Hub::close_all`]) it
    /// is ended at once: the stream is told `event: restart`.
    pub(crate) fn subscribe(&self) -> Subscription {
        let (send, receive) = std::sync::mpsc::sync_channel(self.buffer);
        let alive = Arc::new(AtomicBool::new(true));
        let floor = Arc::new(AtomicI64::new(NO_FLOOR));
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Read under the lock `close_all` clears under: no stream joins after it.
        if !self.restarting.load(Ordering::Acquire) {
            subscribers.push(Subscriber {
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

    /// End every stream so its page comes back to the next serve (SIGTERM's
    /// drain): each sends what its channel holds, then `event: restart`
    /// ([`restart`]) and its end; a stream that subscribes later is ended
    /// the same way at once.
    pub(crate) fn close_all(&self) {
        self.restarting.store(true, Ordering::Release);
        // Each sending end dropped: a channel's frames, then its end.
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.wake.notify_all();
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _guard = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.wake.notify_all();
    }

    fn wait_for_subscriber(&self, timeout: Duration) {
        let subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !subscribers.is_empty() || self.stopped.load(Ordering::Acquire) {
            return;
        }
        let _ = self.wake.wait_timeout(subscribers, timeout);
    }

    /// Where a listener with no cursor starts: the lowest floor of the
    /// streams there are (those gone pruned first), once every one of them
    /// has handed its floor; `None` while one has not (its catch-up is
    /// still read: starting without it could skip an event it did not
    /// read) or nobody streams.
    pub(super) fn start_floor(&self) -> Option<i64> {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        subscribers.retain(|subscriber| subscriber.alive.load(Ordering::Acquire));
        let floors: Vec<i64> = subscribers
            .iter()
            .map(|subscriber| subscriber.floor.load(Ordering::Acquire))
            .collect();
        if floors.contains(&NO_FLOOR) {
            None
        } else {
            floors.into_iter().min()
        }
    }

    /// The streams subscribed now, those gone pruned first.
    pub(super) fn subscribers(&self) -> usize {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        subscribers.retain(|subscriber| subscriber.alive.load(Ordering::Acquire));
        subscribers.len()
    }

    /// Hand `frame` to every stream without waiting: one whose channel is
    /// full (a slow page) or closed (a page gone) is dropped.
    pub(super) fn publish(&self, frame: &Arc<Frame>) {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if subscribers.is_empty() {
            return;
        }
        let published = Arc::new(PublishedFrame::new(Arc::clone(frame)));
        subscribers.retain(|subscriber| {
            subscriber.alive.load(Ordering::Acquire)
                && match subscriber.send.try_send(Arc::clone(&published)) {
                    Ok(()) => true,
                    Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
                }
        });
    }

    /// Start the listener once, its connections made by `open`; started
    /// again by a later stream if its thread ever ends.
    #[cfg(test)]
    pub(super) fn start<S: StoreHandle + 'static>(
        &'static self,
        open: impl Fn() -> Result<S, String> + Send + 'static,
    ) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("serve-stream-listen".to_string())
            .spawn(move || {
                let _started = Started(&self.started);
                listen(self, &open, &|| self.stopped.load(Ordering::Acquire));
            });
        if let Err(error) = spawned {
            eprintln!("serve: the stream's listener did not start: {error}");
            self.started.store(false, Ordering::Release);
        }
    }

    pub(crate) fn start_arc<S: StoreHandle + 'static>(
        self: &Arc<Self>,
        open: impl Fn() -> Result<S, String> + Send + 'static,
    ) {
        if self.stopped.load(Ordering::Acquire) || self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("serve-stream-listen".to_string())
            .spawn(move || {
                let guard = ArcStarted(Arc::clone(&hub));
                listen(&hub, &open, &|| hub.stopped.load(Ordering::Acquire));
                drop(guard);
            });
        if let Err(error) = spawned {
            eprintln!("serve: the stream's listener did not start: {error}");
            self.started.store(false, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub(super) fn started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }
}

/// Abstract handle over a [`PostgresStore`] (pooled in production, direct in tests)
/// so stream listeners and catch-up can evict broken pooled connections on error.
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

/// The last frame of a stream ended for a restart ([`Hub::close_all`]):
/// `retry:` [`RESTART_RETRY`], so the page reconnects at once, then `event:
/// restart` with the id it caught up to. No `id:` line, so the page's
/// `Last-Event-ID` stays its last event's and its reconnect replays from
/// there.
pub(crate) fn restart(after_event_id: i64) -> String {
    format!(
        "retry: {}\n{}",
        RESTART_RETRY.as_millis(),
        Frame::note("restart", &json!({ "after_event_id": after_event_id })).render()
    )
}

/// A `resync` frame: always `{reason, after_event_id, latest_event_id}`,
/// `latest_event_id` null where it was not read (module doc).
pub(crate) fn resync(reason: &str, after_event_id: i64, latest_event_id: Option<i64>) -> Frame {
    Frame::note(
        "resync",
        &json!({"reason": reason, "after_event_id": after_event_id,
                "latest_event_id": latest_event_id}),
    )
}

/// The latest event's id, through the reader (`position_before` the end
/// of time: the last position).
fn latest(store: &PostgresStore) -> Result<i64, StoreError> {
    store
        .position_before(spawn_core::time::Timestamp(i64::MAX))
        .map(|position| i64::try_from(position.0).unwrap_or(i64::MAX))
}

/// Up to `limit` events after `after`.
fn after(store: &PostgresStore, after: i64, limit: usize) -> Result<Vec<Arc<Frame>>, StoreError> {
    store
        .log_after(GlobalPosition(after.unsigned_abs()), limit)
        .map(|entries| {
            entries
                .iter()
                .map(|entry| Arc::new(Frame::of(entry)))
                .collect()
        })
}

/// The frame that says the cost record changed (module doc): no id, no
/// event of the log.
pub(super) fn cost() -> Frame {
    Frame::note("cost", &json!({}))
}

/// The listener (module doc): until `stop` says so (never, in `serve`).
pub(super) fn listen<S: StoreHandle>(
    hub: &Hub,
    open: &dyn Fn() -> Result<S, String>,
    stop: &dyn Fn() -> bool,
) {
    let mut cursor: Option<i64> = None;
    let mut backoff = BACKOFF_MIN;
    let mut said: Option<String> = None;
    while !stop() {
        if hub.subscribers() == 0 {
            // Release all PG listener/events-pool sockets while zero clients stream.
            cursor = None;
            hub.wait_for_subscriber(Duration::from_millis(50));
            continue;
        }
        let failed = (|| -> Result<(), String> {
            let handle = open()?;
            let store = handle.store();
            let result = (|| -> Result<(), String> {
                let mut listener = store
                    .listen_with_cost()
                    .map_err(|error| error.to_string())?;
                let schema = store
                    .cost_record_schema()
                    .map_err(|error| error.to_string())?;
                (backoff, said) = (BACKOFF_MIN, None);
                // A fold that committed before it listened went unheard.
                hub.publish(&Arc::new(cost()));
                while !stop() {
                    if hub.subscribers() == 0 {
                        cursor = None;
                        return Ok(());
                    }
                    let Some(from) = cursor.or_else(|| hub.start_floor()) else {
                        // A stream subscribed but not caught up yet: its floor
                        // comes with its catch-up. Wait briefly; a cost fold
                        // still reaches the pages.
                        let wake = listener
                            .hear(Duration::from_millis(50), &schema)
                            .map_err(|error| error.to_string())?;
                        if wake.cost_changed {
                            hub.publish(&Arc::new(cost()));
                        }
                        continue;
                    };
                    cursor = Some(from);
                    let page = after(store, from, REPLAY_MAX + 1).map_err(|e| e.to_string())?;
                    if page.len() > REPLAY_MAX {
                        // Further behind than a catch-up replays (a long
                        // reconnect): every stream resyncs from now.
                        let now = latest(store).map_err(|e| e.to_string())?;
                        hub.publish(&Arc::new(resync("stream_reset", from, Some(now))));
                        cursor = Some(now);
                        continue;
                    }
                    for frame in &page {
                        hub.publish(frame);
                        cursor = frame.id.or(cursor);
                    }
                    // Wait for the next wake. The authoritative log is paged
                    // again only on an `spawn_events` notice or on the quiet
                    // POLL timeout (the advisory-notification backstop). A pass
                    // that heard only matching cost notices publishes one cost
                    // frame and waits again WITHOUT querying the log: cost
                    // folds are non-log frames (ADR-003 Finding 5). The wait
                    // runs against one absolute POLL deadline per cycle so a
                    // stream of cost-only notices cannot keep restarting the
                    // 250 ms wait and starve the re-page (R2-3).
                    let mut poll = PollWait::new(page.is_empty(), Instant::now());
                    loop {
                        let now = Instant::now();
                        let wake = listener
                            .hear(poll.timeout(now), &schema)
                            .map_err(|error| error.to_string())?;
                        if wake.cost_changed {
                            hub.publish(&Arc::new(cost()));
                        }
                        if poll.repage_after(&wake, Instant::now()) {
                            // A log notice, a timeout with no notice at all, or
                            // the absolute POLL deadline: re-page the committed
                            // watermark.
                            break;
                        }
                        // A bounded batch held only cost/foreign notices. If it
                        // filled the batch cap, drain the remainder at once;
                        // otherwise resume the deadline-bounded quiet wait.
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

/// The cursor a stream asks to catch up from: `Last-Event-ID` (the
/// browser's reconnect, newer than its URL's), else `?after=` as
/// `/api/events` and `/api/sessions/<id>` take it, `?after_event_id=` its
/// alias. Both query names at once, or a value that is no whole number at
/// least 0, is the caller's mistake (400).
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
    let named = after.or(alias);
    if let Some(text) = named
        && text.parse::<i64>().map_or(true, |id| id < 0)
    {
        return Err(format!("{BAD_REQUEST}bad event id {text:?}"));
    }
    let given = last_event_id
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or(named);
    given
        .map(|text| {
            text.parse::<i64>()
                .ok()
                .filter(|id| *id >= 0)
                .ok_or_else(|| format!("{BAD_REQUEST}bad event id {text:?}"))
        })
        .transpose()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmitOutcome {
    Sent,
    Expired,
    WriteFailed,
}

/// How a stream's live frames ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// Its deadline passed: its page is waited for no longer.
    Expired,
    /// It was dropped by the hub and told `resync`: what it was sent it
    /// may still take.
    Resynced,
    /// A write failed, or the page is gone.
    Failed,
    /// serve restarts ([`Hub::close_all`]): told `event: restart`, it ends
    /// in order.
    Restarted,
}

fn encode_chunk(text: &str) -> String {
    format!("{:x}\r\n{text}\r\n", text.len())
}

fn emit_raw_bounded(writer: &mut TimedWriter, text: &str, deadline: StreamDeadline) -> EmitOutcome {
    let sent = match stream_window(deadline, Clocks::now()) {
        StreamWindow::Expired => return EmitOutcome::Expired,
        StreamWindow::Unbounded => writer.emit(text).is_ok(),
        StreamWindow::Remaining(remaining) => writer.emit_within(text, remaining).is_ok(),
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

/// The longest the last write of a stream that ends in order may take (the
/// chunked end, 5 bytes): it waits only for a page that takes nothing, and
/// then the connection is reset instead ([`TimedWriter::emit_within`]).
const END_WRITE: Duration = Duration::from_millis(100);

/// The end of a chunked answer.
const CHUNKED_END: &str = "0\r\n\r\n";

/// End a stream in order: the chunked end, then the close. At its deadline
/// (`Ended::Expired`) that end is the front door's to give, and the page
/// gets it only if nothing of the stream is still on its way to it
/// ([`TimedWriter::end_at_deadline`]).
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

fn pump_live_frames(
    live: &Subscription,
    writer: &mut TimedWriter,
    mut sent: i64,
    keepalive: Duration,
    chunked: bool,
    deadline: StreamDeadline,
) -> Ended {
    // A quiet stream probes every PROBE (never less often than its
    // keepalive), and says `: keepalive` once `keepalive` has passed
    // since its last frame or keepalive; any active deadline bounds wait time.
    let probe = PROBE.min(keepalive);
    let mut said = Instant::now();
    loop {
        let wait = match stream_window(deadline, Clocks::now()) {
            StreamWindow::Expired => return Ended::Expired,
            StreamWindow::Unbounded => probe,
            StreamWindow::Remaining(remaining) => probe.min(remaining),
        };
        match live.recv_published_timeout(wait) {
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
                    // The deadline comes before the next probe would. The
                    // stream ends there whether its page is gone or not,
                    // and a probe still on its way to the page then would
                    // cost a quiet stream its end in order (module doc).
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
            Err(RecvTimeoutError::Disconnected) if live.restarting() => {
                // Every frame the channel held is sent: the page comes back
                // to the next serve, from `sent`.
                return match emit_sse_bounded(writer, &restart(sent), chunked, deadline) {
                    EmitOutcome::Sent => Ended::Restarted,
                    EmitOutcome::Expired => Ended::Expired,
                    EmitOutcome::WriteFailed => Ended::Failed,
                };
            }
            Err(RecvTimeoutError::Disconnected) => {
                // Dropped by the hub: too slow to keep up.
                return match emit_sse_bounded(
                    writer,
                    &resync("slow_consumer", sent, None).render(),
                    chunked,
                    deadline,
                ) {
                    EmitOutcome::Sent => Ended::Resynced,
                    EmitOutcome::Expired => Ended::Expired,
                    EmitOutcome::WriteFailed => Ended::Failed,
                };
            }
        }
    }
}

/// `GET /api/stream` (module doc), past the slots and the read guard
/// (`handle` refuses a stream exactly as any API read).
pub(super) fn stream(
    request: Request,
    query: &str,
    principal: &AuthPrincipal,
    shared: &super::Shared,
) -> Result<(), String> {
    // Fixed once, as the stream opens: a device's window starts here.
    let deadline = principal.stream_deadline(Instant::now());
    // The connection the deadline is held on. A request with none is one
    // whose listener has stopped: its client is closed already.
    let Some(client) = shared.peers.client(&request) else {
        return Ok(());
    };
    let abort = Some(client.abort);
    let pools = super::stream_pools(shared);
    let open_reader = || -> Result<super::PooledStore, String> {
        match &pools {
            Ok(Some(pools)) => super::checkout_pooled(&pools.reader),
            _ => super::open_store(),
        }
    };
    if let Ok(Some(ref active_pools)) = pools {
        // Shared hub listener runs strictly on `EVENTS_POOL`, leaving `READS_POOL`
        // free for transient catch-up and ordinary HTTP/IPC reads.
        if *request.method() == Method::Get
            && cursor(super::header(&request, "Last-Event-ID"), query).is_ok()
            && !matches!(
                stream_window(deadline, Clocks::now()),
                StreamWindow::Expired
            )
        {
            active_pools.ensure_stream_listener();
        }
        return serve_stream(
            request,
            query,
            deadline,
            &active_pools.events_hub,
            &open_reader,
            KEEPALIVE,
            abort,
        );
    }
    let fallback_hub = Hub::new(CLIENT_BUFFER);
    serve_stream(
        request,
        query,
        deadline,
        &fallback_hub,
        &open_reader,
        KEEPALIVE,
        abort,
    )
}

/// A stream on `hub`, its catch-up read through `open`, closed at
/// `deadline`. `abort` is the request's connection at the front door
/// ([`super::transport`]); none only where tiny_http itself accepted the
/// client (a test's), and then a write that waits can only be left.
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
            .map_err(|error| error.to_string());
    }
    let wanted = match cursor(super::header(&request, "Last-Event-ID"), query) {
        Ok(wanted) => wanted,
        Err(error) => {
            return request
                .respond(json_response(400, &json!({ "error": error })))
                .map_err(|error| error.to_string());
        }
    };
    if matches!(
        stream_window(deadline, Clocks::now()),
        StreamWindow::Expired
    ) {
        return refuse(request, AccessDenied::Unauthorized);
    }
    // Subscribed before the catch-up is read, so no event falls between
    // the two; one read in both is sent once (`sent`).
    let live = hub.subscribe();
    let store = match open() {
        Ok(store) => store,
        Err(error) => {
            let status = if error.starts_with(super::BUSY) {
                503
            } else {
                500
            };
            return request
                .respond(json_response(status, &json!({ "error": error })))
                .map_err(|error| error.to_string());
        }
    };
    let (first, sent) = match catch_up(store.store(), wanted) {
        Ok(caught) => caught,
        Err(error) => {
            store.mark_broken();
            return request
                .respond(json_response(500, &json!({ "error": error })))
                .map_err(|error| error.to_string());
        }
    };
    drop(store);
    if matches!(
        stream_window(deadline, Clocks::now()),
        StreamWindow::Expired
    ) {
        return refuse(request, AccessDenied::Unauthorized);
    }
    // The listener, if it has no cursor, starts no later than this.
    live.floor(sent);
    // The deadline is the connection's from here on: the front door holds
    // it before a byte of the stream is written.
    if let Some(abort) = &abort {
        abort.bound(deadline);
    }
    let chunked = *request.http_version() >= tiny_http::HTTPVersion(1, 1);
    let mut writer = TimedWriter::new(request.into_writer(), WRITE_TIMEOUT, abort);
    let head = stream_head(chunked);
    if emit_raw_bounded(&mut writer, &head, deadline) != EmitOutcome::Sent {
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

/// The longest a stream waits for its writing thread to end once its
/// connection is released. That thread waits on nothing then, so this is
/// only reached if the front door is gone.
const WRITER_EXIT: Duration = Duration::from_secs(5);

/// A stream's writer whose every write is bounded by a timeout: the raw
/// writer tiny_http gives has no socket to set one on, so the writes run on
/// a thread of their own (`serve-stream-write`) and the stream waits for
/// each at most `timeout`.
///
/// A write that does not end in time ends the stream, and with it the
/// connection: `abort` resets the page's socket there and then, so the
/// write that waited goes nowhere, and the writing thread ends at once
/// (the front door takes what it still writes and drops it). The stream
/// ends only once that thread has: its slot is given back with the thread
/// and the socket, not before them. Without `abort` (a test's writer, with
/// no connection behind it) a write that waits is left to end with it.
pub(super) struct TimedWriter {
    /// None once the writer is closed: every later write fails at once.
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
        // One chunk at a time: `emit` waits for each one's end before the
        // next, so a send never waits.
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

    /// Write `text` whole within `self.timeout`, or fail: an error, or no end in time.
    pub(super) fn emit(&mut self, text: &str) -> std::io::Result<()> {
        self.emit_within(text, self.timeout)
    }

    /// Write `text` whole within `self.timeout.min(timeout)`, or fail: an
    /// error, a page that is gone, or no end in time. A write that does
    /// not end in time is the writer's last: the connection is reset
    /// before this returns.
    pub(super) fn emit_within(&mut self, text: &str, timeout: Duration) -> std::io::Result<()> {
        let gone =
            || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the stream's writer ended");
        // The front door takes a gone page's bytes and drops them, so the
        // write itself would not fail: it is asked instead.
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

    /// End the stream at its deadline, in order if that can still be.
    /// `last` (the answer's end) is not written here: the front door
    /// hands it to the page, and closes in order, only with nothing of the
    /// stream still on its way to the page; otherwise the page is reset
    /// and gets neither ([`TransportAbort::finish`]). No write is under
    /// way (each `emit` ended before the next), and none follows. Without
    /// a connection (a test's writer) `last` is written as any chunk is.
    pub(super) fn end_at_deadline(mut self, last: &'static str) {
        match &self.abort {
            Some(abort) => abort.finish(last.as_bytes()),
            None if last.is_empty() => {}
            None => {
                let _ = self.emit_within(last, END_WRITE);
            }
        }
    }

    /// Close the writer and wait for its thread to end (struct doc).
    fn close(&mut self) {
        // Dropped, the channel ends the thread's loop once its write has.
        self.chunks = None;
        if self.abort.is_none() {
            // Nothing ends a write that waits: not waited for.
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

/// The frames a stream starts with, and the last event id they carry:
/// `ready`, after the replay of the events after `wanted` (module doc), or
/// `resync` first when that is too far behind or past the log's end.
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
                sent = page
                    .last()
                    .and_then(|frame| frame.id)
                    .unwrap_or(wanted)
                    .max(now);
                frames.extend(page);
            }
        }
    }
    let replayed = frames.iter().filter(|frame| frame.id.is_some()).count();
    let ready = ready_payload(now, replayed, super::stall::recent());
    frames.insert(0, Arc::new(Frame::note("ready", &ready)));
    Ok((frames, sent))
}

/// `event: ready`'s payload: a stall the server recorded recently rides on
/// it (stall.rs); healthy, it is exactly the old two fields.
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
    catch_up_store(store, wanted).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;
