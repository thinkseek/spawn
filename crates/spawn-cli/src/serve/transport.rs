//! `spawn serve`'s front door: the listener its clients reach, relayed to
//! tiny_http on loopback by one thread.
//!
//! tiny_http keeps every socket it accepts to itself: a handler is given a
//! `Box<dyn Write + Send>` and nothing that ends the connection. A stream
//! past its deadline could stop waiting for a write, but not stop the
//! write, which went on to the page once it read again
//! ([`super::stream`]). So `serve` does not let tiny_http accept its
//! clients. [`BoundServer`] binds the address itself, runs tiny_http on
//! `127.0.0.1:0`, and one thread (`serve-transport`, one `poll` loop)
//! relays each client to a loopback connection of its own, its *bridge*,
//! and back.
//!
//! - One thread, however many clients. A connection that is quiet holds
//!   two sockets and no buffer; at most [`SCRATCH`] bytes wait for a side
//!   that does not take them, and then the other side is not read, so a
//!   client that stops reading still holds its handler in its write, as it
//!   did, and a handler that stops reading holds its client. In the server
//!   a client now costs four descriptors (its own, its bridge, and the two
//!   tiny_http holds) where it cost two.
//! - Whose request it is. tiny_http sees the bridge, never the client, so
//!   a request's `remote_addr` is the bridge's loopback address. The
//!   [`PeerTable`] maps it to the client's own address and to that
//!   connection's [`TransportAbort`] ([`PeerTable::client`]): the address
//!   the open networks, the per-address stream slots and the owner's
//!   `/proc/net/tcp` check read is the one of the socket the client really
//!   holds. A request whose address has no entry did not come through this
//!   door (a process on this machine that reached the loopback port
//!   itself): `serve`'s receive loop answers it 403 before it admits any
//!   request, so it takes no worker and no stream slot, and nothing is
//!   served to it.
//! - An entry names its own client only. It lives exactly as long as its
//!   bridge's socket, whose address the kernel gives to no other
//!   connection to tiny_http meanwhile, and the bridge is closed only once
//!   tiny_http has ended its side of it, which it does when its last
//!   request there is answered. So a client that goes (or is reset) does
//!   not close its bridge: the bridge is told the client's end and then
//!   *drained*, what the handler still writes read and dropped, until
//!   tiny_http ends it. No request of a bridge outlives its entry. A
//!   stream therefore cannot learn from a failed write that its page is
//!   gone; it asks [`TransportAbort::severed`] instead.
//! - A request left behind by a connection that never was a bridge. A
//!   process on this machine can connect to tiny_http's port itself, send
//!   a request and close; if a later bridge were given the address that
//!   connection had, the request, still waiting for a worker, would be
//!   taken for that bridge's client. Where the loopback network is all of
//!   127.0.0.0/8 (Linux, where `serve` runs), each bridge therefore
//!   connects from an address drawn afresh from the system's random
//!   numbers ([`Sources`]: about 2^24 addresses, times the kernel's choice
//!   of port), never from 127.0.0.1, so no such request can have been sent
//!   from a later bridge's address but by chance. Where it is 127.0.0.1
//!   alone (macOS), a bridge's port is only the kernel's choice, as a
//!   client's own port was before this door.
//! - Ending a client. [`TransportAbort::abort`] resets it now: the socket
//!   is closed with `SO_LINGER=0`, so the kernel drops what it had not sent
//!   and nothing reaches the client afterwards; it returns once that is
//!   done. [`TransportAbort::finish`] ends an answer here and now, in
//!   order if that can still be: the handler gives the answer's last bytes
//!   instead of writing them, and the loop hands them over and closes the
//!   connection in order only when nothing of the answer is still on its
//!   way to the client (nothing waits here, nothing is unread on the
//!   bridge) and the client takes them whole at once. Otherwise the client
//!   is reset and gets neither. Either way nothing tiny_http writes
//!   afterwards is passed on (the bridge is told the client's end and
//!   drained); it returns once nothing more is handed to the client.
//! - A stream's deadline is its connection's ([`TransportAbort::bound`]).
//!   The loop holds it, wakes at it (at once when it finds it passed with
//!   bytes still waiting here), and reads the clocks afresh right before
//!   each write to such a client: from the deadline on nothing more is. A
//!   frame the handler had written in time that still waits here, or
//!   unread on the bridge, is dropped and the client reset, there and
//!   then, whether or not its handler has got as far as asking; a client
//!   that then reads again finds a reset, never the frame. What the
//!   kernel had taken for the client before the deadline stays the
//!   client's. A connection carries one bounded stream (its answer says
//!   `Connection: close`): bound a second time, it is reset.
//! - An answer tiny_http has ended is whole in the kernel's hands by then
//!   (its end is read only after the last byte was taken). The write side
//!   is closed and the client is read (and dropped) for at most
//!   [`LINGER`], so one still sending is not reset before it has read its
//!   answer.
//! - A listener that fails ends [`BoundServer::recv`] with its error, as
//!   tiny_http's did, and `keep_listening` listens again; one out of file
//!   descriptors or memory only pauses accepting for [`ACCEPT_PAUSE`].
//! - Stopping (the [`BoundServer`] dropped) closes the listener at once,
//!   so its port is free, takes no more requests from any client, and
//!   passes on the answers still under way for at most [`STOP_GRACE`];
//!   then every client left is closed and the table is empty.
//! - Draining ([`Drainer::drain`], SIGTERM) stops the same way with a
//!   grace of its own, and an answer that ended keeps its client's
//!   [`LINGER`]. Under socket activation ([`Listen::Inherited`]) the
//!   listener closed is this process's copy only: systemd's copy keeps the
//!   queue, so a connection made while serve restarts waits there for the
//!   next one, and none is refused.
//!
//! The wake-up is a socket pair, not a pipe: rustix's `pipe` feature is
//! not among the workspace's, and a pair is the same thing to `poll`.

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

/// The most one read takes, and so the most that waits for a side that
/// does not take it.
const SCRATCH: usize = 64 * 1024;
/// Clients accepted in one turn of the loop, so those already relayed are
/// not kept waiting by a burst of new ones.
const ACCEPT_BATCH: usize = 64;
/// Bridges still connecting at once: more clients are accepted only as
/// tiny_http accepts these, so its listen queue never overflows.
const CONNECTING_MAX: usize = 64;
/// How long accepting pauses when a client could not be given a bridge
/// (the process out of file descriptors or memory).
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// The longest a client is read after its answer's last byte.
const LINGER: Duration = Duration::from_secs(1);
/// The longest a stopping door passes on the answers still under way.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// The longest a caller waits for the loop to do what it asked. The loop
/// waits on nothing but `poll`, so this is only ever reached if it is gone.
const ASK_WAIT: Duration = Duration::from_secs(5);
/// The longest the relay keeps an upgrade in its ordered `Upgrading` state:
/// from the begin ack until the scanned `101` header block is fully handed
/// to the client and the lease is granted. The handler writes the `101`
/// immediately after the begin ack, so this is a safety bound, not a normal
/// wait.
const UPGRADE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// R5 P1-2: maximum request header block the client framing guard buffers
/// before the terminator. A larger block is refused raw with 431.
const MAX_RELAY_HEADER_BYTES: usize = 64 * 1024;
/// R5 P1-2: maximum declared `Content-Length` the relay forwards to
/// tiny_http (4 MiB). A larger all-digits CL is refused raw with 413 before
/// any byte of that request reaches the bridge, bounding the `EqualReader`
/// drop allocation.
const MAX_RELAY_CONTENT_LENGTH: u64 = 4 * 1024 * 1024;
/// R5 P1-2: maximum chunk-size line (hex plus extensions and CRLF) tracked by
/// the chunked framing state; an over-long or non-hex line fails closed 400.
const MAX_CHUNK_SIZE_LINE: usize = 256;
/// R5 P1-2: bounded deadline for delivering a raw framing refusal to the
/// client (both the immediate flush and the parked-reject outer wait).
const RELAY_REJECT_DEADLINE: Duration = Duration::from_millis(500);
/// R5 P1-4: maximum tokenized abort deadlines retained per connection;
/// beyond it the deadline with the latest instant is evicted.
const MAX_ABORT_DEADLINES: usize = 32;

/// How far the loop has got with one client, in the order it gets there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reached {
    /// Relayed both ways, held to no deadline.
    Relayed,
    /// Held to its stream's deadline ([`TransportAbort::bound`]).
    Bound,
    /// Nothing is handed to it any more: its socket is closed, or its
    /// write side is.
    Severed,
}

/// R14 M3: the relay-owned strong handle to one bridge TCP stream and the
/// EOF flag shared with every [`Gate`] / [`TransportAbort`] that addresses
/// this connection. The flag is published ONLY from [`BridgeHandle::drop`],
/// and only after the inner `TcpStream` has been synchronously closed
/// (`stream.take()` runs `close(fd)` first). A `Gate` holds a
/// `Weak<BridgeHandle>` plus a clone of the same `Arc<AtomicBool>`: there is
/// no reference cycle, and a failed `Weak::upgrade()` can never publish EOF
/// by itself — the flag only flips when the final strong handle actually
/// drops (or a confirmed `shutdown(Write)` marks it).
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

    /// The live bridge stream. `Some` until [`BridgeHandle::drop`]; every
    /// production access happens while at least one strong `Arc<BridgeHandle>`
    /// is held, so the expect cannot fire.
    fn stream(&self) -> &TcpStream {
        self.stream
            .as_ref()
            .expect("BridgeHandle::stream is Some until Drop")
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        // Close the fd synchronously FIRST: `drop(Option<TcpStream>)` runs
        // `TcpStream::drop` -> `close(fd)` (and any linger semantics).
        drop(self.stream.take());
        // ONLY THEN publish bridge EOF, so an observer that sees the flag can
        // never race a still-open bridge fd.
        self.eof.store(true, Ordering::Release);
    }
}

/// Where one client has got to, for the handlers that wait for it. Set by
/// the loop alone, and only ever forwards.
struct Gate {
    reached: Mutex<Reached>,
    changed: Condvar,
    /// R12 F1/F2 / R14 M3: a weak handle to the relay-owned
    /// `Arc<BridgeHandle>` of this connection's bridge. The `Weak` NEVER
    /// extends the bridge fd's life past the relay's strong `Arc`s
    /// (`Open`/`Drain`); serve worker threads use
    /// [`TransportAbort::ensure_bridge_eof`] to shut the bridge write side
    /// directly when the relay loop is stalled past its own teardown.
    /// `None` only for synthetic test handles.
    bridge: Option<Weak<BridgeHandle>>,
    /// Shared bridge-EOF flag, the SAME `Arc<AtomicBool>` held by the
    /// connection's [`BridgeHandle`]. Published once the bridge write side
    /// is shut (`shutdown(Write)` confirmed) or the final strong
    /// `BridgeHandle` dropped (fd closed first), ALWAYS before
    /// [`Gate::sever`] at every teardown site so an inline lazy-writer drop
    /// can never race an open bridge.
    bridge_eof: Arc<AtomicBool>,
}

impl Gate {
    /// A gate with no bridge weak handle: synthetic test handles
    /// ([`TransportAbort::test_unresponsive`]) and the test-only refusing
    /// upgrade double. Production relay connections always use
    /// [`Gate::with_bridge`].
    #[cfg(test)]
    fn new() -> Self {
        Self {
            reached: Mutex::new(Reached::Relayed),
            changed: Condvar::new(),
            bridge: None,
            bridge_eof: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Production gate for a relayed connection: `bridge` is the weak
    /// downgrade of the `Arc<BridgeHandle>` the relay stores on its `Open`
    /// (and later `Drain`); `bridge_eof` is the shared flag inside that
    /// same handle.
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
        let mut so_far = self.reached.lock().unwrap_or_else(PoisonError::into_inner);
        if *so_far < reached {
            *so_far = reached;
            self.changed.notify_all();
        }
    }

    fn sever(&self) {
        self.reach(Reached::Severed);
    }

    fn severed(&self) -> bool {
        *self.reached.lock().unwrap_or_else(PoisonError::into_inner) == Reached::Severed
    }

    /// Wait at most `at_most` for the client to get as far as `reached`;
    /// whether it has.
    fn wait(&self, reached: Reached, at_most: Duration) -> bool {
        let so_far = self.reached.lock().unwrap_or_else(PoisonError::into_inner);
        let (so_far, _) = self
            .changed
            .wait_timeout_while(so_far, at_most, |so_far| *so_far < reached)
            .unwrap_or_else(PoisonError::into_inner);
        *so_far >= reached
    }
}

/// R13 F3 / R14 M3: shut the bridge's WRITE side and publish bridge EOF ONLY
/// when the shutdown is confirmed. `shutdown(Write)` is O(1); `Ok(())` and
/// `NotConnected` (the fd is already gone / the peer already closed) both
/// mean the bridge write side is at EOF. Any other error is a real failure:
/// EOF is NOT published here, so callers drop their `Arc<BridgeHandle>`
/// (the final strong drop closes the fd synchronously and only then sets the
/// shared EOF flag via [`BridgeHandle::drop`]) or take a full
/// `client_gone` teardown instead of retaining an un-shut bridge in a
/// `Drain`.
fn shutdown_bridge_write(bridge: &TcpStream, gate: &Gate) -> bool {
    match bridge.shutdown(Shutdown::Write) {
        Ok(()) => {
            gate.mark_bridge_eof();
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotConnected => {
            gate.mark_bridge_eof();
            true
        }
        Err(_) => false,
    }
}

/// What a handler asks the loop to do with its client.
///
/// R5 P1-3: the begin ack / outcome / terminal-ack channels are EMBEDDED in
/// the variants instead of keyed reply maps on [`Door`]. Two concurrent
/// begins for one connection can no longer overwrite each other's map slot;
/// each ask carries its own oneshot sender. The enum is `Debug` only (it
/// holds channels and is never compared or cloned).
#[derive(Debug)]
enum Ask {
    /// Hold it to its stream's deadline (module doc).
    Bound(StreamDeadline),
    /// Reset it now.
    Abort,
    /// End its answer here, with these last bytes if that can still be in
    /// order (module doc).
    Finish(&'static [u8]),
    /// Begin an ordered WebSocket upgrade handoff (issue #452 2A, R3): the
    /// handler has validated the request and will write the `101` through
    /// `tiny_http::Request::upgrade`; `nonce` is the fresh 128-bit CSPRNG
    /// grant nonce the handler adds as the last `X-Spawn-Upgrade-Grant`
    /// response header and the relay's streaming filter recognizes and
    /// strips from the bytes that reach the real client. The loop answers
    /// `begin` (`Ok(())` once the connection is [`Connection::Upgrading`],
    /// `Err(reason)` on refusal) and then drives the ordered state until it
    /// sends the final [`UpgradeOutcome`] on `done` (moved into the state).
    BeginUpgrade {
        nonce: String,
        begin: mpsc::Sender<Result<(), UpgradeRefused>>,
        done: mpsc::Sender<UpgradeOutcome>,
    },
    /// Arm one tokenized unconditional request-exchange deadline (R5 P1-4).
    /// Each [`TransportAbort::arm_abort_at`] mints a fresh process-wide
    /// `token`; several guards may coexist on one connection and the
    /// connection keeps the whole `(token, until)` set.
    AbortAt { token: u64, until: Instant },
    /// Disarm exactly the deadline carrying `token` (the [`AbortAtGuard`]
    /// drop sends this with its own token only).
    ClearAbortAt { token: u64 },
    /// Begin a terminal raw-JSON close (R4 WI-2, R5 P1-3): the handler
    /// writes a terminal `Connection: close` response whose final 45-byte
    /// sentinel (`\0spawn-close:<32 hex>`) the relay's [`SentinelFilter`]
    /// strips. The relay immediately removes the peer entry and
    /// freezes/shuts the client→bridge direction (so pipelined bytes can
    /// never be attributed to this client and tiny_http body readers see
    /// EOF), then pumps the response through [`Connection::Closing`] and
    /// closes the client in order once the sentinel is fully streamed. The
    /// embedded `ack` gets `Ok(())` on the transition or `Err(())` when the
    /// connection is gone / not an [`Connection::Open`].
    BeginTerminalClose {
        sentinel: String,
        deadline: Instant,
        ack: mpsc::Sender<Result<(), ()>>,
    },
}

/// Process-wide source of [`Ask::AbortAt`] tokens (R5 P1-4). Relaxed is
/// enough: tokens only need to be unique within the process for the
/// retain-by-token logic; the relay thread is the sole consumer.
static NEXT_ABORT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Hex alphabet for the 128-bit upgrade grant nonce, lowercase.
const GRANT_NONCE_HEX: &[u8; 16] = b"0123456789abcdef";

/// Mint a fresh 128-bit CSPRNG nonce rendered as exactly 32 lowercase hex
/// chars. The nonce is the relay's secret marker for its own grant line:
/// only a streamed `X-Spawn-Upgrade-Grant` line carrying this exact value
/// is removed before the `101` reaches the browser.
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

/// Prefix of the R4 terminal-close sentinel: one NUL, then `spawn-close:`
/// (12 bytes). The NUL cannot appear in an HTTP status/header block or a
/// JSON body, so the marker is unambiguous on the bridge→client stream.
const CLOSE_SENTINEL_PREFIX: &[u8] = b"\x00spawn-close:";
/// Total sentinel length: 1 NUL + 12 prefix bytes + 32 hex nonce = 45.
const CLOSE_SENTINEL_LEN: usize = CLOSE_SENTINEL_PREFIX.len() + GRANT_NONCE_LEN;

/// Mint a fresh 45-byte terminal-close sentinel:
/// `\0spawn-close:` followed by a fresh 128-bit CSPRNG nonce. The relay's
/// [`SentinelFilter`] strips exactly this marker from the raw terminal
/// response before its bytes reach the real client.
fn mint_close_sentinel() -> String {
    let mut sentinel = String::with_capacity(CLOSE_SENTINEL_LEN);
    sentinel.push('\0');
    sentinel.push_str("spawn-close:");
    sentinel.push_str(&mint_grant_nonce());
    debug_assert_eq!(sentinel.len(), CLOSE_SENTINEL_LEN);
    sentinel
}

/// The raw client socket handed to a WebSocket handler after a successful
/// ordered upgrade handoff. `trailing` holds client bytes the relay had read
/// but not yet forwarded to the bridge when it froze client→bridge forwarding
/// (the unflushed tail of the client→bridge pending buffer); the handler
/// appends them after the bytes drained from the `tiny_http` upgraded stream.
pub(super) struct UpgradeLease {
    pub(super) client: TcpStream,
    pub(super) trailing: Vec<u8>,
}

/// Why a [`TransportAbort::begin_upgrade`] handoff was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UpgradeRefused {
    /// The door is draining or stopping: no new long-lived session.
    Draining,
    /// The connection's gate was severed (client gone, reset, or answer ended).
    Severed,
    /// The relay no longer holds the connection, the bridge/101 failed, or the
    /// relay did not answer in time.
    Missing,
}

/// The relay's final reply to an upgrade handoff, sent on the handler's
/// done oneshot once the ordered `101` has been pumped and the lease is ready.
pub(super) enum UpgradeOutcome {
    Granted(UpgradeLease),
    Refused(UpgradeRefused),
}

/// How a door is told to stop. Set once: a drain asked first is not cut
/// short by the drop that follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Halt {
    /// The [`BoundServer`] is dropped: [`STOP_GRACE`].
    Stop,
    /// Drained ([`Drainer::drain`]): the answers under way for this long.
    Drain(Duration),
}

/// Where a stopping loop is: when it gives up on the answers under way,
/// and whether an answer that ended keeps its client's [`LINGER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stopping {
    /// Dropped: a client whose answer ended is closed at once.
    Stop(Instant),
    /// Drained: a client whose answer ended is still read for its linger,
    /// so one still sending reads its answer instead of a reset.
    Drain(Instant),
}

impl Stopping {
    fn until(self) -> Instant {
        match self {
            Self::Stop(until) | Self::Drain(until) => until,
        }
    }
}

/// What the loop shares with those that ask it: its wake-up, what was
/// asked, whether it is to stop, and, once it stops, until when it passes
/// on the answers under way.
struct Door {
    wake: UnixStream,
    asks: Mutex<Vec<(u64, Ask)>>,
    halt: OnceLock<Halt>,
    until: OnceLock<Instant>,
}

impl Door {
    fn wake(&self) {
        // A full pair already holds a wake-up the loop has not read.
        let _ = (&self.wake).write(&[0]);
    }

    /// Stop as `halt` says, unless told already.
    fn halt(&self, halt: Halt) {
        let _ = self.halt.set(halt);
        self.wake();
    }

    fn ask(&self, connection: u64, ask: Ask) {
        self.asks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((connection, ask));
        self.wake();
    }
}

/// One client's connection, for the handler of a request on it: the way a
/// stream ends its client at its deadline (module doc).
#[derive(Clone)]
pub(super) struct TransportAbort {
    connection: u64,
    gate: Arc<Gate>,
    door: Arc<Door>,
}

impl TransportAbort {
    /// The relay connection id this abort handle addresses. R8 P2-4: the
    /// serve-side in-flight tracker keys per front connection on this id, so
    /// pipelined requests sharing one bridge/connection share one count.
    pub(super) fn connection_id(&self) -> u64 {
        self.connection
    }

    /// Hold the connection to `deadline`, its stream's (module doc). Call
    /// it before the stream's first byte is written: when this returns the
    /// loop holds the deadline, so no byte of the stream is passed on past
    /// it. Nothing to hold for a stream with no deadline.
    pub(super) fn bound(&self, deadline: StreamDeadline) {
        if deadline != StreamDeadline::Unbounded {
            self.ask(Ask::Bound(deadline), Reached::Bound);
        }
    }

    /// Reset the client now. When this returns its socket is closed and
    /// what the kernel had not sent is dropped: nothing reaches it later.
    pub(super) fn abort(&self) {
        self.ask(Ask::Abort, Reached::Severed);
    }

    /// Arm one tokenized unconditional deadline at `until` for this
    /// connection's whole request exchange (R4 WI-2, R5 P1-4). Unlike
    /// [`TransportAbort::bound`] this is independent of the SSE stream
    /// deadline and fires even with no response bytes queued: the relay
    /// severs the client (and shuts the bridge write side, unblocking a
    /// body read in tiny_http) at or after `until`.
    ///
    /// Returns an [`AbortAtGuard`]: dropping it sends
    /// [`Ask::ClearAbortAt`] carrying THIS guard's unique token only, so
    /// nested / overlapping arms on one connection (a body read plus a
    /// refusal reply, for example) never disarm each other. Several guards
    /// may be live at once; the relay keeps the whole `(token, until)` set
    /// and fires at the earliest.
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

    /// Disarm exactly `token` (called by [`AbortAtGuard::drop`]).
    fn clear_abort_at(&self, token: u64) {
        if self.gate.severed() {
            return;
        }
        self.door.ask(self.connection, Ask::ClearAbortAt { token });
    }

    /// Ask the relay to reset the client now and wait at most `at_most` for
    /// the gate to reach [`Reached::Severed`]. Returns whether it did. Used by
    /// the bounded busy-queue cap shed: the excess request is dropped O(1)
    /// while its connection is torn down promptly.
    pub(super) fn abort_within(&self, at_most: Duration) -> bool {
        if self.gate.severed() {
            return true;
        }
        self.door.ask(self.connection, Ask::Abort);
        self.gate.wait(Reached::Severed, at_most)
    }

    /// R12 F1/F2: whether this connection's bridge write side is confirmed
    /// at EOF — the relay published the flag at a teardown site after
    /// `shutdown(Write)` / final [`BridgeHandle`] drop and BEFORE `sever()`,
    /// or a direct [`TransportAbort::ensure_bridge_eof`] just confirmed it.
    pub(super) fn bridge_eof(&self) -> bool {
        self.gate.bridge_eof()
    }

    /// R14 M2: whether the relay `Door` has been armed with a stop/halt
    /// (`BoundServer` drop or SIGTERM drain). The shed wait loop checks
    /// this on every iteration so a shutdown while the queue is full exits
    /// promptly into `ShedReaper::close_by` instead of parking on the
    /// slot condvar.
    pub(super) fn door_halted(&self) -> bool {
        self.door.halt.get().is_some()
    }

    /// R14 M2 test hook: deterministically arm this abort's inert door with
    /// [`Halt::Stop`] WITHOUT a relay thread. The shed shutdown-exit tooth
    /// fires it while the 64-entry unconfirmed queue is at cap and asserts
    /// `BusyRefusals::shed` returns inside the 300 ms bound.
    #[cfg(test)]
    pub(super) fn test_halt_door(&self) {
        let _ = self.door.halt.set(Halt::Stop);
    }

    /// Directly confirm bridge EOF from a serve worker / shed thread
    /// WITHOUT waiting for the single relay loop. R14 M3 sequence (the
    /// old `Weak::upgrade() == None => mark + true` fallback is removed: a
    /// failed upgrade only means no strong handle is currently reachable
    /// through this weak, and the shared flag is published by
    /// [`BridgeHandle::Drop`] after the fd close — never by this call):
    ///
    /// 1. Fast path: the shared flag is already published -> `true`.
    /// 2. No bridge weak (synthetic [`TransportAbort::test_unresponsive`]
    ///    handle) -> `false`.
    /// 3. Upgrade the weak; on a live handle run
    ///    `shutdown(Shutdown::Write)` (O(1); `Ok`/`NotConnected` confirms
    ///    EOF and publishes the flag), then drop the upgraded strong Arc.
    ///    If that drop is the final strong reference, [`BridgeHandle::drop`]
    ///    closes the fd first and publishes EOF.
    /// 4. Re-read the shared flag as the authoritative result.
    ///
    /// A `true` return is the structural precondition for dropping a lazy
    /// request writer inline on the receive thread: the `EqualReader`
    /// drain then ends at EOF instead of blocking on an open bridge.
    pub(super) fn ensure_bridge_eof(&self) -> bool {
        // (1) Already published.
        if self.gate.bridge_eof() {
            return true;
        }
        // (2) Synthetic handle with no bridge weak.
        let Some(weak) = self.gate.bridge.as_ref() else {
            return false;
        };
        // (3) A live bridge: confirm the write side, then release our
        // upgraded strong reference.
        if let Some(bridge) = weak.upgrade() {
            let shut = shutdown_bridge_write(bridge.stream(), &self.gate);
            drop(bridge);
            if shut {
                return true;
            }
        }
        // (4) Authoritative re-read: either the shutdown marked the flag,
        // or the final BridgeHandle drop closed the fd and marked it. A
        // failed `Weak::upgrade()` with the flag still false yields false.
        self.gate.bridge_eof()
    }

    /// R9 P1-2 test harness: an abort handle whose door has NO relay thread
    /// draining its ask queue and whose fresh gate never reaches Severed, so
    /// [`TransportAbort::abort_within`] waits the full budget and returns
    /// `false`. The ShedReaper timing tooth uses it to exercise the
    /// non-severed lazy-shed path deterministically without touching a live
    /// relay. The ask is queued on the inert door and the wake byte is
    /// written to a pair nobody reads; both ends are nonblocking so the
    /// wake write can never block.
    #[cfg(test)]
    pub(super) fn test_unresponsive(connection: u64) -> Self {
        let (wake, woken) = UnixStream::pair().expect("a door wake socket pair");
        let _ = wake.set_nonblocking(true);
        let _ = woken.set_nonblocking(true);
        Self {
            connection,
            gate: Arc::new(Gate::new()),
            door: Arc::new(Door {
                wake,
                asks: Mutex::new(Vec::new()),
                halt: OnceLock::new(),
                until: OnceLock::new(),
            }),
        }
    }

    /// R13 F3(a) test harness: an inert-door abort whose gate is ALREADY
    /// [`Reached::Severed`] but carries NO bridge weak handle and whose
    /// `bridge_eof` flag is still `false`. This is the exact shape the R13
    /// fix must not mistake for confirmed bridge EOF: `abort_within` returns
    /// `true` immediately (severed), yet `bridge_eof()` /
    /// `ensure_bridge_eof()` both return `false`, so `BusyRefusals::shed`
    /// must park the bundle through the bounded unconfirmed loop instead of
    /// inline-reaping it on the `severed ||` shortcut.
    #[cfg(test)]
    pub(super) fn test_severed_bridge_less(connection: u64) -> Self {
        let (wake, woken) = UnixStream::pair().expect("a door wake socket pair");
        let _ = wake.set_nonblocking(true);
        let _ = woken.set_nonblocking(true);
        let gate = Arc::new(Gate::new());
        gate.sever();
        Self {
            connection,
            gate,
            door: Arc::new(Door {
                wake,
                asks: Mutex::new(Vec::new()),
                halt: OnceLock::new(),
                until: OnceLock::new(),
            }),
        }
    }

    /// R12 F1/F2 test harness: the inert-door / never-severs shape of
    /// [`TransportAbort::test_unresponsive`], but its fresh gate clones
    /// the bridge `Weak<BridgeHandle>` AND the shared `bridge_eof`
    /// `Arc<AtomicBool>` from `self` — normally a REAL relay connection's
    /// abort whose `Open` owns the strong `Arc<BridgeHandle>` to a live
    /// loopback bridge. The ask queue is still undrained by any relay, so
    /// [`TransportAbort::abort_within`] times out and returns `false`,
    /// while [`TransportAbort::ensure_bridge_eof`] shuts the live bridge
    /// write side directly — exactly the production full-queue overflow
    /// path the R12/R14 shed tests exercise. Because the flag Arc is
    /// shared, the real `BridgeHandle`'s Drop also flips THIS gate's flag.
    #[cfg(test)]
    pub(super) fn test_unresponsive_with_bridge(&self, connection: u64) -> Self {
        let (wake, woken) = UnixStream::pair().expect("a door wake socket pair");
        let _ = wake.set_nonblocking(true);
        let _ = woken.set_nonblocking(true);
        let gate = match self.gate.bridge.as_ref() {
            Some(weak) => Arc::new(Gate::with_bridge(
                weak.clone(),
                Arc::clone(&self.gate.bridge_eof),
            )),
            None => Arc::new(Gate::new()),
        };
        Self {
            connection,
            gate,
            door: Arc::new(Door {
                wake,
                asks: Mutex::new(Vec::new()),
                halt: OnceLock::new(),
                until: OnceLock::new(),
            }),
        }
    }

    /// R14 M3(b) test harness: an inert-door abort backed by a
    /// caller-supplied gate. The M3 tooth uses it to construct the exact
    /// `Weak<BridgeHandle>::upgrade() == None` with `bridge_eof == false`
    /// shape and assert [`TransportAbort::ensure_bridge_eof`] stays
    /// fail-closed (returns `false`, never publishes the flag) — the old
    /// `None => mark + return true` fallback is gone.
    #[cfg(test)]
    fn test_with_gate(connection: u64, gate: Arc<Gate>) -> Self {
        let (wake, woken) = UnixStream::pair().expect("a door wake socket pair");
        let _ = wake.set_nonblocking(true);
        let _ = woken.set_nonblocking(true);
        Self {
            connection,
            gate,
            door: Arc::new(Door {
                wake,
                asks: Mutex::new(Vec::new()),
                halt: OnceLock::new(),
                until: OnceLock::new(),
            }),
        }
    }

    /// Begin a terminal raw-JSON close (R4 WI-2). Mints the 45-byte sentinel,
    /// registers the begin ack and asks the relay to move the connection to
    /// [`Connection::Closing`]: the peer entry is removed immediately and the
    /// client→bridge direction is shut so no pipelined/smuggled request is
    /// parsed against this client and tiny_http body readers see EOF.
    ///
    /// On `Ok(sentinel)` the caller writes the raw terminal HTTP response
    /// (status line, headers, `Content-Length`, JSON body) followed by
    /// `sentinel` through `Request::into_writer()` and flushes/drops the
    /// writer; the relay strips the sentinel from the bytes reaching the
    /// client and closes the connection in order after the marker. `None`
    /// means the gate was already severed or the relay did not ack in time:
    /// the caller must drop the request without writing (the connection is
    /// already gone or being torn down).
    pub(super) fn begin_terminal_close(&self, deadline: Instant) -> Option<String> {
        if self.gate.severed() {
            return None;
        }
        let sentinel = mint_close_sentinel();
        let (ack_tx, ack_rx) = mpsc::channel::<Result<(), ()>>();
        // R5 P1-3: the ack sender rides inside the Ask itself; there is no
        // id-keyed map slot for a concurrent begin to overwrite.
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
            // The relay rejected the terminal close (e.g. the connection was
            // already gone or not Open) or its reply channel was dropped:
            // same outcome — the caller must not write.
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

    /// End the answer here: `last`, its end, is the loop's to hand over,
    /// never the handler's to write, and the client gets it, and a close
    /// in order, only with nothing of the answer still on its way to it;
    /// otherwise it is reset (module doc). Call it with no write under way
    /// and write nothing afterwards. When this returns nothing more is
    /// handed to the client.
    pub(super) fn finish(&self, last: &'static [u8]) {
        self.ask(Ask::Finish(last), Reached::Severed);
    }

    /// Whether nothing is handed to the client any more: it is gone, was
    /// reset, or its answer has ended.
    pub(super) fn severed(&self) -> bool {
        self.gate.severed()
    }

    /// Begin an ordered WebSocket upgrade handoff (issue #452 2A, R3).
    ///
    /// The caller has completed all HTTP/WS validation and authorization and
    /// still owns the tiny_http [`Request`]. This mints a fresh 128-bit
    /// grant nonce, registers the two oneshot channels and asks the relay
    /// to move the connection into its ordered `Upgrading` state. On the
    /// immediate begin ack (`Ok(())`) the caller receives the nonce and must
    /// add it as the `X-Spawn-Upgrade-Grant` header of the `101` response
    /// (last header, immediately before the empty line) and then call
    /// `Request::upgrade("websocket", …)`: tiny_http writes the `101`
    /// (ordered behind any earlier pipelined response) to the bridge, and
    /// the relay pumps the filtered block to the real client — the grant
    /// line is stripped — while recognizing the nonce and the header-block
    /// terminator across chunk boundaries. The returned receiver yields the
    /// final [`UpgradeOutcome::Granted`] lease (real client socket plus the
    /// frozen client→bridge tail) once the whole filtered `101` is flushed
    /// to the client.
    ///
    /// An immediate [`UpgradeRefused`] means the caller must answer the
    /// original request through tiny_http with a JSON error (503 draining /
    /// 502 otherwise); the connection is left relayed as before.
    pub(super) fn begin_upgrade(
        &self,
    ) -> Result<(String, mpsc::Receiver<UpgradeOutcome>), UpgradeRefused> {
        if self.gate.severed() {
            return Err(UpgradeRefused::Severed);
        }
        let nonce = mint_grant_nonce();
        let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
        let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();
        // R5 P1-3: both reply senders ride inside the Ask; the relay moves
        // `done` into the Upgrading state on success and answers `begin`
        // directly. No id-keyed maps, so concurrent begins cannot clobber.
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

    /// Ask the loop, and wait until the client has got as far as `reached`.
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

/// RAII guard for one tokenized unconditional abort deadline (R5 P1-4).
///
/// Constructed by [`TransportAbort::arm_abort_at`]; while alive its token is
/// present in the relay connection's deadline set. Dropping the guard sends
/// [`Ask::ClearAbortAt`] for that token alone. The guard holds a clone of the
/// [`TransportAbort`] handle so the clear can reach the same door even if the
/// handler's own handle moved.
pub(super) struct AbortAtGuard {
    abort: TransportAbort,
    token: u64,
}

impl Drop for AbortAtGuard {
    fn drop(&mut self) {
        self.abort.clear_abort_at(self.token);
    }
}

/// Who a request came from: the client's own address, and its connection.
#[derive(Clone)]
pub(super) struct Client {
    pub(super) peer: SocketAddr,
    pub(super) abort: TransportAbort,
}

#[cfg(test)]
impl Client {
    /// Build a [`Client`] whose [`TransportAbort::begin_upgrade`] refuses
    /// without a live relay. `Severed` is produced by a pre-severed gate
    /// (the gate check runs before the door ask); `Draining` is produced by
    /// a one-shot door thread that answers the first embedded
    /// [`Ask::BeginUpgrade`] with `Err(UpgradeRefused::Draining)`. The
    /// attach session tests drive the real 502/503 JSON branches and the
    /// #444 route-scope spool chain with this double. `Missing` has no
    /// deterministic immediate double here (it is the timeout/disconnect
    /// arm) and is not needed by the attach route tests.
    pub(super) fn test_refusing_upgrade(reason: UpgradeRefused) -> Self {
        let (wake, wake_peer) = UnixStream::pair().expect("test door wake pair");
        let gate = Arc::new(Gate::new());
        let door = Arc::new(Door {
            wake,
            asks: Mutex::new(Vec::new()),
            halt: OnceLock::new(),
            until: OnceLock::new(),
        });
        match reason {
            UpgradeRefused::Severed => gate.sever(),
            UpgradeRefused::Draining => {
                let door_for_thread = Arc::clone(&door);
                // Own the wake peer for the life of the one-shot answer so
                // the door's wake write keeps a valid peer; it drops when
                // the thread returns after answering.
                std::thread::spawn(move || {
                    let _wake_peer = wake_peer;
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while Instant::now() < deadline {
                        let begin_ask = {
                            let mut asks = door_for_thread
                                .asks
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            asks.iter()
                                .position(|(_, ask)| matches!(ask, Ask::BeginUpgrade { .. }))
                                .map(|index| asks.remove(index).1)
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
            peer: "127.0.0.1:0"
                .parse()
                .expect("valid loopback socket address"),
            abort: TransportAbort {
                connection: 0,
                gate,
                door,
            },
        }
    }
}

/// The clients of one [`BoundServer`], by their bridge's loopback address
/// (module doc).
pub(super) struct PeerTable {
    clients: Mutex<HashMap<SocketAddr, Client>>,
}

impl PeerTable {
    /// A table with no client yet: a door's as it is bound.
    pub(super) fn new() -> Self {
        Self {
            clients: Mutex::new(HashMap::new()),
        }
    }

    /// The client `request` came from; none if it did not come through
    /// this door, or the door is closed.
    pub(super) fn client(&self, request: &Request) -> Option<Client> {
        let bridge = request.remote_addr()?;
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(bridge)
            .cloned()
    }

    fn insert(&self, bridge: SocketAddr, client: Client) {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(bridge, client);
    }

    fn remove(&self, bridge: &SocketAddr) {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(bridge);
    }

    fn clear(&self) {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// The address `spawn serve` listens on, with tiny_http behind it (module
/// doc). Dropped, it stops listening and closes every client.
pub(super) struct BoundServer {
    address: SocketAddr,
    peers: Arc<PeerTable>,
    door: Arc<Door>,
    failed: Arc<Mutex<Option<io::Error>>>,
    relay: Option<std::thread::JoinHandle<()>>,
    http: Arc<Server>,
}

/// Ends `recv` when the loop's thread ends, however it ends (a panic
/// included): a door nobody relays for must not go on waiting for requests.
struct Unblock(Arc<Server>);

impl Drop for Unblock {
    fn drop(&mut self) {
        self.0.unblock();
    }
}

impl BoundServer {
    /// Listen on `address`.
    pub(super) fn bind(address: &str) -> Result<Self, String> {
        Self::over(TcpListener::bind(address).map_err(|error| error.to_string())?)
    }

    /// Serve `listener`: one bound here, or (a duplicate of) the one systemd
    /// passed ([`Listen`]). The descriptor's blocking mode is shared with
    /// every duplicate, so it is set here, for this loop.
    pub(super) fn over(listener: TcpListener) -> Result<Self, String> {
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let bound = listener.local_addr().map_err(|error| error.to_string())?;
        let http = Arc::new(Server::http("127.0.0.1:0").map_err(|error| error.to_string())?);
        let backend = http
            .server_addr()
            .to_ip()
            .ok_or_else(|| "tiny_http is not listening on an IP address".to_string())?;
        let (wake, woken) = UnixStream::pair().map_err(|error| error.to_string())?;
        for end in [&wake, &woken] {
            end.set_nonblocking(true)
                .map_err(|error| error.to_string())?;
        }
        let door = Arc::new(Door {
            wake,
            asks: Mutex::new(Vec::new()),
            halt: OnceLock::new(),
            until: OnceLock::new(),
        });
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
                // Dropped last, after the error is there for `recv` to say.
                let _unblock = unblock;
                if let Err(error) = relay.run() {
                    *thread_failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            address: bound,
            peers,
            door,
            failed,
            relay: Some(spawned),
            http,
        })
    }

    /// Once the loop has stopped (`recv` ended): until when it passed on
    /// the answers under way, the drain's grace or [`STOP_GRACE`] from when
    /// it began to stop. The workers behind it are waited for until then
    /// ([`super::workers`]), so serve keeps one deadline. A loop that ended
    /// without stopping (its listener failed) gives [`STOP_GRACE`] from now.
    pub(super) fn stopped_by(&self) -> Instant {
        self.door
            .until
            .get()
            .copied()
            .unwrap_or_else(|| Instant::now() + STOP_GRACE)
    }

    /// The address listened on: with port 0 asked, the one the kernel chose.
    pub(super) fn address(&self) -> SocketAddr {
        self.address
    }

    /// Whose request each is.
    pub(super) fn peers(&self) -> Arc<PeerTable> {
        Arc::clone(&self.peers)
    }

    /// The way to drain this door from another thread (SIGTERM's).
    pub(super) fn drainer(&self) -> Drainer {
        Drainer(Arc::clone(&self.door))
    }

    /// The next request; an error once the listener has failed or the
    /// loop has ended ([`Unblock`]).
    pub(super) fn recv(&self) -> io::Result<Request> {
        self.http.recv().map_err(|error| {
            self.failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .unwrap_or(error)
        })
    }

    /// As [`BoundServer::recv`], waiting at most `timeout`.
    #[cfg(test)]
    pub(super) fn recv_timeout(&self, timeout: Duration) -> io::Result<Option<Request>> {
        self.http.recv_timeout(timeout)
    }

    /// End one `recv` that waits, or the next.
    #[cfg(test)]
    pub(super) fn unblock(&self) {
        self.http.unblock();
    }

    /// tiny_http's own loopback address, which no client is given: a test
    /// connects to it to be the process that goes past the door.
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

/// A door's drain, held apart from its [`BoundServer`] (whose thread waits
/// in `recv`).
#[derive(Clone)]
pub(super) struct Drainer(Arc<Door>);

impl Drainer {
    /// Stop taking clients and requests, and pass on the answers under way
    /// for at most `grace` (module doc). It does not wait: `recv` ends once
    /// the last answer is passed on, or at `grace`.
    pub(super) fn drain(&self, grace: Duration) {
        self.0.halt(Halt::Drain(grace));
    }
}

/// Where `spawn serve` listens: the socket systemd holds for it
/// (`spawn-serve.socket`), or an address it binds itself.
pub(super) enum Listen {
    /// The listener systemd passed (`LISTEN_FDS`), and its address. Each
    /// [`BoundServer`] serves a duplicate of it, so one that stops is
    /// listened on again without a bind: the port is systemd's, and a bind
    /// would only find it in use.
    Inherited {
        listener: TcpListener,
        local: SocketAddr,
    },
    /// No socket was passed: bind this address, as before socket
    /// activation.
    Bound(String),
}

/// Why the socket systemd passed is not served. serve then does not start
/// (78, which its unit does not restart), so the guards judged on the
/// address it was told (the token off loopback, the `Host`s that name this
/// server) never guard another.
#[derive(Debug)]
pub(super) enum Refused {
    /// The socket listens on this address, not on the one serve was told.
    Elsewhere(SocketAddr),
    /// The socket's address, or the told one, cannot be read.
    Unreadable(String),
}

impl Listen {
    /// Where to listen: `inherited`, the socket systemd passed, if there is
    /// one, else `address`, the one serve was told (`--address`,
    /// `SPAWN_SERVE_ADDRESS`). A passed socket must be on an address the
    /// told one resolves to ([`Refused`]).
    pub(super) fn choose(inherited: Option<TcpListener>, address: &str) -> Result<Self, Refused> {
        let Some(listener) = inherited else {
            return Ok(Self::Bound(address.to_string()));
        };
        let local = listener
            .local_addr()
            .map_err(|error| Refused::Unreadable(error.to_string()))?;
        let mut told = address
            .to_socket_addrs()
            .map_err(|error| Refused::Unreadable(format!("{address}: {error}")))?;
        if told.any(|candidate| candidate == local) {
            Ok(Self::Inherited { listener, local })
        } else {
            Err(Refused::Elsewhere(local))
        }
    }

    /// The address the guards judge (the token off loopback): the passed
    /// socket's own, else the told one.
    pub(super) fn address(&self) -> String {
        match self {
            Self::Inherited { local, .. } => local.to_string(),
            Self::Bound(address) => address.clone(),
        }
    }

    /// A door on this socket, or on this address.
    pub(super) fn listen(&self) -> Result<BoundServer, String> {
        match self {
            Self::Inherited { listener, .. } => {
                BoundServer::over(listener.try_clone().map_err(|error| error.to_string())?)
            }
            Self::Bound(address) => BoundServer::bind(address),
        }
    }

    /// Where to listen again once `bound` stopped: the same socket, or the
    /// address the first bind got (with port 0 asked, the kernel's choice),
    /// so a client's port stays right.
    pub(super) fn again(self, bound: SocketAddr) -> Self {
        match self {
            Self::Bound(_) => Self::Bound(bound.to_string()),
            inherited @ Self::Inherited { .. } => inherited,
        }
    }
}

/// Bytes read from one side that the other has not taken yet.
#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    sent: usize,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.sent == self.bytes.len()
    }

    /// Bytes read from one side that the other has not taken yet.
    fn pending(&self) -> usize {
        self.bytes.len() - self.sent
    }

    /// Keep `rest`, which a write did not take. Only called when empty.
    fn keep(&mut self, rest: &[u8]) {
        if !rest.is_empty() {
            self.bytes.extend_from_slice(rest);
        }
    }

    /// Write what waits to `to`. An error is the socket's, never "not
    /// now".
    fn flush(&mut self, to: &TcpStream) -> io::Result<()> {
        self.sent += send(to, &self.bytes[self.sent..])?;
        if self.is_empty() {
            // Its memory goes back: a quiet connection holds none.
            *self = Self::default();
        }
        Ok(())
    }
}

/// One write of `bytes` to `to`: how many it took, 0 when it takes none
/// now.
fn send(mut to: &TcpStream, bytes: &[u8]) -> io::Result<usize> {
    match to.write(bytes) {
        Ok(sent) => Ok(sent),
        Err(error) if not_now(&error) => Ok(0),
        Err(error) => Err(error),
    }
}

fn not_now(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// Close `client` so that nothing more reaches it: with `SO_LINGER=0` the
/// kernel drops what it had not sent and resets the connection.
fn reset(client: TcpStream) {
    let _ = sockopt::set_socket_linger(&client, Some(Duration::ZERO));
    drop(client);
}

// ───────────────────────── R5 P1-2: client framing guard ─────────────────────────

/// Why the client framing guard refused a request before its rejected bytes
/// reached tiny_http.
#[derive(Debug)]
enum FrameError {
    /// The header block grew past [`MAX_RELAY_HEADER_BYTES`] without its
    /// `\r\n\r\n` terminator.
    HeaderTooLarge,
    /// Conflicting or malformed framing: duplicate `Content-Length` values
    /// with differing trimmed values, a header line without a colon, a bad
    /// chunk-size hex line, an over-long chunk-size line, or a chunk size
    /// that overflows the platform `usize`.
    BadRequest,
    /// An all-digits `Content-Length` overflows u128 or exceeds
    /// [`MAX_RELAY_CONTENT_LENGTH`]. `is_head` records whether the rejected
    /// request method was HEAD: RFC 9110 requires a HEAD response to carry
    /// the same headers as the equivalent GET but NO message body, so the
    /// raw 413 head declares the 44-byte JSON length and omits the body.
    ContentTooLarge { is_head: bool },
}

/// The 44-byte JSON body of the raw 413 refusal (kept as a constant so the
/// `Content-Length` header and the emitted body can never drift).
const CONTENT_TOO_LARGE_BODY: &[u8] = b"{\"error\":\"request content length too large\"}";

impl FrameError {
    /// The exact raw refusal bytes written straight to the real client. The
    /// relay bypasses tiny_http's `Response` header filtering here on purpose:
    /// these heads must carry `Connection: close` on the wire (tiny_http 0.12
    /// drops hop-by-hop `Connection` headers added through `Response`).
    fn raw_response(&self) -> Vec<u8> {
        match self {
            FrameError::HeaderTooLarge => b"HTTP/1.1 431 Request Header Fields Too Large\r\n\
                  Content-Type: text/plain; charset=utf-8\r\n\
                  Content-Length: 0\r\n\
                  Connection: close\r\n\r\n"
                .to_vec(),
            FrameError::BadRequest => b"HTTP/1.1 400 Bad Request\r\n\
                  Content-Type: text/plain; charset=utf-8\r\n\
                  Content-Length: 0\r\n\
                  Connection: close\r\n\r\n"
                .to_vec(),
            FrameError::ContentTooLarge { is_head } => {
                let body = CONTENT_TOO_LARGE_BODY;
                let mut raw = Vec::with_capacity(160 + body.len());
                raw.extend_from_slice(b"HTTP/1.1 413 Payload Too Large\r\n");
                raw.extend_from_slice(b"Content-Type: application/json; charset=utf-8\r\n");
                raw.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
                raw.extend_from_slice(b"Connection: close\r\n\r\n");
                // P2-4: a HEAD request gets the identical head with the exact
                // entity length but zero body bytes (RFC 9110 §9.3.2).
                if !*is_head {
                    raw.extend_from_slice(body);
                }
                raw
            }
        }
    }
}

/// One raw refusal parked on an [`Open`] whose earlier validated request is
/// still being answered by tiny_http (R5 P1-2). It is delivered in order at
/// [`Step::BackendEnded`] via [`Relay::start_reject`], which arms the
/// non-blocking [`Connection::Rejecting`] drain with a fresh
/// [`RELAY_REJECT_DEADLINE`] window.
struct PendingReject {
    raw: Vec<u8>,
}

/// Body framing selected by a validated request header block, ordered by
/// tiny_http 0.12's `new_request` precedence (Upgrade > Transfer-Encoding >
/// Content-Length).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum HeaderBodyMode {
    /// No body (CL absent or 0): ready for a pipelined next request.
    #[default]
    None,
    /// Fixed-length body (`Content-Length: n`, `n > 0`).
    Fixed(u64),
    /// Any `Transfer-Encoding` header was present (chunked decoder).
    Chunked,
    /// The first `Connection` header contains `upgrade` (tunnel/WebSocket).
    Upgrade,
}

/// Routing facts parsed from one request header block, mirroring tiny_http
/// 0.12's `new_request` decisions (request.rs:143-227) together with the
/// relay's stricter smuggle/cap checks.
#[derive(Debug, Clone, Copy, Default)]
struct HeaderRouting {
    body: HeaderBodyMode,
    /// P1-4: tiny_http 0.12 `ClientConnection::next` would set
    /// `no_more_requests` after this request (client.rs:246-262): the first
    /// `Connection` value contains `close` or `upgrade`, or the request is
    /// HTTP/1.0 without `keep-alive` in that first value, or tiny_http rejects
    /// the request line / Expect header.
    connection_close: bool,
}

/// Trim ASCII OWS (space / horizontal tab) and CR/LF around a header field or
/// value, matching the `str::trim` on the ASCII header text tiny_http parses
/// after `read_next_line` strips the line's CR.
fn trim_ascii_ows(bytes: &[u8]) -> &[u8] {
    let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
    let start = bytes.iter().position(|b| !is_ws(*b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_ws(*b))
        .map_or(start, |i| i + 1);
    &bytes[start..end]
}

/// Trim only ASCII space / horizontal tab (the OWS allowed inside an
/// otherwise strict header line after the R6 control-byte scan).
fn trim_sp_ht(bytes: &[u8]) -> &[u8] {
    let is_ows = |b: u8| matches!(b, b' ' | b'\t');
    let start = bytes
        .iter()
        .position(|b| !is_ows(*b))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_ows(*b))
        .map_or(start, |i| i + 1);
    &bytes[start..end]
}

/// Substring test over byte slices (no allocation; needles are short ASCII
/// tokens such as `upgrade` / `close` / `keep-alive`).
fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Parsed request-line facts the relay needs for routing and close parity
/// with tiny_http 0.12.
///
/// `is_head` follows the R6/R7 work order: trim both ends with the HTTP
/// ASCII-whitespace/control set (SP, HT, LF, VT, FF, CR) and compare the
/// first space-delimited token exactly to `HEAD` (HTTP methods are
/// case-sensitive in tiny_http's `Method::from_str`). `http10` mirrors
/// `parse_request_line`'s literal `split(' ')` third token
/// (client.rs:284-294) compared to `HTTP/1.0`. `tiny_http_rejects` mirrors
/// tiny_http's `WrongRequestLine` → 400 + terminate path
/// (client.rs:112-115,188-196): a non-ASCII line, a missing path token, or
/// an unsupported version token. The request line is NOT control-scanned for
/// embedded CR/LF (Fix A leniency for the hostile-legacy test), so a bare
/// CR/LF inside the target does not disturb the three space tokens.
/// Request-line version/validity classification for tiny_http 0.12 parity.
/// `Http10` and `Rejected` are mutually exclusive: a valid `HTTP/1.0` token
/// always has a path token and a supported version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestLineProtocol {
    Http10,
    OtherSupported,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestLineInfo {
    is_head: bool,
    protocol: RequestLineProtocol,
}

impl RequestLineInfo {
    fn parse(line: &[u8]) -> Self {
        // tiny_http reads the request line as ASCII; a non-ASCII byte makes
        // the line invalid (WrongRequestLine -> 400 + terminate). Trust no
        // token facts from such a line.
        if line.iter().any(|byte| *byte >= 0x80) {
            return Self {
                is_head: false,
                protocol: RequestLineProtocol::Rejected,
            };
        }
        // Trim both ends with the exact byte set the R7 parity order pins:
        // SP, HT, LF, VT (0x0b), FF (0x0c), CR. Embedded controls (the
        // hostile-legacy bare CR/LF in the target) are preserved.
        let is_line_trim = |byte: u8| matches!(byte, b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b' ');
        let start = line
            .iter()
            .position(|byte| !is_line_trim(*byte))
            .unwrap_or(line.len());
        let end = line
            .iter()
            .rposition(|byte| !is_line_trim(*byte))
            .map_or(start, |index| index + 1);
        let trimmed = &line[start..end];
        let mut tokens = trimmed.split(|byte| *byte == b' ');
        let method = tokens.next();
        let path = tokens.next();
        let version = tokens.next();
        let is_head = method == Some(b"HEAD");
        // tiny_http 0.12's accepted version set (request.rs / client.rs
        // parse_request_line match arms).
        let protocol = match (path, version) {
            (Some(_), Some(b"HTTP/1.0")) => RequestLineProtocol::Http10,
            (Some(_), Some(b"HTTP/0.9" | b"HTTP/1.1" | b"HTTP/2.0" | b"HTTP/3.0")) => {
                RequestLineProtocol::OtherSupported
            }
            _ => RequestLineProtocol::Rejected,
        };
        Self { is_head, protocol }
    }
}

/// Mirror tiny_http 0.12's `ClientConnection::next` connection-close decision
/// (client.rs:246-262) for the FIRST `Connection` header value, already
/// ASCII-lowercased. The match arms are ordered `close` → `upgrade` →
/// HTTP/1.0-without-keep-alive → no-header-HTTP/1.0; the boolean union here
/// is exactly equivalent.
fn tiny_http_connection_closes(http10: bool, first_connection_lower: Option<&[u8]>) -> bool {
    match first_connection_lower {
        Some(value) => {
            bytes_contains(value, b"close")
                || bytes_contains(value, b"upgrade")
                || (http10 && !bytes_contains(value, b"keep-alive"))
        }
        None => http10,
    }
}

/// Parse a decimal digit string into u128 with overflow detection.
fn parse_decimal_u128(digits: &[u8]) -> Option<u128> {
    let mut value: u128 = 0;
    for byte in digits {
        value = value
            .checked_mul(10)?
            .checked_add(u128::from(byte - b'0'))?;
    }
    Some(value)
}

/// Parse the header fields of one request header block. `block` is the
/// bytes up to (but not including) the first CR of the terminating
/// `\r\n\r\n`; with strict CRLF framing its segments are the request line
/// (first) and the header lines, each already without its line ending.
///
/// R6 P1-1 parity hardening: for EVERY header line (`line_index > 0`) any
/// byte outside the HTTP field grammar is a raw 400 — C0 controls other
/// than horizontal tab (NUL/VT/FF/CR/LF/…) and DEL (0x7f) or any
/// non-ASCII byte (>= 0x80). This matches tiny_http 0.12's
/// `read_next_line` ASCII check plus `HeaderField::from_str` whitespace
/// rejection instead of letting the relay and the backend disagree. The
/// FIRST segment is the request line and remains deliberately lenient for
/// bare CR/LF inside the request-target (R5 Fix A: the
/// `a_hostile_legacy_path_cannot_write_a_header_or_a_log_line` test relies
/// on the request reaching the handler so the application's own 401 /
/// sanitization runs); the relay forwards the block verbatim. An empty
/// block or an empty request line is still a 400. Every `Content-Length`
/// value must be a non-empty all-ASCII-digit decimal (Rust's integer parser
/// accepts a leading `+`, which previously let
/// `+18446744073709551615` bypass the cap); a TE header together with any
/// CL is rejected as smuggling.
fn parse_header_routing(block: &[u8]) -> Result<HeaderRouting, FrameError> {
    if block.is_empty() {
        return Err(FrameError::BadRequest);
    }
    let mut has_te = false;
    let mut cl_values: Vec<&[u8]> = Vec::new();
    let mut first_connection: Option<&[u8]> = None;
    // R7 P1-1: only the FIRST Expect header counts, mirroring tiny_http's
    // `header.field.equiv("Expect")` lookup (request.rs:162-170).
    let mut first_expect: Option<&[u8]> = None;
    let mut request_line = RequestLineInfo::parse(b"");

    let mut cursor = block;
    let mut line_index = 0usize;
    while !cursor.is_empty() {
        let (line, rest) = match cursor.windows(2).position(|window| window == b"\r\n") {
            Some(pos) => (&cursor[..pos], &cursor[pos + 2..]),
            None => (cursor, &[][..]),
        };
        if line_index == 0 {
            request_line = RequestLineInfo::parse(line);
        } else {
            // R6 P1-1: strict header-line byte grammar. TAB (0x09) is the
            // only C0 control permitted (OWS / obs-fold-adjacent); every
            // other control (including CR/LF from a bare boundary, VT, FF,
            // NUL), DEL and non-ASCII is a raw 400 before forwarding.
            if line
                .iter()
                .any(|&byte| (byte < 0x20 && byte != b'\t') || byte >= 0x7f)
            {
                return Err(FrameError::BadRequest);
            }
            if line.is_empty() {
                // A later empty segment is a blank line inside the block.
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
        if line_index == 0 && line.is_empty() {
            // The request line is the first segment and must be non-empty.
            return Err(FrameError::BadRequest);
        }
        line_index += 1;
        cursor = rest;
    }

    // R7 P1-1/P2-4: tiny_http terminates the connection after a 417 for a
    // non-`100-continue` first Expect (request.rs:162-170, client.rs:216-220)
    // and after a 400 for a WrongRequestLine (client.rs:112-115,188-196,
    // 284-294). Latching connection_close here makes the Open error table
    // take branch 4 for a pipelined later malformed block: the backend's own
    // 417/400 owns the response and no relay-appended refusal is doubled.
    let expect_fails =
        first_expect.is_some_and(|value| !value.eq_ignore_ascii_case(b"100-continue"));
    let http10 = request_line.protocol == RequestLineProtocol::Http10;
    let mut first_connection_upgrade = false;
    let connection_closes = if let Some(connection) = first_connection {
        let lower = connection.to_ascii_lowercase();
        first_connection_upgrade = bytes_contains(&lower, b"upgrade");
        tiny_http_connection_closes(http10, Some(&lower))
    } else {
        tiny_http_connection_closes(http10, None)
    };
    let connection_close =
        request_line.protocol == RequestLineProtocol::Rejected || expect_fails || connection_closes;
    // CL.CL smuggle guard: duplicate CL headers whose trimmed values differ
    // are ambiguous between tiny_http's first-CL-wins and an intermediary's
    // last-CL-wins; refuse before forwarding either request byte.
    if cl_values.len() >= 2 {
        let first = cl_values[0];
        if cl_values.iter().skip(1).any(|value| *value != first) {
            return Err(FrameError::BadRequest);
        }
    }
    // RFC 9112 §6.3: a message carrying both Transfer-Encoding and
    // Content-Length is a request-smuggling ambiguity; reject it before
    // any validated byte reaches the bridge.
    if has_te && !cl_values.is_empty() {
        return Err(FrameError::BadRequest);
    }
    // Every CL must be a non-empty all-digits decimal. Non-numeric shapes
    // (including a leading `+`/`-`, whitespace already trimmed, or an
    // empty value) are 400 rather than ignored: tiny_http's own parse may
    // accept the `+` form as usize and then panic in EqualReader's drop.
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
        if first_cl.is_none() {
            first_cl = Some(u64::try_from(parsed).unwrap_or(u64::MAX));
        }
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
    })
}

/// Classify one strict header line (`name: value`) into the routing facts
/// the framing automaton needs. The line has passed the R6 control-byte
/// scan, so only SP/HT can remain as whitespace.
fn parse_header_field<'a>(
    line: &'a [u8],
    has_te: &mut bool,
    cl_values: &mut Vec<&'a [u8]>,
    first_connection: &mut Option<&'a [u8]>,
    first_expect: &mut Option<&'a [u8]>,
) -> Result<(), FrameError> {
    // R6 P1-1: tiny_http trims the whole line (`line.as_str().trim()`)
    // before `Header::from_str` splits on the first colon, and
    // `HeaderField::from_str` (common.rs:230) rejects any whitespace in the
    // field name. Trimming the whole line first and then rejecting SP/HT
    // inside the field pins `HeaderName : 1` to a raw 400 (the space
    // before the colon stays in the field name).
    let line = trim_sp_ht(line);
    let Some(colon) = line.iter().position(|byte| *byte == b':') else {
        // A header line without a colon makes tiny_http's Header FromStr
        // fail and rejects the request (WrongHeader); fail closed 400.
        return Err(FrameError::BadRequest);
    };
    let field = &line[..colon];
    if field.is_empty() || field.iter().any(|byte| matches!(byte, b' ' | b'\t')) {
        return Err(FrameError::BadRequest);
    }
    let value = trim_ascii_ows(&line[colon + 1..]);
    if field.eq_ignore_ascii_case(b"transfer-encoding") {
        *has_te = true;
    } else if field.eq_ignore_ascii_case(b"connection") && first_connection.is_none() {
        *first_connection = Some(value);
    } else if field.eq_ignore_ascii_case(b"expect") && first_expect.is_none() {
        // R7 P1-1: tiny_http's request.rs:162 looks up the FIRST Expect
        // header via `header.field.equiv("Expect")`; a second Expect is
        // ignored for the 417 decision (but still forwarded verbatim).
        *first_expect = Some(value);
    } else if field.eq_ignore_ascii_case(b"content-length") {
        cl_values.push(value);
    }
    Ok(())
}

/// Byte-level framing guard for one Open client→bridge direction (R5 P1-2,
/// R6 P1-1/P1-3/P1-5).
///
/// The automaton parses just enough HTTP framing to enforce the relay caps
/// and smuggle checks, and appends every VALIDATED byte to the caller's
/// `out` verbatim (header blocks, fixed bodies, chunk framing and data, and
/// the final chunk CRLF). On [`FrameError`] the rejected request's bytes
/// are never emitted for the failing block; `out` already contains any
/// validated prefix (for example an earlier pipelined request in the same
/// read slice), which the caller must still write to the bridge before
/// delivering the refusal.
#[derive(Debug)]
enum ClientFraming {
    /// Accumulating a request header block up to `\r\n\r\n`.
    Headers { buf: Vec<u8> },
    /// Forwarding a fixed-length body; `remaining` body bytes still pass.
    FixedBody { remaining: u64 },
    /// Accumulating a chunk-size line up to its LF.
    ChunkedSize { line: Vec<u8> },
    /// Forwarding `remaining` bytes of one chunk's data.
    ChunkedData { remaining: usize },
    /// Expecting the CRLF after a chunk's data (`seen_cr` = CR already seen).
    ChunkedChunkCrlf { seen_cr: bool },
    /// R6 P1-3: after the zero chunk size line (`0\r\n`), the
    /// chunked_transfer 1.5.0 decoder (the same crate tiny_http 0.12 uses)
    /// accepts NO trailer section: the only legal continuation is the
    /// literal final CRLF (`\r\n`) terminating the last chunk. `seen_cr`
    /// tracks a CR already consumed across slices with the same two-byte
    /// pattern as [`ClientFraming::ChunkedChunkCrlf`]. Once the CRLF is
    /// forwarded the chunked message is complete and the automaton returns
    /// to [`ClientFraming::Headers`] for a possible pipelined request.
    ChunkedFinalCrlf { seen_cr: bool },
    /// Upgrade/tunnel: every later byte passes through untouched.
    Passthrough,
}

impl ClientFraming {
    fn new() -> Self {
        Self::Headers { buf: Vec::new() }
    }

    /// Feed one client read slice. Returns the first framing error. The
    /// tiny_http close predicate of any accepted header block is discarded;
    /// production turns use [`Self::feed_tracked`] to latch it on the Open.
    #[cfg(test)]
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(), FrameError> {
        let mut close_latch = false;
        self.feed_tracked(input, out, &mut close_latch)
    }

    /// Feed one client read slice while OR-ing the accepted header block's
    /// `connection_close` routing fact into `close_latch` (R6 P1-4). The
    /// latch is monotonic for the lifetime of the Open.
    fn feed_tracked(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        close_latch: &mut bool,
    ) -> Result<(), FrameError> {
        let mut rest = input;
        while !rest.is_empty() {
            let consumed = self.feed_slice(rest, out, close_latch)?;
            if consumed == 0 {
                // Every state consumes at least one byte of non-empty input;
                // this is a defensive no-spin guard.
                break;
            }
            rest = &rest[consumed..];
        }
        Ok(())
    }

    /// Process one slice against the current state, returning how many
    /// leading bytes of `input` were consumed (buffered or forwarded).
    // The framing automaton is one exhaustive state machine; splitting it
    // would scatter the invariant that each arm returns the consumed count.
    #[allow(clippy::too_many_lines)]
    fn feed_slice(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        close_latch: &mut bool,
    ) -> Result<usize, FrameError> {
        match self {
            ClientFraming::Headers { buf } => {
                if buf.is_empty() {
                    // R6 P1-5 fast path: no prior fragments — locate the
                    // terminator directly in `input` and never copy the
                    // slice into the accumulator before parsing.
                    match find_double_crlf(input) {
                        None => {
                            if input.len() > MAX_RELAY_HEADER_BYTES {
                                return Err(FrameError::HeaderTooLarge);
                            }
                            buf.extend_from_slice(input);
                            Ok(input.len())
                        }
                        Some(end) => {
                            let block_end = end + 4;
                            // Enforce the cumulative header cap on the
                            // COMPLETE block before parsing, so a >64KiB
                            // block ending in one slice yields the raw 431
                            // rather than being parsed first (and never
                            // forwarded).
                            if block_end > MAX_RELAY_HEADER_BYTES {
                                return Err(FrameError::HeaderTooLarge);
                            }
                            let routing = parse_header_routing(&input[..end])?;
                            *close_latch |= routing.connection_close;
                            // The whole header block (request line + headers +
                            // terminating empty line) is valid: forward verbatim.
                            out.extend_from_slice(&input[..block_end]);
                            let next = header_next_state(&routing);
                            *self = next;
                            // Exactly the block was consumed; the outer loop
                            // re-drives the suffix (body / pipelined request)
                            // straight from `input`.
                            Ok(block_end)
                        }
                    }
                } else {
                    // Prior fragments are buffered in `buf`; the terminator
                    // either crosses the buf/input boundary (its 4 bytes can
                    // use at most 3 bytes from either side) or lies wholly
                    // in `input`. Search the earliest match without copying
                    // the (potentially megabyte-sized) input suffix.
                    let tail = &buf[buf.len().saturating_sub(3)..];
                    let tail_base = buf.len() - tail.len();
                    let head_n = input.len().min(3);
                    let mut overlap = [0u8; 6];
                    overlap[..tail.len()].copy_from_slice(tail);
                    overlap[tail.len()..tail.len() + head_n].copy_from_slice(&input[..head_n]);
                    let overlap_len = tail.len() + head_n;
                    let crossing_start =
                        find_double_crlf(&overlap[..overlap_len]).map(|p| tail_base + p);
                    let input_start = find_double_crlf(input).map(|p| buf.len() + p);
                    let match_start = match (crossing_start, input_start) {
                        (Some(c), Some(i)) => Some(c.min(i)),
                        (Some(c), None) => Some(c),
                        (None, Some(i)) => Some(i),
                        (None, None) => None,
                    };
                    let Some(start) = match_start else {
                        if buf.len() + input.len() > MAX_RELAY_HEADER_BYTES {
                            return Err(FrameError::HeaderTooLarge);
                        }
                        buf.extend_from_slice(input);
                        return Ok(input.len());
                    };
                    let block_end = start + 4;
                    // `buf.len() + input_consumed` is exactly the complete
                    // block length in the concatenated stream.
                    let input_consumed = block_end - buf.len();
                    if block_end > MAX_RELAY_HEADER_BYTES {
                        return Err(FrameError::HeaderTooLarge);
                    }
                    if start < buf.len() {
                        // The match starts inside the buffered prefix: the
                        // parse block is contiguous in `buf`; the terminator
                        // tail lives in the first `input_consumed` bytes of
                        // `input`. Emit all of `buf` plus that tail.
                        let routing = parse_header_routing(&buf[..start])?;
                        *close_latch |= routing.connection_close;
                        out.extend_from_slice(buf.as_slice());
                        out.extend_from_slice(&input[..input_consumed]);
                        *self = header_next_state(&routing);
                    } else {
                        // The match lies wholly in `input`: materialize the
                        // consumed prefix (block + terminator) contiguously,
                        // parse the block up to the match start and emit it.
                        buf.extend_from_slice(&input[..input_consumed]);
                        let routing = parse_header_routing(&buf[..start])?;
                        *close_latch |= routing.connection_close;
                        out.extend_from_slice(buf.as_slice());
                        *self = header_next_state(&routing);
                    }
                    Ok(input_consumed)
                }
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
            ClientFraming::ChunkedSize { line } => {
                // R6 P1-5: scan for the LF in `input` first so a single huge
                // pipelined slice (thousands of chunk lines + data) is never
                // copied into the size-line accumulator past its LF.
                let Some(nl_in_input) = input.iter().position(|b| *b == b'\n') else {
                    if line.len() + input.len() > MAX_CHUNK_SIZE_LINE {
                        return Err(FrameError::BadRequest);
                    }
                    line.extend_from_slice(input);
                    return Ok(input.len());
                };
                let complete_len = line.len() + nl_in_input + 1;
                if complete_len > MAX_CHUNK_SIZE_LINE {
                    return Err(FrameError::BadRequest);
                }
                // Zero-copy parse when no prior fragment exists (the common
                // pipelined case); otherwise extend the accumulator with only
                // the line up to and including its LF (bounded by the cap).
                let with_lf: &[u8] = if line.is_empty() {
                    &input[..=nl_in_input]
                } else {
                    line.extend_from_slice(&input[..=nl_in_input]);
                    line.as_slice()
                };
                // The line must end with CRLF: strip exactly one trailing CR
                // before the LF (a bare-LF size line is rejected).
                let without_lf = &with_lf[..with_lf.len() - 1];
                let size_line = without_lf
                    .strip_suffix(b"\r")
                    .ok_or(FrameError::BadRequest)?;
                // R6 P1-3 parity with chunked_transfer 1.5.0's size-line
                // grammar: after removing the mandatory line-ending CR, no
                // other CR, no C0 control except TAB, and no DEL/non-ASCII
                // may appear (this rejects a bare CR inside a chunk
                // extension such as `1;x\ry`).
                if size_line
                    .iter()
                    .any(|&byte| (byte < 0x20 && byte != b'\t') || byte >= 0x7f)
                {
                    return Err(FrameError::BadRequest);
                }
                let hex_part = size_line.split(|b| *b == b';').next().unwrap_or(b"");
                let hex_part = trim_ascii_ows(hex_part);
                if hex_part.is_empty() || !hex_part.iter().all(u8::is_ascii_hexdigit) {
                    return Err(FrameError::BadRequest);
                }
                let size = u64::from_str_radix(
                    std::str::from_utf8(hex_part).map_err(|_| FrameError::BadRequest)?,
                    16,
                )
                .map_err(|_| FrameError::BadRequest)?;
                let size = usize::try_from(size).map_err(|_| FrameError::BadRequest)?;
                // Valid line: forward it verbatim (hex, extensions, CRLF).
                out.extend_from_slice(with_lf);
                *self = if size == 0 {
                    ClientFraming::ChunkedFinalCrlf { seen_cr: false }
                } else {
                    ClientFraming::ChunkedData { remaining: size }
                };
                Ok(nl_in_input + 1)
            }
            ClientFraming::ChunkedData { remaining } => {
                let take = (*remaining).min(input.len());
                out.extend_from_slice(&input[..take]);
                *remaining -= take;
                if *remaining == 0 {
                    *self = ClientFraming::ChunkedChunkCrlf { seen_cr: false };
                }
                Ok(take)
            }
            ClientFraming::ChunkedChunkCrlf { seen_cr } => {
                // R7 P2-5: the CRLF is emitted ATOMICALLY — never append the
                // CR before its LF is validated. A lone leading CR is held in
                // `seen_cr` with zero bytes appended until the next slice
                // supplies the LF; a two-byte `\rX` is a BadRequest with
                // zero malformed bytes in `out`.
                if *seen_cr {
                    // The deferred CR is paired with this byte, which must
                    // be the LF completing the chunk's CRLF.
                    if input[0] != b'\n' {
                        return Err(FrameError::BadRequest);
                    }
                    out.extend_from_slice(b"\r\n");
                    *self = ClientFraming::ChunkedSize { line: Vec::new() };
                    Ok(1)
                } else if input[0] != b'\r' || (input.len() >= 2 && input[1] != b'\n') {
                    // Any first byte other than CR, or a two-byte `\rX`
                    // with X != LF, is a malformed CRLF: reject before any
                    // CRLF byte is forwarded.
                    Err(FrameError::BadRequest)
                } else if input.len() >= 2 {
                    // input[1] == b'\n': validate-then-emit the whole CRLF.
                    out.extend_from_slice(b"\r\n");
                    *self = ClientFraming::ChunkedSize { line: Vec::new() };
                    Ok(2)
                } else {
                    // Lone CR at the slice boundary: defer the byte and emit
                    // nothing until the LF arrives.
                    *seen_cr = true;
                    Ok(1)
                }
            }
            ClientFraming::ChunkedFinalCrlf { seen_cr } => {
                // R6 P1-3 / R7 P2-5: the zero chunk has no trailer section
                // in the chunked_transfer decoder tiny_http uses. Require the
                // literal final CRLF with the same atomic cross-slice
                // pattern as ChunkedChunkCrlf; any other first byte (a
                // trailer field, whitespace-only line, bare control) is
                // BadRequest BEFORE any CRLF byte is forwarded.
                if *seen_cr {
                    if input[0] != b'\n' {
                        return Err(FrameError::BadRequest);
                    }
                    out.extend_from_slice(b"\r\n");
                    *self = ClientFraming::Headers { buf: Vec::new() };
                    Ok(1)
                } else if input[0] != b'\r' || (input.len() >= 2 && input[1] != b'\n') {
                    // Malformed final CRLF (same atomic grammar as the chunk
                    // CRLF state): reject before forwarding any byte.
                    Err(FrameError::BadRequest)
                } else if input.len() >= 2 {
                    out.extend_from_slice(b"\r\n");
                    *self = ClientFraming::Headers { buf: Vec::new() };
                    Ok(2)
                } else {
                    *seen_cr = true;
                    Ok(1)
                }
            }
            ClientFraming::Passthrough => {
                out.extend_from_slice(input);
                Ok(input.len())
            }
        }
    }
}

/// Choose the framing state after an accepted header block, matching
/// tiny_http 0.12's request.rs reader ordering: the first `Connection`
/// value carrying `upgrade` selects the upgrade/tunnel path BEFORE the
/// Transfer-Encoding chunked path (a request carrying both
/// `Connection: upgrade` and `TE: chunked` is a WebSocket upgrade and goes
/// Passthrough); then TE → ChunkedSize; then Content-Length (0 or absent
/// → a fresh Headers state for a possible pipelined request; n →
/// FixedBody).
fn header_next_state(routing: &HeaderRouting) -> ClientFraming {
    match routing.body {
        HeaderBodyMode::Upgrade => ClientFraming::Passthrough,
        HeaderBodyMode::Chunked => ClientFraming::ChunkedSize { line: Vec::new() },
        HeaderBodyMode::None => ClientFraming::Headers { buf: Vec::new() },
        HeaderBodyMode::Fixed(n) => ClientFraming::FixedBody { remaining: n },
    }
}

/// Find the first `\r\n\r\n` in `buf`, returning the index of its first CR.
fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

/// Non-blocking connect progress of the bridge socket to tiny_http.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeLink {
    Connecting,
    Connected,
}

/// Monotonic client→bridge half-close progression:
/// `Open` → `Ended` (client FIN / read stopped) → `BridgeNotified` (tiny_http
/// write shutdown confirmed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientDirection {
    Open,
    Ended,
    BridgeNotified,
}

/// A client relayed both ways.
struct Open {
    client: TcpStream,
    /// R12 F1/F2 / R14 M3: shared strong [`BridgeHandle`] so the gate's
    /// `Weak` can observe bridge lifetime and serve threads can confirm EOF
    /// directly. The handle's Drop closes the fd and publishes the shared
    /// EOF flag in that order. The `Arc` moves into [`Drain`] when the Open
    /// leaves; the gate never holds a strong reference.
    bridge: Arc<BridgeHandle>,
    /// The bridge's own address: the client's key in the [`PeerTable`].
    key: SocketAddr,
    gate: Arc<Gate>,
    /// Whether the bridge's connect has ended well.
    bridge_link: BridgeLink,
    /// From the client, not yet taken by tiny_http.
    up: Pending,
    /// From tiny_http, not yet taken by the client.
    down: Pending,
    /// Client→bridge half-close progression.
    client_dir: ClientDirection,
    /// The deadline of the stream it carries ([`TransportAbort::bound`]);
    /// none for every other answer.
    deadline: StreamDeadline,
    /// Tokenized unconditional request-exchange deadlines armed by
    /// [`TransportAbort::arm_abort_at`] (R4 WI-2, R5 P1-4). Independent of
    /// `deadline`: the earliest fires even when `down` is empty, so a stalled
    /// request body cannot pin the connection. Each guard clears its own
    /// token on drop; the set is capped at [`MAX_ABORT_DEADLINES`]. Cleared
    /// when the connection enters [`Connection::Closing`].
    abort_deadlines: Vec<(u64, Instant)>,
    /// R5 P1-2: the client request framing guard for this Open direction.
    framing: ClientFraming,
    /// R5 P1-2: at least one validated frame byte block has been forwarded
    /// to the bridge on this connection (a prior request or a validated
    /// prefix of the current read).
    bridge_used: bool,
    /// R5 P1-2: a raw refusal parked behind an already-forwarded earlier
    /// pipelined request; delivered in order at [`Step::BackendEnded`].
    pending_reject: Option<PendingReject>,
    /// R6 P1-4: the accepted request's routing carried the tiny_http
    /// connection-close predicate (`Connection: close`/`upgrade`, or
    /// HTTP/1.0 without `keep-alive`). Latched monotonic from the framing
    /// guard. On a post-header framing error this decides whether a parked
    /// refusal has an ordered delivery slot (keep-alive) or the client
    /// direction is simply ended (the backend closes after this exchange).
    bridge_will_close: bool,
}

/// What a turn made of an [`Open`] connection.
#[derive(Debug)]
enum Step {
    Keep,
    /// The client is gone, or is to be reset.
    ClientGone,
    /// tiny_http ended its side: every request there is answered.
    BackendEnded,
    /// The bridge failed.
    BackendBroken,
    /// R5 P1-2: the framing guard produced a raw refusal that must be
    /// flushed to the client immediately (no validated byte reached the
    /// bridge); the carried bytes are the exact raw response.
    RefuseNow(Vec<u8>),
}

impl Open {
    /// The earliest live tokenized abort deadline (R5 P1-4).
    fn earliest_abort_at(&self) -> Option<Instant> {
        self.abort_deadlines.iter().map(|(_, at)| *at).min()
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

    /// Whether its stream's deadline has passed by `clocks`: from then on
    /// nothing more is passed on to the client (module doc).
    fn expired(&self, clocks: Clocks) -> bool {
        self.deadline != StreamDeadline::Unbounded
            && stream_window(self.deadline, clocks) == StreamWindow::Expired
    }

    /// R6 P2-1: whether ANY deadline governing this Open has expired by
    /// `clocks` — the bound stream deadline OR the earliest tokenized
    /// unconditional abort deadline (R4 WI-2). The ordered upgrade handoff
    /// must check this at every pump/grant point so a tokenized abort fires
    /// even while the filtered `101` tail is empty and no stream deadline
    /// was bound.
    fn any_deadline_expired(&self, clocks: Clocks) -> bool {
        self.expired(clocks)
            || self
                .earliest_abort_at()
                .is_some_and(|at| clocks.monotonic >= at)
    }

    /// When the loop is to come back to it for its deadline, by `clocks`:
    /// at the deadline, or at once when the deadline has passed with bytes
    /// of it still waiting here (`expire` resets it then, not when its
    /// client next reads). None for one with no deadline, or with nothing
    /// waiting past it: the first bytes that come reset it.
    fn wake_at(&self, clocks: Clocks) -> Option<Instant> {
        let stream = match stream_window(self.deadline, clocks) {
            StreamWindow::Unbounded => None,
            StreamWindow::Remaining(left) => clocks.monotonic.checked_add(left),
            StreamWindow::Expired => (!self.down.is_empty()).then_some(clocks.monotonic),
        };
        // R4 unconditional deadline participates even with `down` empty:
        // the poll loop must wake to sever a stalled request body. R5 P1-4
        // merges the earliest of the live tokenized deadlines.
        match (stream, self.earliest_abort_at()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// R5 steer Fix 5: the stream-deadline wake for connection states whose
    /// write backlog may be empty (`Closing`, `Upgrading`, and the
    /// `Rejecting` drain). Unlike [`Open::wake_at`], the Expired case is not
    /// gated on `down` being non-empty: an expired stream must wake the loop
    /// so the state's turn/expire sweep tears the connection down even when
    /// no bytes are queued.
    fn stream_wake_at(&self, clocks: Clocks) -> Option<Instant> {
        stream_deadline_wake(self.deadline, clocks)
    }

    /// One turn. `clock` is read afresh right before each write to the
    /// client: no verdict on the deadline is carried from one write to the
    /// next.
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
        // R4 unconditional deadline: fires with empty `down` too, so a
        // stalled request body (or a stalled response exchange) cannot pin
        // the connection. Fresh clock read; the expire sweep is the
        // backstop when poll does not wake exactly here. R5 P1-4: the
        // earliest of the tokenized guard deadlines.
        if self
            .earliest_abort_at()
            .is_some_and(|at| clock().monotonic >= at)
        {
            return Step::ClientGone;
        }
        // The deadline is read afresh before each write to the client:
        // what still waits here, or comes from the bridge, at or after it
        // is dropped with the client, never handed over late. tiny_http's
        // answer first: read before anything more is written to a side
        // that may have closed.
        if !self.down.is_empty()
            && (self.expired(clock()) || self.down.flush(&self.client).is_err())
        {
            return Step::ClientGone;
        }
        if self.down.is_empty() && bridge_ready {
            // R14 M3: the bridge is an `Arc<BridgeHandle>`; `.stream()`
            // yields the owned `TcpStream` reference for `Read`.
            match self.bridge.stream().read(scratch) {
                // Read only with nothing waiting: the whole answer is in
                // the kernel's hands by now.
                Ok(0) => return Step::BackendEnded,
                Ok(_) if self.expired(clock()) => return Step::ClientGone,
                Ok(read) => match send(&self.client, &scratch[..read]) {
                    Ok(sent) => self.down.keep(&scratch[sent..read]),
                    Err(_) => return Step::ClientGone,
                },
                Err(error) if not_now(&error) => {}
                Err(_) => return Step::BackendBroken,
            }
        }
        if !self.up.is_empty() && self.up.flush(self.bridge.stream()).is_err() {
            return Step::BackendBroken;
        }
        if self.up.is_empty() && self.client_dir == ClientDirection::Open && client_ready {
            match (&self.client).read(scratch) {
                Ok(0) => self.client_dir = ClientDirection::Ended,
                Ok(read) => {
                    // R5 P1-2: run the byte framing guard over the read
                    // slice. Validated bytes come out verbatim and are
                    // forwarded BEFORE any refusal is acted on, so a
                    // validated earlier pipelined request in the same slice
                    // is never lost or reordered. R6 P1-4: the accepted
                    // header block's close predicate is latched on the Open.
                    let mut framed = Vec::with_capacity(read);
                    let frame_result = self.framing.feed_tracked(
                        &scratch[..read],
                        &mut framed,
                        &mut self.bridge_will_close,
                    );
                    if !framed.is_empty() {
                        self.bridge_used = true;
                        match send(self.bridge.stream(), &framed) {
                            Ok(sent) => self.up.keep(&framed[sent..]),
                            Err(_) => return Step::BackendBroken,
                        }
                    }
                    match frame_result {
                        Ok(()) => {}
                        Err(error) => {
                            let raw = error.raw_response();
                            // The automaton is still in the Headers state
                            // only when the FAILING block's headers were
                            // never accepted/forwarded (a header parse/cap
                            // error). Any other state means the header block
                            // was validated and reached tiny_http, so the
                            // backend already owns the response exchange.
                            let headers_never_forwarded =
                                matches!(self.framing, ClientFraming::Headers { .. });
                            if !headers_never_forwarded {
                                // R6 P1-4 branch 1: body-level framing error
                                // after forwarded headers/prefix. Never inject
                                // a synthetic refusal into an exchange the
                                // backend is already answering; end the
                                // client read direction and let the bridge
                                // drain/close naturally.
                                self.client_dir = ClientDirection::Ended;
                            } else if !self.bridge_used {
                                // R6 P1-4 branch 2: nothing valid reached the
                                // bridge at all: answer the client with the
                                // raw refusal immediately.
                                return Step::RefuseNow(raw);
                            } else if !self.bridge_will_close {
                                // R6 P1-4 branch 3: an earlier pipelined
                                // request is already with tiny_http on a
                                // keep-alive connection. Freeze the client
                                // direction and park the raw refusal for
                                // ordered delivery at BackendEnded (behind
                                // the earlier response).
                                self.client_dir = ClientDirection::Ended;
                                self.pending_reject = Some(PendingReject { raw });
                            } else {
                                // R6 P1-4 branch 4: the accepted traffic
                                // carries Connection: close/upgrade (or
                                // HTTP/1.0): tiny_http ends this connection
                                // after the exchange, so a parked refusal
                                // has no ordered slot. End the direction
                                // only; the backend's own close drives the
                                // teardown.
                                self.client_dir = ClientDirection::Ended;
                            }
                        }
                    }
                }
                Err(error) if not_now(&error) => {}
                Err(_) => return Step::ClientGone,
            }
        }
        if self.client_dir == ClientDirection::Ended && self.up.is_empty() {
            // R13 F3 / R14 M3: publish EOF and transition to BridgeNotified
            // ONLY when the write shutdown is confirmed (`Ok` / `NotConnected`).
            // On an unexpected shutdown error it stays `Ended` so the terminal
            // teardown sites route through dropping the final
            // `Arc<BridgeHandle>` / `client_gone` instead of assuming the
            // bridge write side is at EOF.
            if shutdown_bridge_write(self.bridge.stream(), &self.gate) {
                self.client_dir = ClientDirection::BridgeNotified;
            }
        }
        Step::Keep
    }
}

/// Wake instant for a bare [`StreamDeadline`] without the `down`-emptiness
/// condition used by [`Open::wake_at`]: the deadline instant when the window
/// is still remaining, or `clocks.monotonic` once it has expired so the next
/// loop iteration runs the state's expiry/reset path promptly.
fn stream_deadline_wake(deadline: StreamDeadline, clocks: Clocks) -> Option<Instant> {
    match stream_window(deadline, clocks) {
        StreamWindow::Unbounded => None,
        StreamWindow::Remaining(left) => clocks.monotonic.checked_add(left),
        StreamWindow::Expired => Some(clocks.monotonic),
    }
}

/// The answer has ended and the client's write side is closed: the client
/// is read, and what it sends dropped, until it closes too or `until`.
struct Tail {
    client: TcpStream,
    until: Instant,
}

/// The client is gone: its bridge is read and dropped until tiny_http ends
/// it (module doc).
struct Drain {
    bridge: Arc<BridgeHandle>,
    key: SocketAddr,
}

/// Length of the fresh grant nonce: 128 bits rendered as 32 hex chars.
const GRANT_NONCE_LEN: usize = 32;
/// The grant header marker after its leading CRLF: ASCII case-insensitive
/// `x-spawn-upgrade-grant` plus the exact `: ` separator (23 bytes). The
/// marker as matched includes the preceding `\r\n`, which terminates the
/// previous header line and is emitted even when the grant line is stripped.
const GRANT_MARKER: &[u8] = b"\r\nx-spawn-upgrade-grant: ";

/// Hard cap on client→bridge bytes drained from the real client while the
/// ordered upgrade handoff is still `Upgrading` (before the grant lease).
/// A pipelining client may send its first WebSocket frames together with the
/// upgrade request; beyond this the handoff is refused fail-closed instead of
/// growing the frozen `up` buffer without bound or spinning one byte per poll.
const MAX_UPGRADE_TAIL: usize = 128 * 1024;

/// Phase of the [`UpgradeGrantFilter`] byte automaton.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrantPhase {
    /// Scanning the `101` block for the grant marker.
    Scan,
    /// The marker matched; matching the exact 32-hex nonce.
    Nonce,
    /// The nonce matched; matching the grant line's trailing CRLF.
    LineEnd,
    /// The real grant line was stripped; positioned at the start of the next
    /// header line (or of the block's empty line).
    AfterGrantLineStart,
    /// At a line start after a `\r`: expecting the `\n` that ends an empty
    /// line (-> [`GrantPhase::Done`]) or a trailing header line.
    AfterGrantLineStartCr,
    /// Inside a trailing header line that follows the grant line; forwarding
    /// its bytes until its own CRLF.
    AfterGrantTrailingHeader,
    /// A trailing header line just saw its `\r`; expecting the terminating
    /// `\n` to return to a line start.
    AfterGrantTrailingHeaderCr,
    /// The header block's empty line was seen; every later byte passes through.
    Done,
}

/// Streaming filter that removes the relay's own `X-Spawn-Upgrade-Grant`
/// line from the `101` block before the bytes reach the real browser
/// client (issue #452 2A, R3; exact line termination in R3.1).
///
/// The session thread adds the grant header as the last header it writes, so
/// the normal wire tail is `…<previous header>\r\nX-Spawn-Upgrade-Grant:
/// <nonce>\r\n\r\n`. The automaton nevertheless tracks exact line state after
/// the stripped grant line: any trailing header line that follows it (for
/// example a `Sec-WebSocket-Protocol` emitted after the grant by another
/// writer) is forwarded verbatim through its own CRLF, and the filter
/// completes ONLY on the empty line's `\r\n` read at a line start. Finishing
/// on the first CRLF after the grant would truncate such a block early. The
/// grant's leading CRLF (the previous line's ending) is emitted; the grant
/// name through its own trailing CRLF is stripped whole; the block's
/// empty-line CRLF is forwarded and completes the filter. A candidate with a
/// mismatched name or nonce is released verbatim and scanning resumes, so a
/// spoofed or pipelined look-alike cannot desynchronize the stream.
///
/// Matching is byte-wise across arbitrary chunk boundaries with a bounded
/// holdback (at most the 25-byte marker + 32 nonce bytes + 2 line-ending
/// bytes): no chunk is buffered wholesale and only committable output is
/// returned from [`UpgradeGrantFilter::feed`].
struct UpgradeGrantFilter {
    /// The expected 32 lowercase hex nonce bytes.
    nonce: [u8; GRANT_NONCE_LEN],
    phase: GrantPhase,
    /// Candidate bytes withheld until the line proves to be the real grant.
    hold: Vec<u8>,
    /// Matched length of [`GRANT_MARKER`] while in [`GrantPhase::Scan`].
    marker_at: usize,
    /// Matched nonce bytes while in [`GrantPhase::Nonce`].
    nonce_at: usize,
    /// Matched trailing CRLF prefix in [`GrantPhase::LineEnd`]. The
    /// post-grant line-state phases carry their own state in `phase`.
    end_at: usize,
}

impl UpgradeGrantFilter {
    fn new(nonce: &str) -> Self {
        let mut bytes = [0_u8; GRANT_NONCE_LEN];
        bytes.copy_from_slice(nonce.as_bytes());
        Self {
            nonce: bytes,
            phase: GrantPhase::Scan,
            hold: Vec::new(),
            marker_at: 0,
            nonce_at: 0,
            end_at: 0,
        }
    }

    /// Whether the filtered `101` header block (grant line removed, empty
    /// line forwarded) has been streamed completely.
    fn complete(&self) -> bool {
        self.phase == GrantPhase::Done
    }

    /// Feed a chunk read from the bridge; return exactly the bytes that may
    /// be written to the real client. Held candidate bytes are released
    /// verbatim if a candidate proves not to be the grant line.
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
            GrantPhase::AfterGrantLineStart
            | GrantPhase::AfterGrantLineStartCr
            | GrantPhase::AfterGrantTrailingHeader
            | GrantPhase::AfterGrantTrailingHeaderCr => self.after_grant_byte(byte, out),
            GrantPhase::Scan => self.scan_byte(byte, out),
            GrantPhase::Nonce => self.nonce_byte(byte, out),
            GrantPhase::LineEnd => self.line_end_byte(byte, out),
        }
    }

    /// Case-insensitive comparison for the ASCII letter positions of the
    /// marker; every other marker byte (`\r`, `\n`, `-`, `:`, space) is
    /// exact.
    fn marker_matches(wanted: u8, got: u8) -> bool {
        if wanted.is_ascii_alphabetic() {
            wanted.eq_ignore_ascii_case(&got)
        } else {
            wanted == got
        }
    }

    fn scan_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        let at = self.marker_at;
        if at < GRANT_MARKER.len() && Self::marker_matches(GRANT_MARKER[at], byte) {
            self.hold.push(byte);
            self.marker_at = at + 1;
            if self.marker_at == GRANT_MARKER.len() {
                // The marker's leading CRLF ends the previous header line and
                // goes out now; the name/colon/space span stays held until
                // the nonce and line ending prove this is the real grant.
                out.extend_from_slice(&self.hold[..2]);
                self.hold.drain(..2);
                self.phase = GrantPhase::Nonce;
                self.nonce_at = 0;
            }
            return;
        }
        // The partial candidate failed: release every withheld byte verbatim
        // and retry the offending byte as a possible fresh marker start
        // (the marker begins with `\r`, its only CR).
        out.extend_from_slice(&self.hold);
        self.hold.clear();
        self.marker_at = 0;
        if byte == GRANT_MARKER[0] {
            self.hold.push(byte);
            self.marker_at = 1;
        } else {
            out.push(byte);
        }
    }

    fn nonce_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        if self.nonce_at < GRANT_NONCE_LEN && byte == self.nonce[self.nonce_at] {
            self.hold.push(byte);
            self.nonce_at += 1;
            if self.nonce_at == GRANT_NONCE_LEN {
                self.phase = GrantPhase::LineEnd;
                self.end_at = 0;
            }
            return;
        }
        self.reject_candidate(byte, out);
    }

    fn line_end_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        match self.end_at {
            0 if byte == b'\r' => {
                self.hold.push(byte);
                self.end_at = 1;
            }
            1 if byte == b'\n' => {
                // The real grant line is complete: the whole held span
                // (name prefix + exact nonce + trailing CRLF) is stripped.
                // The next byte starts either a trailing header line or the
                // block's empty line; the exact line-state machine decides.
                self.hold.clear();
                self.phase = GrantPhase::AfterGrantLineStart;
                self.end_at = 0;
            }
            _ => self.reject_candidate(byte, out),
        }
    }

    /// A held candidate failed validation: flush all withheld bytes plus
    /// `byte` verbatim, reset the automaton and let `byte` start a fresh
    /// marker scan if it is a CR.
    fn reject_candidate(&mut self, byte: u8, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.hold);
        self.hold.clear();
        self.marker_at = 0;
        self.nonce_at = 0;
        self.end_at = 0;
        self.phase = GrantPhase::Scan;
        if byte == GRANT_MARKER[0] {
            self.hold.push(byte);
            self.marker_at = 1;
        } else {
            out.push(byte);
        }
    }

    /// After the grant line: forward every byte verbatim while tracking the
    /// exact line structure. The filter completes ONLY on an empty line
    /// (`\r\n`) whose CR is read at a line start immediately after the grant
    /// line or after a trailing header line's own CRLF. A header line that
    /// follows the grant (e.g. `Sec-WebSocket-Protocol`) is consumed through
    /// its terminating CRLF and returns to line start; finishing on the
    /// first CRLF after the grant would truncate such a block early.
    fn after_grant_byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        out.push(byte);
        match self.phase {
            GrantPhase::AfterGrantLineStart => {
                self.phase = if byte == b'\r' {
                    GrantPhase::AfterGrantLineStartCr
                } else {
                    GrantPhase::AfterGrantTrailingHeader
                };
            }
            GrantPhase::AfterGrantLineStartCr => {
                self.phase = if byte == b'\n' {
                    GrantPhase::Done
                } else {
                    // A bare CR followed by a non-LF is the start of a
                    // trailing header line (lenient line framing).
                    GrantPhase::AfterGrantTrailingHeader
                };
            }
            GrantPhase::AfterGrantTrailingHeader => {
                if byte == b'\r' {
                    self.phase = GrantPhase::AfterGrantTrailingHeaderCr;
                }
            }
            GrantPhase::AfterGrantTrailingHeaderCr => {
                self.phase = if byte == b'\n' {
                    GrantPhase::AfterGrantLineStart
                } else {
                    // The CR was an interior byte of the header value; the
                    // line continues.
                    GrantPhase::AfterGrantTrailingHeader
                };
            }
            GrantPhase::Scan | GrantPhase::Nonce | GrantPhase::LineEnd | GrantPhase::Done => {
                unreachable!("after_grant_byte handles only post-grant phases")
            }
        }
    }
}

/// Streaming exact matcher for the 45-byte R4 terminal-close sentinel
/// (`\0spawn-close:` + 32 hex). The raw terminal response written by
/// [`super::respond_terminal_json`] ends with this marker; the relay feeds
/// bridge bytes through this filter on the [`Connection::Closing`] path so
/// the marker never reaches the client while every byte before it (the HTTP
/// response head and JSON body) is forwarded verbatim.
///
/// Only a matching prefix of the sentinel is withheld across chunk
/// boundaries. On the first mismatching byte the withheld prefix is released
/// verbatim and the mismatching byte is rescanned as a possible marker start
/// (it may be NUL = `sentinel[0]`). A full match drops the marker, sets
/// `complete` and every further bridge byte is dropped (the terminal
/// response is the last thing on this bridge exchange).
struct SentinelFilter {
    sentinel: Vec<u8>,
    /// Matched prefix length currently withheld (== `sentinel[..matched]`).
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

    /// Feed one bridge chunk; return the bytes that may be written to the
    /// client now (matching prefixes are held back).
    fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        for &byte in chunk {
            self.byte(byte, &mut out);
        }
        out
    }

    fn byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        if self.complete {
            // Marker already consumed: the terminal exchange is over; drop
            // any trailing bridge bytes rather than forwarding them.
            return;
        }
        if byte == self.sentinel[self.matched] {
            self.matched += 1;
            if self.matched == self.sentinel.len() {
                self.complete = true;
                self.matched = 0;
            }
            // Matching prefix held back until the next byte proves or
            // disproves the candidate.
            return;
        }
        // Mismatch: release the withheld candidate prefix verbatim.
        out.extend_from_slice(&self.sentinel[..self.matched]);
        self.matched = 0;
        // Rescan the mismatching byte as a fresh marker start. For the
        // concrete sentinel the only NUL is index 0, so a mismatch byte
        // equal to NUL starts a new candidate; any other byte is emitted.
        if byte == self.sentinel[0] {
            self.matched = 1;
        } else {
            out.push(byte);
        }
    }
}

/// A connection carrying a raw terminal JSON close (R4 WI-2). The terminal
/// response (head + JSON body + sentinel) is being streamed from the
/// handler's raw writer through the bridge; [`SentinelFilter`] strips the
/// sentinel and the connection is closed in order once the marker is seen and
/// all filtered bytes are flushed. `deadline` is the hard outer bound for the
/// whole terminal exchange (the handler's `BUSY_REPLY_DEADLINE` or the
/// ticket refuse deadline plus relay grace); expiry resets the client.
struct Closing {
    open: Open,
    filter: SentinelFilter,
    deadline: Instant,
}

/// R5 P1-7: whether a Closing exchange has passed its hard outer deadline or
/// the carried stream deadline, evaluated against fresh clocks on every call.
///
/// A free function rather than a closure capturing `closing`: the call's
/// shared borrow of `closing` ends when the `bool` is produced, so call sites
/// can interleave mutable borrows of `closing.open.down` / `.bridge`.
fn closing_deadline_passed(closing: &Closing) -> bool {
    Clocks::now().monotonic >= closing.deadline || closing.open.expired(Clocks::now())
}

/// A connection mid ordered upgrade handoff. The relay keeps pumping
/// bridge→client (the `101` and anything after it) with a fresh deadline
/// check before every client write, but freezes client→bridge forwarding:
/// bytes already read into `open.up` stay there and become the lease tail,
/// while bytes still in the client socket are read live by the session
/// thread after the grant.
struct Upgrading {
    open: Open,
    /// Streams the `101` and strips the grant line before client writes.
    filter: UpgradeGrantFilter,
    /// Final outcome channel held until grant/fail.
    done: mpsc::Sender<UpgradeOutcome>,
    /// When this state was entered (safety timeout).
    started: Instant,
}

impl Upgrading {
    /// R7 P2-6: the ordered upgrade handoff has outlived
    /// [`UPGRADE_HANDSHAKE_TIMEOUT`]. Evaluated against the turn's fresh
    /// clock at every grant-relevant point so a stalled 101 stream cannot
    /// reach the grant just because the timeout was only checked after it.
    fn handshake_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= UPGRADE_HANDSHAKE_TIMEOUT
    }

    /// R9 P2-2: the unified deadline verdict for every upgrade checkpoint.
    /// The 10 s handshake budget maps to [`UpgradeRefused::Missing`] (the
    /// grant never happened and the bridge/101 handoff is incomplete); any
    /// other governing deadline (bound stream deadline or tokenized abort)
    /// maps to [`UpgradeRefused::Severed`]. Checking the handshake first
    /// means a handshake expiry immediately before a queued-tail flush is
    /// reported `Missing` and the flush is skipped entirely (zero partial
    /// `101` bytes), instead of the old single `any_deadline_expired` sample
    /// that could miss the handshake and write the tail.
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

/// One connection, as far as it has got.
enum Connection {
    Open(Open),
    Upgrading(Upgrading),
    Tail(Tail),
    Drain(Drain),
    Closing(Closing),
    /// R5 steer Fix 2: a raw refusal (`FrameError::raw_response()` bytes)
    /// being delivered to the client WITHOUT blocking the single Relay
    /// thread. The first non-blocking `send` in [`Relay::start_reject`]
    /// either writes the whole literal (→ [`Relay::ended`]) or parks the
    /// remainder in `down`; [`Relay::rejecting_turn`] flushes it on POLLOUT
    /// until empty or one of the deadlines fires, then resets/severs.
    Rejecting(Rejecting),
}

/// The non-blocking tail of a raw refusal write (R5 steer Fix 2).
struct Rejecting {
    client: TcpStream,
    gate: Arc<Gate>,
    /// Undelivered suffix of the raw refusal literal; empty once whole.
    down: Pending,
    /// Hard outer bound for this drain (`RELAY_REJECT_DEADLINE` from entry).
    deadline: Instant,
    /// The carried stream deadline copied from the [`Open`] being rejected;
    /// expiry of either deadline resets the client instead of completing.
    stream_deadline: StreamDeadline,
}

/// What `poll` waited on.
#[derive(Debug, Clone, Copy)]
enum Source {
    Wake,
    Listener,
    Client(u64),
    Bridge(u64),
}

/// Where bridges connect from on a host whose loopback network is all of
/// 127.0.0.0/8: an address drawn for each from the system's random numbers
/// (module doc).
struct Sources {
    random: std::fs::File,
}

impl Sources {
    /// None where such an address cannot be bound (only 127.0.0.1 is the
    /// host's own) or there are no random numbers to draw from.
    fn probe() -> Option<Self> {
        let mut sources = Self {
            random: std::fs::File::open("/dev/urandom").ok()?,
        };
        let address = sources.draw().ok()?;
        rustix::net::bind(&socket().ok()?, &SocketAddrV4::new(address, 0)).ok()?;
        Some(sources)
    }

    /// One of 127.1.0.0 to 127.254.255.255: never 127.0.0.1, which a
    /// connection that names no source is given.
    fn draw(&mut self) -> io::Result<Ipv4Addr> {
        let mut drawn = [0u8; 3];
        self.random.read_exact(&mut drawn)?;
        Ok(Ipv4Addr::new(127, 1 + drawn[0] % 254, drawn[1], drawn[2]))
    }
}

/// The loop (module doc).
struct Relay {
    /// None once stopping: closed, its port free.
    listener: Option<TcpListener>,
    backend: SocketAddr,
    sources: Option<Sources>,
    woken: UnixStream,
    door: Arc<Door>,
    peers: Arc<PeerTable>,
    connections: HashMap<u64, Connection>,
    next: u64,
    scratch: Box<[u8]>,
    /// Accepting is paused until then ([`ACCEPT_PAUSE`]).
    accept_after: Option<Instant>,
    said_paused: bool,
    /// Stopping, and when the answers under way are given up on.
    stopping: Option<Stopping>,
}

impl Drop for Relay {
    /// However the loop ends, a panic included: every client is closed, so
    /// nobody waits for it, and no request finds a client here. R12 F1/F2:
    /// every bridge's strong `Arc` is dropped (closing its fd) and the gate
    /// is marked bridge-EOF BEFORE the gate reaches Severed, so a serve
    /// thread racing an inline lazy-writer drop always sees confirmed EOF.
    fn drop(&mut self) {
        self.peers.clear();
        for (_, connection) in self.connections.drain() {
            match connection {
                Connection::Open(open) => {
                    // R14 M3: dropping the final strong `BridgeHandle` runs
                    // its Drop — synchronous fd close FIRST, shared EOF flag
                    // store ONLY THEN — before the gate reaches Severed.
                    drop(open.bridge);
                    open.gate.sever();
                }
                Connection::Upgrading(up) => {
                    drop(up.open.bridge);
                    up.open.gate.sever();
                    // The handler waits on `done`; dropping the sender makes
                    // its recv fail and the thread exit.
                }
                Connection::Closing(closing) => {
                    drop(closing.open.bridge);
                    closing.open.gate.sever();
                }
                Connection::Rejecting(rejecting) => {
                    // Its bridge was dropped inside `start_reject`.
                    rejecting.gate.sever();
                }
                Connection::Tail(_) => {}
                Connection::Drain(drain) => {
                    // The gate was already marked/severed in `client_gone`;
                    // drop the last strong bridge handle now (close fd +
                    // publish EOF via BridgeHandle::Drop).
                    drop(drain.bridge);
                }
            }
        }
    }
}

impl Relay {
    fn run(mut self) -> io::Result<()> {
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
            let ready = self.wait()?;
            let now = Instant::now();
            let mut accept = false;
            let mut turns: Vec<(u64, bool, bool)> = Vec::new();
            for source in ready {
                match source {
                    Source::Wake => {
                        while matches!((&self.woken).read(&mut self.scratch), Ok(read) if read > 0)
                        {
                        }
                    }
                    Source::Listener => accept = true,
                    // A connection's two sockets are waited on side by side.
                    Source::Client(id) => turns.push((id, true, false)),
                    Source::Bridge(id) => match turns.last_mut() {
                        Some(turn) if turn.0 == id => turn.2 = true,
                        _ => turns.push((id, false, true)),
                    },
                }
            }
            let asks = std::mem::take(
                &mut *self
                    .door
                    .asks
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            for (id, ask) in asks {
                self.asked(id, ask, now);
            }
            for (id, client_ready, bridge_ready) in turns {
                self.turn(id, client_ready, bridge_ready, now);
            }
            self.expire(now);
            if accept {
                self.accept(now)?;
            }
        }
    }

    /// Begin to stop (module doc): no new client, no further request of
    /// those there are, and the answers under way for [`STOP_GRACE`] (or
    /// the drain's grace) more.
    fn stop(&mut self, now: Instant, halt: Halt) {
        self.listener = None;
        let stopping = match halt {
            Halt::Stop => Stopping::Stop(now + STOP_GRACE),
            Halt::Drain(grace) => Stopping::Drain(now + grace),
        };
        let _ = self.door.until.set(stopping.until());
        self.stopping = Some(stopping);
        let ids: Vec<u64> = self.connections.keys().copied().collect();
        // Fail upgrade handoffs still in the ordered state before any turn:
        // a stopping/draining door grants no new long-lived session. The
        // handler's done receiver gets `Draining` and answers/returns.
        let upgrading: Vec<u64> = ids
            .iter()
            .copied()
            .filter(|id| matches!(self.connections.get(id), Some(Connection::Upgrading(_))))
            .collect();
        for id in upgrading {
            if let Some(Connection::Upgrading(up)) = self.connections.remove(&id) {
                self.upgrade_fail(up, UpgradeRefused::Draining);
            }
        }
        for id in ids {
            if let Some(Connection::Open(open)) = self.connections.get_mut(&id) {
                // As if the client had sent its end: tiny_http is told so
                // once what the client sent before has been passed on.
                if open.client_dir == ClientDirection::Open {
                    open.client_dir = ClientDirection::Ended;
                }
            }
            self.turn(id, false, false, now);
        }
    }

    /// Wait for a socket that can go on, a wake-up or the next deadline.
    // One poll set must merge every Connection state's deadlines and fds;
    // splitting the deadline math would risk a state being missed.
    #[allow(clippy::too_many_lines)]
    fn wait(&self) -> io::Result<Vec<Source>> {
        let clocks = Clocks::now();
        let now = clocks.monotonic;
        let mut sources = vec![Source::Wake];
        let mut fds = vec![PollFd::new(&self.woken, PollFlags::IN)];
        let mut connecting = 0;
        let paused = self.accept_after.filter(|after| *after > now);
        let mut deadline = match (paused, self.stopping.map(Stopping::until)) {
            (Some(one), Some(other)) => Some(one.min(other)),
            (one, other) => one.or(other),
        };
        let mut sooner = |at: Instant| {
            deadline = Some(deadline.map_or(at, |so_far| so_far.min(at)));
        };
        for (&id, connection) in &self.connections {
            match connection {
                Connection::Open(open) => {
                    connecting += usize::from(open.bridge_link == BridgeLink::Connecting);
                    // Woken at a stream's deadline, or at once past it:
                    // one with bytes still waiting here is reset then
                    // (`expire`), not when its client next reads.
                    if let Some(at) = open.wake_at(clocks) {
                        sooner(at);
                    }
                    // A parked raw refusal (`open.pending_reject`) has no
                    // deadline of its own while waiting for the backend: its
                    // delivery deadline is armed fresh by `start_reject` when
                    // [`Step::BackendEnded`] fires. The Open's stream deadline
                    // above and the bridge-IN interest below still bound the
                    // wait.
                    let (client, bridge) = open.interest();
                    if !client.is_empty() {
                        sources.push(Source::Client(id));
                        fds.push(PollFd::new(&open.client, client));
                    }
                    if !bridge.is_empty() {
                        sources.push(Source::Bridge(id));
                        fds.push(PollFd::new(open.bridge.stream(), bridge));
                    }
                }
                Connection::Upgrading(up) => {
                    // The deadline of the carried stream and the handshake
                    // safety bound both wake the loop.
                    if let Some(at) = up.open.wake_at(clocks) {
                        sooner(at);
                    }
                    // R5 steer Fix 5: wake at the stream deadline even when
                    // the filtered `101` backlog is empty (wake_at gates the
                    // Expired case on queued bytes).
                    if let Some(at) = up.open.stream_wake_at(clocks) {
                        sooner(at);
                    }
                    sooner(up.started + UPGRADE_HANDSHAKE_TIMEOUT);
                    // Client first, so the ready-source aggregation merges
                    // both sockets into one `(id, client_ready,
                    // bridge_ready)` turn exactly as for `Open`. With no
                    // queued down bytes the client is waited on for IN: a
                    // clean browser close is a TCP FIN that poll reports as
                    // POLLIN with a zero read (an empty interest mask would
                    // NOT surface that FIN — verified against Linux poll
                    // semantics — and the handoff would stall to its
                    // timeout). While a tail of the filtered `101` waits,
                    // the client is waited on for writability AND input so a
                    // FIN arriving while the write tail drains is still
                    // surfaced in the same turn (R4 P2-1). The turn's
                    // bounded client drain reads the EOF or the pipelined
                    // bytes a half-closed client still buffered, capped at
                    // MAX_UPGRADE_TAIL.
                    sources.push(Source::Client(id));
                    fds.push(PollFd::new(
                        &up.open.client,
                        if up.open.down.is_empty() {
                            PollFlags::IN
                        } else {
                            PollFlags::OUT | PollFlags::IN
                        },
                    ));
                    // Bridge output (the `101` with its grant line) is read
                    // only with nothing queued to the client, keeping the
                    // byte order strict (same discipline as `Open::turn`).
                    if up.open.down.is_empty() {
                        sources.push(Source::Bridge(id));
                        fds.push(PollFd::new(up.open.bridge.stream(), PollFlags::IN));
                    }
                }
                Connection::Closing(closing) => {
                    // The terminal exchange has its own hard deadline in
                    // addition to any (cleared) request deadline.
                    if let Some(at) = closing.open.wake_at(clocks) {
                        sooner(at);
                    }
                    // R5 steer Fix 5: the stream deadline must wake the loop
                    // with an empty filtered backlog too, so a stalled terminal
                    // close is torn down at its deadline rather than waiting
                    // for the Closing hard deadline alone.
                    if let Some(at) = closing.open.stream_wake_at(clocks) {
                        sooner(at);
                    }
                    sooner(closing.deadline);
                    // Only filtered response bytes flow to the client; the
                    // client side is never read in Closing (its upstream was
                    // shut at begin). Strict ordering: flush queued filtered
                    // bytes before reading more from the bridge.
                    if !closing.open.down.is_empty() {
                        sources.push(Source::Client(id));
                        fds.push(PollFd::new(&closing.open.client, PollFlags::OUT));
                    }
                    if closing.open.down.is_empty() && !closing.filter.complete() {
                        sources.push(Source::Bridge(id));
                        fds.push(PollFd::new(closing.open.bridge.stream(), PollFlags::IN));
                    }
                }
                Connection::Rejecting(rejecting) => {
                    // R5 steer Fix 2 / pre-commit steer Fix B: bound the
                    // non-blocking refusal drain by both its own 500ms
                    // deadline and the carried stream deadline. Register
                    // OUT ONLY. The turn never reads from the rejected
                    // client, so registering IN would stay permanently
                    // ready when the client left unread request bytes in
                    // its receive buffer (or its receive window is full):
                    // the loop would wake and re-turn with no progress at
                    // 100% CPU for the whole 500ms window. Linux poll(2)
                    // always reports POLLERR/POLLHUP even when only OUT is
                    // requested, and a flush error then resets/severs.
                    sooner(rejecting.deadline);
                    if let Some(at) = stream_deadline_wake(rejecting.stream_deadline, clocks) {
                        sooner(at);
                    }
                    sources.push(Source::Client(id));
                    fds.push(PollFd::new(&rejecting.client, PollFlags::OUT));
                }
                Connection::Tail(tail) => {
                    sooner(tail.until);
                    sources.push(Source::Client(id));
                    fds.push(PollFd::new(&tail.client, PollFlags::IN));
                }
                Connection::Drain(drain) => {
                    sources.push(Source::Bridge(id));
                    fds.push(PollFd::new(drain.bridge.stream(), PollFlags::IN));
                }
            }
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
            Err(Errno::INTR) => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        Ok(fds
            .iter()
            .zip(sources)
            .filter(|(fd, _)| !fd.revents().is_empty())
            .map(|(_, source)| source)
            .collect())
    }

    /// Take the clients that wait, at most [`ACCEPT_BATCH`].
    fn accept(&mut self, now: Instant) -> io::Result<()> {
        self.accept_after = None;
        for _ in 0..ACCEPT_BATCH {
            let Some(listener) = &self.listener else {
                break;
            };
            let paused = match listener.accept() {
                Ok((client, peer)) => match self.admit(client, peer) {
                    Ok(()) => {
                        self.said_paused = false;
                        continue;
                    }
                    Err(error) => error,
                },
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                Err(error) if exhausted(&error) => error,
                Err(error) => return Err(error),
            };
            // Said once, until a client is taken again.
            if !std::mem::replace(&mut self.said_paused, true) {
                eprintln!("serve: accepting paused: {paused}");
            }
            self.accept_after = Some(now + ACCEPT_PAUSE);
            break;
        }
        Ok(())
    }

    /// A new client: its bridge, and its entry before a byte of it is
    /// relayed.
    fn admit(&mut self, client: TcpStream, peer: SocketAddr) -> io::Result<()> {
        client.set_nonblocking(true)?;
        // Frames are small and each is written whole: none waits for more.
        let _ = client.set_nodelay(true);
        let source = self.sources.as_mut().map(Sources::draw).transpose()?;
        let (bridge_stream, connected) = bridge_to(self.backend, source)?;
        let _ = bridge_stream.set_nodelay(true);
        let key = bridge_stream.local_addr()?;
        // R12 F1/F2 / R14 M3: the bridge is shared by the relay state
        // (`Open` then `Drain`) and the gate's Weak through one
        // `Arc<BridgeHandle>`; the gate also clones the handle's shared
        // EOF flag. The Weak never extends the bridge's life, and EOF is
        // published only after the final handle closes the fd.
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
                abort_deadlines: Vec::new(),
                framing: ClientFraming::new(),
                bridge_used: false,
                pending_reject: None,
                bridge_will_close: false,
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
            Connection::Upgrading(up) => self.upgrading_turn(up, client_ready, bridge_ready, now),
            Connection::Tail(tail) => self.tail(tail, now),
            Connection::Drain(drain) => self.drain(drain),
            Connection::Closing(closing) => {
                self.closing_turn(closing, client_ready, bridge_ready, now)
            }
            Connection::Rejecting(rejecting) => self.rejecting_turn(rejecting, client_ready, now),
        };
        if let Some(next) = next {
            self.connections.insert(id, next);
        }
    }

    /// One turn of an open connection, and what it became.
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
                // The bridge and its entry go. A parked framing refusal
                // (R5 P1-2) is delivered NOW, after every earlier response
                // byte: the ordered deferral point. Delivery is non-blocking
                // through the [`Connection::Rejecting`] state (R5 steer
                // Fix 2), never a synchronous poll loop that freezes the
                // single Relay thread for up to 500ms per client.
                let reject = open.pending_reject.take();
                if let Some(reject) = reject {
                    self.start_reject(open, &reject.raw, now)
                } else {
                    self.peers.remove(&open.key);
                    // R14 M3: drop the sole strong bridge handle;
                    // BridgeHandle::Drop closes the fd synchronously and
                    // publishes EOF only afterwards, before `ended` severs.
                    drop(open.bridge);
                    self.ended(open.client, &open.gate, now)
                }
            }
            Step::BackendBroken => {
                // R5 steer Fix 2: a broken backend must NOT deliver a parked
                // `pending_reject`. The earlier validated request already
                // reached tiny_http and the bridge faulted (the fail-closed
                // freeze can itself cause the bridge close); emitting the
                // deferred raw refusal here could interleave a synthetic 400
                // after a partial response, and the old blocking flush froze
                // the loop. Tear the client down with RST and sever its gate.
                // R13 F3 / R14 M3: bridge EOF is published only after the
                // final BridgeHandle drop closes the fd synchronously.
                self.peers.remove(&open.key);
                reset(open.client);
                drop(open.bridge);
                open.gate.sever();
                None
            }
            Step::RefuseNow(raw) => {
                // R5 P1-2: the framing guard rejected the first request and
                // no validated byte reached the bridge. Start the
                // non-blocking raw-refusal drain; `start_reject` removes the
                // peer entry and drops the bridge itself.
                self.start_reject(open, &raw, now)
            }
        }
    }

    /// R5 steer Fix 2: begin non-blocking delivery of a raw refusal literal
    /// for an [`Open`] leaving the Open state. The peer entry and bridge are
    /// always removed first. Exactly one non-blocking write is attempted:
    /// the whole literal written → the normal ordered close ([`Relay::ended`]
    /// → Tail); a partial write (the `Ok(0)` mapping covers WouldBlock) →
    /// [`Connection::Rejecting`] drains the suffix on later turns; a socket
    /// error or an already-expired stream deadline → reset + sever, no
    /// connection retained.
    fn start_reject(&mut self, open: Open, raw: &[u8], now: Instant) -> Option<Connection> {
        self.peers.remove(&open.key);
        // The stream deadline is Copy and the expiry verdict only reads it;
        // capture both before moving/dropping any `Open` field.
        let stream_deadline = open.deadline;
        let expired = open.expired(Clocks::now());
        // R13 F3 / R14 M3: drop the bridge handle; its Drop closes the fd
        // synchronously and publishes EOF only after that, preceding every
        // sever / `ended` path below.
        drop(open.bridge);
        if expired {
            reset(open.client);
            open.gate.sever();
            return None;
        }
        match send(&open.client, raw) {
            Ok(sent) if sent == raw.len() => self.ended(open.client, &open.gate, now),
            Ok(sent) => {
                // A short write (or `Ok(0)` for WouldBlock/Interrupted):
                // park the undelivered suffix and let `rejecting_turn` flush.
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
            Err(_) => {
                reset(open.client);
                open.gate.sever();
                None
            }
        }
    }

    /// One turn of a [`Connection::Rejecting`] drain. Both deadlines are
    /// checked against fresh clocks BEFORE any flush (R5 steer Fix 2); an
    /// expiry or flush error resets and severs; an empty backlog completes
    /// through [`Relay::ended`]; otherwise the state is reinserted.
    fn rejecting_turn(
        &mut self,
        mut rejecting: Rejecting,
        client_ready: bool,
        now: Instant,
    ) -> Option<Connection> {
        let expired = now >= rejecting.deadline
            || stream_window(rejecting.stream_deadline, Clocks::now()) == StreamWindow::Expired;
        if expired {
            reset(rejecting.client);
            rejecting.gate.sever();
            return None;
        }
        if client_ready
            && !rejecting.down.is_empty()
            && rejecting.down.flush(&rejecting.client).is_err()
        {
            reset(rejecting.client);
            rejecting.gate.sever();
            return None;
        }
        if rejecting.down.is_empty() {
            return self.ended(rejecting.client, &rejecting.gate, now);
        }
        Some(Connection::Rejecting(rejecting))
    }

    /// The client is gone, or is reset here: nothing more reaches it, and
    /// its bridge is drained until tiny_http ends it (module doc).
    ///
    /// R13 F3 / R14 M3 ordering invariant: the bridge write side is shut via
    /// [`shutdown_bridge_write`] (which publishes bridge EOF only on
    /// `Ok`/`NotConnected`) or the final `Arc<BridgeHandle>` is dropped
    /// (its [`BridgeHandle::drop`] closes the fd first and publishes EOF
    /// only afterwards), BEFORE the gate reaches Severed. A serve thread
    /// that observes `severed() == true` (or calls `ensure_bridge_eof`) can
    /// therefore release a lazy writer without racing an open bridge. A
    /// failed shutdown on a connected bridge routes to synchronous handle
    /// drop + peer removal instead of retaining an un-shut bridge in
    /// `Drain`.
    fn client_gone(&mut self, open: Open) -> Option<Connection> {
        reset(open.client);
        if open.bridge_link == BridgeLink::Connecting {
            // No byte went to tiny_http: it has no request of this client.
            self.peers.remove(&open.key);
            drop(open.bridge);
            open.gate.sever();
            return None;
        }
        if open.client_dir == ClientDirection::BridgeNotified
            || shutdown_bridge_write(open.bridge.stream(), &open.gate)
        {
            open.gate.sever();
            Some(Connection::Drain(Drain {
                bridge: open.bridge,
                key: open.key,
            }))
        } else {
            // R13 F3 / R14 M3: unexpected shutdown error — never hand an
            // un-shut bridge to the Drain state. Remove the peer entry (the
            // Drain poll would have done so), drop the bridge handle (fd
            // close + EOF publish in Drop order), and sever.
            self.peers.remove(&open.key);
            drop(open.bridge);
            open.gate.sever();
            None
        }
    }

    /// Nothing more is handed to `client`: its write side is closed, and
    /// it is read until it closes too.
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
        // A stopped door does not wait for a client to close; a drained one
        // keeps the linger (module doc).
        if matches!(self.stopping, Some(Stopping::Stop(_))) || tail.until <= now {
            return None;
        }
        match (&tail.client).read(&mut self.scratch) {
            Ok(0) => None,
            Ok(_) => Some(Connection::Tail(tail)),
            Err(error) if not_now(&error) => Some(Connection::Tail(tail)),
            Err(_) => None,
        }
    }

    fn drain(&mut self, drain: Drain) -> Option<Connection> {
        match drain.bridge.stream().read(&mut self.scratch) {
            Ok(read) if read > 0 => Some(Connection::Drain(drain)),
            Err(error) if not_now(&error) => Some(Connection::Drain(drain)),
            // tiny_http ended it (or it failed): its entry goes with it.
            Ok(_) | Err(_) => {
                self.peers.remove(&drain.key);
                None
            }
        }
    }

    // The ask/connection match is the single dispatch table for every
    // control path; the arms are intentionally exhaustive and flat.
    #[allow(clippy::too_many_lines)]
    fn asked(&mut self, id: u64, ask: Ask, now: Instant) {
        // Upgrade begins consume (or reinsert) the connection themselves and
        // answer the waiting handler on the begin/done oneshots EMBEDDED in
        // the ask (R5 P1-3: no id-keyed reply maps).
        if let Ask::BeginUpgrade { nonce, begin, done } = ask {
            self.begin_upgrade(id, &nonce, &begin, done);
            return;
        }
        // R4 terminal close likewise moves the connection to Closing itself
        // and acks the handler's embedded begin oneshot.
        if let Ask::BeginTerminalClose {
            sentinel,
            deadline,
            ack,
        } = ask
        {
            self.begin_terminal_close(id, &sentinel, deadline, &ack);
            return;
        }
        // One that is closed already was severed as it closed, and so is
        // one whose answer has ended.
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
                    // A second bounded stream on one connection: which of
                    // the two deadlines an answer's bytes fall under could
                    // not be told (module doc).
                    self.client_gone(open)
                }
            }
            (Ask::Abort, Connection::Open(open)) => self.client_gone(open),
            (Ask::Abort, Connection::Tail(tail)) => {
                reset(tail.client);
                None
            }
            // R5 steer Fix 2: an abort arriving while a raw refusal is still
            // draining resets the client and severs its gate immediately.
            (Ask::Abort, Connection::Rejecting(rejecting)) => {
                reset(rejecting.client);
                rejecting.gate.sever();
                None
            }
            (Ask::Finish(last), Connection::Open(open)) => self.finish(open, last, now),
            // R4 unconditional request deadline (WI-2), R5 P1-4 tokenized:
            // arm one `(token, until)` entry. An already-expired arm severs
            // immediately; otherwise push and cap the set by evicting the
            // latest deadline.
            (Ask::AbortAt { token, until }, Connection::Open(mut open)) => {
                if until <= Clocks::now().monotonic {
                    self.client_gone(open)
                } else {
                    open.abort_deadlines.push((token, until));
                    if open.abort_deadlines.len() > MAX_ABORT_DEADLINES
                        && let Some(pos) = open
                            .abort_deadlines
                            .iter()
                            .enumerate()
                            .max_by_key(|(_, (_, at))| *at)
                            .map(|(index, _)| index)
                    {
                        open.abort_deadlines.swap_remove(pos);
                    }
                    Some(Connection::Open(open))
                }
            }
            (Ask::ClearAbortAt { token }, Connection::Open(mut open)) => {
                open.abort_deadlines.retain(|(armed, _)| *armed != token);
                Some(Connection::Open(open))
            }
            // A deadline bound while the ordered upgrade handoff is in flight
            // still governs the Upgrading pump: record it and acknowledge the
            // Bound wait (the attach thread normally binds before BeginUpgrade).
            (Ask::Bound(deadline), Connection::Upgrading(mut up)) => {
                if up.open.deadline == StreamDeadline::Unbounded {
                    up.open.deadline = deadline;
                    up.open.gate.reach(Reached::Bound);
                }
                Some(Connection::Upgrading(up))
            }
            // R4 unconditional deadline may also be armed around a body read
            // that races the upgrade handoff; the Upgrading pump and expire
            // sweep honour the token set.
            (Ask::AbortAt { token, until }, Connection::Upgrading(mut up)) => {
                if until <= Clocks::now().monotonic {
                    self.upgrade_fail(up, UpgradeRefused::Severed)
                } else {
                    up.open.abort_deadlines.push((token, until));
                    if up.open.abort_deadlines.len() > MAX_ABORT_DEADLINES
                        && let Some(pos) = up
                            .open
                            .abort_deadlines
                            .iter()
                            .enumerate()
                            .max_by_key(|(_, (_, at))| *at)
                            .map(|(index, _)| index)
                    {
                        up.open.abort_deadlines.swap_remove(pos);
                    }
                    Some(Connection::Upgrading(up))
                }
            }
            (Ask::ClearAbortAt { token }, Connection::Upgrading(mut up)) => {
                up.open.abort_deadlines.retain(|(armed, _)| *armed != token);
                Some(Connection::Upgrading(up))
            }
            // An abort during the handoff tears it down as severed: reset the
            // real client and refuse the waiting upgrade caller.
            (Ask::Abort, Connection::Upgrading(up)) => {
                self.upgrade_fail(up, UpgradeRefused::Severed)
            }
            // Finish has no meaning for an upgrading attach; leave the
            // handoff to its scan/grant/timeout path.
            (Ask::Finish(_), Connection::Upgrading(up)) => Some(Connection::Upgrading(up)),
            // Tail/Drain/Closing/Rejecting connections are left untouched by
            // these asks (an `Ask::Abort` against Rejecting has its own arm
            // above); the BeginUpgrade/BeginTerminalClose arms are unreachable
            // here (their early branches in `asked` handle them) but keep the
            // match exhaustive.
            (
                Ask::Bound(_) | Ask::Finish(_) | Ask::AbortAt { .. } | Ask::ClearAbortAt { .. },
                connection @ Connection::Tail(_),
            )
            | (
                _,
                connection @ (Connection::Drain(_)
                | Connection::Closing(_)
                | Connection::Rejecting(_)),
            )
            | (Ask::BeginUpgrade { .. } | Ask::BeginTerminalClose { .. }, connection) => {
                Some(connection)
            }
        };
        if let Some(next) = next {
            self.connections.insert(id, next);
        }
    }

    /// Process an [`Ask::BeginUpgrade`] carrying its embedded reply channels
    /// (R5 P1-3): validate the door state and move the [`Connection::Open`]
    /// into [`Connection::Upgrading`], acking the handler's begin channel.
    /// On refusal the connection is reinserted unchanged and the reason is
    /// sent on the begin channel; the final outcome sender is dropped.
    /// `nonce` is the fresh grant nonce the handler embeds in its
    /// `X-Spawn-Upgrade-Grant` response header.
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
            // Draining or stopping: no new long-lived session.
            Some(UpgradeRefused::Draining)
        } else {
            match &connection {
                Connection::Open(open) if !open.gate.severed() => None,
                Connection::Open(_)
                | Connection::Tail(_)
                | Connection::Drain(_)
                | Connection::Closing(_)
                | Connection::Rejecting(_)
                | Connection::Upgrading(_) => Some(UpgradeRefused::Severed),
            }
        };
        if let Some(reason) = reason {
            self.connections.insert(id, connection);
            let _ = begin_tx.send(Err(reason));
            // `done_tx` drops here: the caller never waits on the done
            // receiver after a failed begin.
            return;
        }
        let Connection::Open(open) = connection else {
            unreachable!("the reason match accepted only a healthy Open");
        };
        let up = Upgrading {
            open,
            filter: UpgradeGrantFilter::new(nonce),
            done: done_tx,
            started: Instant::now(),
        };
        self.connections.insert(id, Connection::Upgrading(up));
        let _ = begin_tx.send(Ok(()));
    }

    /// Process an [`Ask::BeginTerminalClose`] carrying its embedded ack
    /// channel (R4 WI-2, R5 P1-3): validate the door state, perform the
    /// immediate ordered teardown (peer entry removal, freeze/drop
    /// client→bridge bytes, bridge write shutdown), move the
    /// [`Connection::Open`] into [`Connection::Closing`] with the sentinel
    /// filter and deadline, and ack the handler's begin oneshot. On any
    /// refusal the connection is reinserted unchanged and `Err(())` is sent.
    fn begin_terminal_close(
        &mut self,
        id: u64,
        sentinel: &str,
        deadline: Instant,
        ack_tx: &mpsc::Sender<Result<(), ()>>,
    ) {
        let Some(connection) = self.connections.remove(&id) else {
            let _ = ack_tx.send(Err(()));
            return;
        };
        let Connection::Open(mut open) = connection else {
            self.connections.insert(id, connection);
            let _ = ack_tx.send(Err(()));
            return;
        };
        if open.gate.severed() {
            self.connections.insert(id, Connection::Open(open));
            let _ = ack_tx.send(Err(()));
            return;
        }
        // Immediate ordered teardown, all before the ack so the handler's
        // raw writer starts only once the relay is in Closing.
        // 1. The peer table entry goes now: a late request parsed on this
        //    bridge (e.g. a pipelined second request) no longer maps to a
        //    live client and the receive loop answers it through the 403
        //    door rather than admitting it.
        self.peers.remove(&open.key);
        // 2. Freeze client→bridge: drop relayed-but-unwritten upstream bytes
        //    (a pipelined request body / second request) and tell tiny_http
        //    the client's write side ended, which unblocks a lazy body read
        //    (CL > 1024 EqualReader or chunked) with EOF.
        if open.client_dir == ClientDirection::Open {
            open.client_dir = ClientDirection::Ended;
        }
        open.up = Pending::default();
        // R13 F3: the bridge write shutdown must be CONFIRMED before the
        // connection enters Closing and the handler is acked. A failed
        // shutdown routes through the full `client_gone` teardown (which
        // synchronously closes and marks the bridge) and answers the begin
        // with `Err(())`; the handler then takes its own error path.
        if open.client_dir != ClientDirection::BridgeNotified
            && !shutdown_bridge_write(open.bridge.stream(), &open.gate)
        {
            let _ = self.client_gone(open);
            let _ = ack_tx.send(Err(()));
            return;
        }
        open.client_dir = ClientDirection::BridgeNotified;
        // The tokenized request deadlines are superseded by the terminal
        // exchange's own deadline.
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

    /// One turn of a terminal raw-JSON close (R4 WI-2). Flush filtered
    /// response bytes to the client with a fresh deadline check before every
    /// write; read the bridge through [`SentinelFilter`] only while the marker
    /// is pending and nothing is queued; once the marker is stripped and all
    /// filtered bytes are flushed, move the bridge to [`Connection::Drain`]
    /// (mirroring [`Relay::finish`]) and close the client cleanly in order
    /// via [`Relay::ended`]. Any deadline expiry or socket fault resets the
    /// client through [`Relay::client_gone`].
    fn closing_turn(
        &mut self,
        mut closing: Closing,
        _client_ready: bool,
        bridge_ready: bool,
        _now: Instant,
    ) -> Option<Connection> {
        // R5 P1-7 deadline verdict lives in the free function
        // `closing_deadline_passed` so its temporary borrow of `closing`
        // ends before the interleaved mutable field borrows below.

        // Flush queued filtered bytes to the client first: strict byte order.
        if !closing.open.down.is_empty()
            && (closing_deadline_passed(&closing)
                || closing.open.down.flush(&closing.open.client).is_err())
        {
            return self.client_gone(closing.open);
        }
        // Read more bridge bytes only with nothing queued and until the
        // sentinel has been consumed.
        if closing.open.down.is_empty() && !closing.filter.complete() && bridge_ready {
            match closing.open.bridge.stream().read(&mut self.scratch) {
                Ok(0) => {
                    // tiny_http ended the bridge before the marker arrived:
                    // the terminal response is incomplete on the wire.
                    return self.client_gone(closing.open);
                }
                Err(error) if not_now(&error) => {}
                Err(_) => return self.client_gone(closing.open),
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
        // Flush the tail a partial direct write left, with a fresh deadline
        // verdict immediately before the write.
        if !closing.open.down.is_empty()
            && (closing_deadline_passed(&closing)
                || closing.open.down.flush(&closing.open.client).is_err())
        {
            return self.client_gone(closing.open);
        }
        // Marker consumed and every filtered byte handed to the client:
        // drain the bridge (tiny_http's writer drop / EOF) under a fresh id
        // and close the real client in order (write shutdown + LINGER tail).
        if closing.filter.complete() && closing.open.down.is_empty() {
            if closing.open.client_dir != ClientDirection::BridgeNotified
                && !shutdown_bridge_write(closing.open.bridge.stream(), &closing.open.gate)
            {
                // R13 F3 / R14 M3: the write shutdown failed with an
                // unexpected error. Drop the bridge handle synchronously
                // (BridgeHandle::Drop closes the fd first and publishes EOF
                // only afterwards) and end the real client in order; never
                // hand an un-shut bridge to the Drain state.
                drop(closing.open.bridge);
                return self.ended(
                    closing.open.client,
                    &closing.open.gate,
                    Clocks::now().monotonic,
                );
            }
            closing.open.client_dir = ClientDirection::BridgeNotified;
            let drained = self.id();
            self.connections.insert(
                drained,
                Connection::Drain(Drain {
                    bridge: closing.open.bridge,
                    key: closing.open.key,
                }),
            );
            return self.ended(
                closing.open.client,
                &closing.open.gate,
                Clocks::now().monotonic,
            );
        }
        // Hard outer bound for the terminal exchange (the expire sweep is
        // the backstop when poll has no ready source).
        if closing_deadline_passed(&closing) {
            return self.client_gone(closing.open);
        }
        Some(Connection::Closing(closing))
    }

    /// One turn of an ordered upgrade handoff, driven by the relay's turn
    /// clock. Production turns read the real clock at every verdict via
    /// [`Clocks::now`]; tests inject a scripted clock through
    /// [`Relay::upgrading_turn_with_clock`] to place the 10 s handshake
    /// deadline exactly at the pre-send or pre-grant verdict.
    fn upgrading_turn(
        &mut self,
        up: Upgrading,
        client_ready: bool,
        bridge_ready: bool,
        _now: Instant,
    ) -> Option<Connection> {
        self.upgrading_turn_with_clock(up, client_ready, bridge_ready, &mut Clocks::now)
    }

    /// Clock-injectable body of [`Relay::upgrading_turn`]. Every handshake
    /// budget verdict and every deadline read goes through `clock` (R8 P2-1):
    /// the entry guard, the pre-send verdict after the bridge filter, the
    /// post-read re-check, the pre-grant verdict and the fallback expiry.
    fn upgrading_turn_with_clock(
        &mut self,
        mut up: Upgrading,
        client_ready: bool,
        bridge_ready: bool,
        clock: &mut impl FnMut() -> Clocks,
    ) -> Option<Connection> {
        // R9 P2-2: every checkpoint uses the unified verdict. At entry the
        // 10 s handshake budget (-> Missing) or any governing deadline
        // (-> Severed) may already have elapsed; refuse before any filtered
        // byte is written.
        if let Some(reason) = up.expired_reason(clock()) {
            return self.upgrade_fail(up, reason);
        }
        // Flush queued `101` bytes to the client before waiting/read. R9
        // P2-2: the unified deadline verdict is sampled afresh immediately
        // before the flush, INSIDE the non-empty-tail guard, so a handshake
        // expiry landing between the turn entry and this write refuses
        // `Missing` and writes ZERO tail bytes (the old combined guard only
        // sampled `any_deadline_expired` and could flush a partial 101).
        if !up.open.down.is_empty() {
            if let Some(reason) = up.expired_reason(clock()) {
                return self.upgrade_fail(up, reason);
            }
            if up.open.down.flush(&up.open.client).is_err() {
                return self.upgrade_fail(up, UpgradeRefused::Severed);
            }
        }
        // With a client-ready wake (POLLIN data/FIN/HUP, or POLLOUT while a
        // filtered tail is queued — the wait mask is OUT|IN in that case,
        // R4 P2-1), probe the socket error first, then drain the client in a
        // bounded chunk loop: every byte joins the frozen `up` tail, and the
        // loop stops on WouldBlock so the outer `poll` blocks again instead
        // of spinning one byte per syscall. The drain runs even while queued
        // `101` bytes wait for the client, so a clean FIN arriving during a
        // write-blocked tail is observed in the same turn. A clean EOF (even
        // after buffered bytes), any other read error, or more than
        // MAX_UPGRADE_TAIL bytes refuses the handoff fail-closed.
        if client_ready {
            match sockopt::socket_error(&up.open.client) {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => {
                    return self.upgrade_fail(up, UpgradeRefused::Severed);
                }
            }
            loop {
                // Read one byte past the remaining cap (bounded by the
                // scratch size) so an over-cap pipeline is observable and
                // fails closed instead of being truncated silently.
                let want = (MAX_UPGRADE_TAIL.saturating_sub(up.open.up.pending()) + 1)
                    .min(self.scratch.len());
                match up.open.client.read(&mut self.scratch[..want]) {
                    Ok(0) => {
                        // Clean FIN: detected immediately, including after
                        // the pipelined bytes already drained into `up`.
                        return self.upgrade_fail(up, UpgradeRefused::Severed);
                    }
                    Ok(n) if up.open.up.pending().saturating_add(n) > MAX_UPGRADE_TAIL => {
                        return self.upgrade_fail(up, UpgradeRefused::Severed);
                    }
                    Ok(n) => {
                        up.open.up.keep(&self.scratch[..n]);
                    }
                    Err(error) if not_now(&error) => break,
                    Err(_) => return self.upgrade_fail(up, UpgradeRefused::Severed),
                }
            }
        }
        // Read bridge output only with nothing queued to the client, keeping
        // the byte order strict (same discipline as `Open::turn`).
        if up.open.down.is_empty() && bridge_ready {
            match up.open.bridge.stream().read(&mut self.scratch) {
                Ok(0) => {
                    // tiny_http ended the bridge before the filtered 101
                    // completed: the upgrade never happened on the wire.
                    return self.upgrade_fail(up, UpgradeRefused::Missing);
                }
                Ok(read) => {
                    let chunk = &self.scratch[..read];
                    // Only the filtered bytes (grant line stripped) are ever
                    // written to the real client or held for a partial write.
                    let filtered = up.filter.feed(chunk);
                    // R9 P2-2: one unified fresh verdict immediately before
                    // the direct client write — handshake timeout is Missing,
                    // any tokenized/stream deadline is Severed.
                    if let Some(reason) = up.expired_reason(clock()) {
                        return self.upgrade_fail(up, reason);
                    }
                    match send(&up.open.client, &filtered) {
                        Ok(sent) => up.open.down.keep(&filtered[sent..]),
                        Err(_) => return self.upgrade_fail(up, UpgradeRefused::Severed),
                    }
                }
                Err(error) if not_now(&error) => {}
                Err(_) => return self.upgrade_fail(up, UpgradeRefused::Missing),
            }
        }
        // R9 P2-2: flush the tail a partial direct write left. The unified
        // verdict is sampled immediately before the flush inside the
        // non-empty-tail guard, so a handshake expiry during the bridge
        // read/filter/send above refuses Missing without writing the tail.
        if !up.open.down.is_empty() {
            if let Some(reason) = up.expired_reason(clock()) {
                return self.upgrade_fail(up, reason);
            }
            if up.open.down.flush(&up.open.client).is_err() {
                return self.upgrade_fail(up, UpgradeRefused::Severed);
            }
        }
        // R9 P2-2: final unified verdict immediately before the grant — never
        // grant the lease if the handshake budget or any governing deadline
        // fired while the filtered block was completing/flushing.
        if let Some(reason) = up.expired_reason(clock()) {
            return self.upgrade_fail(up, reason);
        }
        // Grant once the filter has passed the whole header block (grant
        // line stripped, empty line forwarded) and every filtered byte is
        // flushed to the client.
        if up.filter.complete() && up.open.down.is_empty() {
            return self.upgrade_grant(up);
        }
        // R9 P2-2: post-grant-condition fallback backstop for a deadline
        // that elapsed after the pre-grant verdict but while the grant
        // conditions were not yet met this turn.
        if let Some(reason) = up.expired_reason(clock()) {
            return self.upgrade_fail(up, reason);
        }
        Some(Connection::Upgrading(up))
    }

    /// Complete the handoff: close the relay's bridge write side so the
    /// handler's drained `upgraded` stream reaches EOF after the bytes
    /// tiny_http's BufReader and the bridge kernel hold, drop the bridge
    /// end, remove the peer entry, and send the lease (real client socket +
    /// frozen client→bridge tail). A failed send means the caller timed out
    /// or cancelled: reset the client with SO_LINGER=0 immediately.
    fn upgrade_grant(&mut self, up: Upgrading) -> Option<Connection> {
        // R13 F3 / R14 M3: take the bridge handle and gate out of the Open
        // before the lease handoff. A best-effort write shutdown emits the
        // graceful FIN; then dropping the sole strong `BridgeHandle` runs
        // its Drop — synchronous fd close FIRST, shared EOF flag store
        // ONLY AFTER.
        let Open {
            client,
            up: pending_up,
            bridge,
            key,
            ..
        } = up.open;
        let _ = bridge.stream().shutdown(Shutdown::Write);
        drop(bridge);
        // The `Open.gate` Arc is dropped with the un-named remainder of the
        // partial destructuring; the SAME `Arc<Gate>` stays alive through the
        // PeerTable's `TransportAbort` (inserted at `admit`), and the EOF flag
        // it shares with the dropped handle is now published by
        // `BridgeHandle::drop` after the fd close.
        self.peers.remove(&key);
        let trailing = pending_up.bytes[pending_up.sent..].to_vec();
        let lease = UpgradeLease { client, trailing };
        match up.done.send(UpgradeOutcome::Granted(lease)) {
            Err(mpsc::SendError(UpgradeOutcome::Granted(lease))) => {
                reset(lease.client);
                None
            }
            Ok(()) | Err(mpsc::SendError(_)) => None,
        }
    }

    /// Abort an in-flight handoff: reset the real client (it may have
    /// received part of the `101`), sever its gate, drop the bridge and
    /// peer entry, and tell the handler the refusal reason.
    fn upgrade_fail(&mut self, up: Upgrading, reason: UpgradeRefused) -> Option<Connection> {
        reset(up.open.client);
        // R13 F3 / R14 M3: drop the bridge handle; its Drop closes the fd
        // synchronously and publishes EOF only afterwards, BEFORE the gate
        // sever.
        drop(up.open.bridge);
        up.open.gate.sever();
        self.peers.remove(&up.open.key);
        let _ = up.done.send(UpgradeOutcome::Refused(reason));
        None
    }

    /// [`TransportAbort::finish`]: the answer ends here. `last` is handed
    /// over and the client closed in order only when nothing of the answer
    /// is still on its way to it (none waiting here, none unread on the
    /// bridge) and it takes `last` whole at once; otherwise it is reset.
    /// Either way the bridge is only drained from here on.
    fn finish(&mut self, mut open: Open, last: &[u8], now: Instant) -> Option<Connection> {
        let in_order = open.bridge_link == BridgeLink::Connected
            && open.down.is_empty()
            && !unread(open.bridge.stream(), &mut self.scratch)
            && matches!(send(&open.client, last), Ok(sent) if sent == last.len());
        if !in_order {
            return self.client_gone(open);
        }
        if open.client_dir != ClientDirection::BridgeNotified
            && !shutdown_bridge_write(open.bridge.stream(), &open.gate)
        {
            // R13 F3 / R14 M3: unexpected shutdown failure — remove the peer
            // entry, drop the bridge handle (fd close + EOF publish in Drop
            // order), then close/sever the client in order. Never enter
            // Drain with an un-shut bridge.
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

    /// Give up on what has had its time: a client read past its linger,
    /// and one whose stream's deadline has passed with bytes of it still
    /// waiting here (one with none is reset by the first that come).
    fn expire(&mut self, now: Instant) {
        let late: Vec<u64> = self
            .connections
            .iter()
            .filter(|(_, connection)| match connection {
                // R4 unconditional deadline fires even with empty `down`;
                // R5 P1-4 checks the earliest tokenized deadline. A parked
                // refusal on an Open is delivered at BackendEnded into the
                // Rejecting state, whose own deadline this sweep reaps.
                Connection::Open(open) => {
                    open.earliest_abort_at().is_some_and(|at| now >= at)
                        || (!open.down.is_empty() && open.expired(Clocks::now()))
                }
                Connection::Upgrading(up) => {
                    up.open.earliest_abort_at().is_some_and(|at| now >= at)
                        || up.open.expired(Clocks::now())
                        || now.saturating_duration_since(up.started) >= UPGRADE_HANDSHAKE_TIMEOUT
                }
                Connection::Tail(tail) => tail.until <= now,
                // The terminal close's hard deadline is enforced unconditionally
                // here even if no poll source fired; R5 P1-7 also honours the
                // carried stream deadline.
                Connection::Closing(closing) => {
                    closing.deadline <= now || closing.open.expired(Clocks::now())
                }
                // R5 steer Fix 2: the non-blocking refusal drain is reaped at
                // its own 500ms deadline or the carried stream deadline.
                Connection::Rejecting(rejecting) => {
                    rejecting.deadline <= now
                        || stream_window(rejecting.stream_deadline, Clocks::now())
                            == StreamWindow::Expired
                }
                Connection::Drain(_) => false,
            })
            .map(|(&id, _)| id)
            .collect();
        for id in late {
            let next = match self.connections.remove(&id) {
                Some(Connection::Open(open)) => self.client_gone(open),
                Some(Connection::Upgrading(up)) => {
                    // R9 P2-2: the expire sweep may reap an Upgrading solely
                    // because the 10 s handshake budget elapsed; that is a
                    // Missing handoff (grant never happened), not a Severed
                    // gate. Any other deadline keeps the historical Severed.
                    let reason = up
                        .expired_reason(Clocks::now())
                        .unwrap_or(UpgradeRefused::Severed);
                    self.upgrade_fail(up, reason);
                    None
                }
                Some(Connection::Closing(closing)) => self.client_gone(closing.open),
                Some(Connection::Rejecting(rejecting)) => {
                    reset(rejecting.client);
                    rejecting.gate.sever();
                    None
                }
                Some(Connection::Tail(_)) | None => None,
                Some(drain @ Connection::Drain(_)) => Some(drain),
            };
            if let Some(next) = next {
                self.connections.insert(id, next);
            }
        }
    }
}

/// Whether `bridge` holds bytes tiny_http wrote that were not read yet,
/// read here and dropped if so. One that cannot be read counts as holding
/// some: what it held cannot be told.
fn unread(mut bridge: &TcpStream, scratch: &mut [u8]) -> bool {
    match bridge.read(scratch) {
        // tiny_http ended its side with nothing left.
        Ok(0) => false,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
        Ok(_) | Err(_) => true,
    }
}

/// Whether `error` says the process is out of file descriptors or memory.
fn exhausted(error: &io::Error) -> bool {
    matches!(
        Errno::from_io_error(error),
        Some(Errno::MFILE | Errno::NFILE | Errno::NOBUFS | Errno::NOMEM)
    )
}

/// A socket that does not wait, closed on exec as std's are.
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

/// A socket that does not wait, closed on exec as std's are (in three
/// calls where the kernel has no flags for it, as std does there).
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn socket() -> io::Result<OwnedFd> {
    use rustix::net::{AddressFamily, SocketType};
    let socket = rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::CLOEXEC)?;
    rustix::io::ioctl_fionbio(&socket, true)?;
    Ok(socket)
}

/// A connection to tiny_http from `source` (the kernel's choice without
/// one) that the loop does not wait for, and whether it is made already.
fn bridge_to(backend: SocketAddr, source: Option<Ipv4Addr>) -> io::Result<(TcpStream, bool)> {
    let socket = socket()?;
    if let Some(source) = source {
        rustix::net::bind(&socket, &SocketAddrV4::new(source, 0))?;
    }
    let connected = match rustix::net::connect(&socket, &backend) {
        Ok(()) => true,
        Err(Errno::INPROGRESS) => false,
        Err(error) => return Err(error.into()),
    };
    Ok((TcpStream::from(socket), connected))
}

#[cfg(test)]
mod tests;
