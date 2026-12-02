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
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, mpsc};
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

/// Where one client has got to, for the handlers that wait for it. Set by
/// the loop alone, and only ever forwards.
struct Gate {
    reached: Mutex<Reached>,
    changed: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            reached: Mutex::new(Reached::Relayed),
            changed: Condvar::new(),
        }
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

/// What a handler asks the loop to do with its client.
#[derive(Debug, Clone, PartialEq)]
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
    /// the begin on the registered begin channel and then drives the ordered
    /// `Upgrading` state until the lease is granted or refused.
    BeginUpgrade { nonce: String },
    /// Arm an unconditional request-exchange deadline (R4 WI-2): it fires
    /// [`Step::ClientGone`] / `client_gone` even when no response bytes are
    /// queued and no stream deadline is bound, so a stalled request body can
    /// never pin the connection. The handler arms it around a bounded body
    /// read and clears it once the whole body arrived.
    AbortAt(Instant),
    /// Disarm a previously armed [`Ask::AbortAt`] (the body was read whole).
    ClearAbortAt,
    /// Begin a terminal raw-JSON close (R4 WI-2): the handler writes a
    /// terminal `Connection: close` response whose final 45-byte sentinel
    /// (`\0spawn-close:<32 hex>`) the relay's [`SentinelFilter`] strips.
    /// The relay immediately removes the peer entry and freezes/shuts the
    /// client→bridge direction (so pipelined bytes can never be attributed
    /// to this client and tiny_http body readers see EOF), then pumps the
    /// response through [`Connection::Closing`] and closes the client in
    /// order once the sentinel is fully streamed. The begin ack is
    /// `Ok(())` on the registered terminal-reply channel.
    BeginTerminalClose { sentinel: String, deadline: Instant },
}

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
    /// Oneshot reply senders for the immediate begin ack of pending
    /// [`Ask::BeginUpgrade`] handoffs, keyed by connection id. Registered
    /// before the ask is pushed and taken by the relay when it transitions
    /// the connection to [`Connection::Upgrading`] (or refuses it).
    begin_replies: Mutex<HashMap<u64, mpsc::Sender<Result<(), UpgradeRefused>>>>,
    /// Final outcome senders for pending upgrade handoffs, keyed by
    /// connection id. On a successful begin the sender moves into the
    /// [`Upgrading`] state; on an immediate refusal the relay drops it.
    upgrade_replies: Mutex<HashMap<u64, mpsc::Sender<UpgradeOutcome>>>,
    /// Oneshot ack senders for pending [`Ask::BeginTerminalClose`]
    /// transitions, keyed by connection id. Registered before the ask is
    /// pushed and taken by the relay when it moves the connection into
    /// [`Connection::Closing`] (`Ok(())`) or drops the sender on a missing /
    /// non-Open connection (the handler treats a disconnected ack as "the
    /// connection is already gone" and drops its request).
    terminal_replies: Mutex<HashMap<u64, mpsc::Sender<Result<(), ()>>>>,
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

    fn register_begin_reply(&self, connection: u64, tx: mpsc::Sender<Result<(), UpgradeRefused>>) {
        self.begin_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(connection, tx);
    }

    fn remove_begin_reply(&self, connection: u64) {
        self.begin_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&connection);
    }

    fn register_upgrade_reply(&self, connection: u64, tx: mpsc::Sender<UpgradeOutcome>) {
        self.upgrade_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(connection, tx);
    }

    fn remove_upgrade_reply(&self, connection: u64) {
        self.upgrade_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&connection);
    }

    fn register_terminal_reply(&self, connection: u64, tx: mpsc::Sender<Result<(), ()>>) {
        self.terminal_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(connection, tx);
    }

    fn remove_terminal_reply(&self, connection: u64) {
        self.terminal_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&connection);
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

    /// Arm an unconditional deadline at `until` for this connection's whole
    /// request exchange (R4 WI-2). Unlike [`TransportAbort::bound`] this is
    /// independent of the SSE stream deadline and fires even with no response
    /// bytes queued: the relay severs the client (and shuts the bridge write
    /// side, unblocking a body read in tiny_http) at or after `until`.
    /// Fire-and-forget: the deadline is in the future and the caller does not
    /// wait for a gate transition. Pair every arm with
    /// [`TransportAbort::clear_abort_at`] once the bounded body read completes.
    pub(super) fn abort_at(&self, until: Instant) {
        if self.gate.severed() {
            return;
        }
        self.door.ask(self.connection, Ask::AbortAt(until));
    }

    /// Disarm a deadline previously armed with [`TransportAbort::abort_at`]
    /// (the request body was read whole). Fire-and-forget.
    pub(super) fn clear_abort_at(&self) {
        if self.gate.severed() {
            return;
        }
        self.door.ask(self.connection, Ask::ClearAbortAt);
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
        let (tx, rx) = mpsc::channel::<Result<(), ()>>();
        self.door.register_terminal_reply(self.connection, tx);
        self.door.ask(
            self.connection,
            Ask::BeginTerminalClose {
                sentinel: sentinel.clone(),
                deadline,
            },
        );
        match rx.recv_timeout(ASK_WAIT) {
            Ok(Ok(())) => Some(sentinel),
            // The relay rejected the terminal close (e.g. the connection was
            // already gone) or its reply channel was dropped: same outcome —
            // the caller must not write.
            Ok(Err(())) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.door.remove_terminal_reply(self.connection);
                None
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.door.remove_terminal_reply(self.connection);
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
        self.door.register_begin_reply(self.connection, begin_tx);
        self.door.register_upgrade_reply(self.connection, done_tx);
        self.door.ask(
            self.connection,
            Ask::BeginUpgrade {
                nonce: nonce.clone(),
            },
        );
        match begin_rx.recv_timeout(ASK_WAIT) {
            Ok(Ok(())) => Ok((nonce, done_rx)),
            Ok(Err(reason)) => {
                self.door.remove_begin_reply(self.connection);
                self.door.remove_upgrade_reply(self.connection);
                Err(reason)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.door.remove_begin_reply(self.connection);
                self.door.remove_upgrade_reply(self.connection);
                eprintln!(
                    "serve: transport did not begin upgrade for connection {} within {ASK_WAIT:?}",
                    self.connection
                );
                Err(UpgradeRefused::Missing)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.door.remove_begin_reply(self.connection);
                self.door.remove_upgrade_reply(self.connection);
                Err(UpgradeRefused::Missing)
            }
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

/// Who a request came from: the client's own address, and its connection.
#[derive(Clone)]
pub(super) struct Client {
    pub(super) peer: SocketAddr,
    pub(super) abort: TransportAbort,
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
            begin_replies: Mutex::new(HashMap::new()),
            upgrade_replies: Mutex::new(HashMap::new()),
            terminal_replies: Mutex::new(HashMap::new()),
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

/// A client relayed both ways.
struct Open {
    client: TcpStream,
    bridge: TcpStream,
    /// The bridge's own address: the client's key in the [`PeerTable`].
    key: SocketAddr,
    gate: Arc<Gate>,
    /// Whether the bridge's connect has ended well.
    connected: bool,
    /// From the client, not yet taken by tiny_http.
    up: Pending,
    /// From tiny_http, not yet taken by the client.
    down: Pending,
    /// The client sent its end, or nothing more is taken from it.
    client_ended: bool,
    /// And tiny_http was told so.
    bridge_told: bool,
    /// The deadline of the stream it carries ([`TransportAbort::bound`]);
    /// none for every other answer.
    deadline: StreamDeadline,
    /// Unconditional request-exchange deadline armed by
    /// [`TransportAbort::abort_at`] (R4 WI-2). Independent of `deadline`:
    /// fires even when `down` is empty, so a stalled request body cannot
    /// pin the connection. Cleared once the bounded body read completes or
    /// when the connection enters [`Connection::Closing`].
    abort_at: Option<Instant>,
}

/// What a turn made of an [`Open`] connection.
enum Step {
    Keep,
    /// The client is gone, or is to be reset.
    ClientGone,
    /// tiny_http ended its side: every request there is answered.
    BackendEnded,
    /// The bridge failed.
    BackendBroken,
}

impl Open {
    fn interest(&self) -> (PollFlags, PollFlags) {
        if !self.connected {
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
        } else if !self.client_ended {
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
        // the poll loop must wake to sever a stalled request body.
        match (stream, self.abort_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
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
        if !self.connected {
            if !bridge_ready {
                return Step::Keep;
            }
            if !matches!(sockopt::socket_error(&self.bridge), Ok(Ok(()))) {
                return Step::BackendBroken;
            }
            self.connected = true;
            return Step::Keep;
        }
        // R4 unconditional deadline: fires with empty `down` too, so a
        // stalled request body (or a stalled response exchange) cannot pin
        // the connection. Fresh clock read; the expire sweep is the
        // backstop when poll does not wake exactly here.
        if self.abort_at.is_some_and(|at| clock().monotonic >= at) {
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
            match (&self.bridge).read(scratch) {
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
        if !self.up.is_empty() && self.up.flush(&self.bridge).is_err() {
            return Step::BackendBroken;
        }
        if self.up.is_empty() && !self.client_ended && client_ready {
            match (&self.client).read(scratch) {
                Ok(0) => self.client_ended = true,
                Ok(read) => match send(&self.bridge, &scratch[..read]) {
                    Ok(sent) => self.up.keep(&scratch[sent..read]),
                    Err(_) => return Step::BackendBroken,
                },
                Err(error) if not_now(&error) => {}
                Err(_) => return Step::ClientGone,
            }
        }
        if self.client_ended && self.up.is_empty() && !self.bridge_told {
            let _ = self.bridge.shutdown(Shutdown::Write);
            self.bridge_told = true;
        }
        Step::Keep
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
    bridge: TcpStream,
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

/// One connection, as far as it has got.
enum Connection {
    Open(Open),
    Upgrading(Upgrading),
    Tail(Tail),
    Drain(Drain),
    Closing(Closing),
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
    /// nobody waits for it, and no request finds a client here.
    fn drop(&mut self) {
        self.peers.clear();
        for connection in self.connections.values() {
            match connection {
                Connection::Open(open) => open.gate.sever(),
                Connection::Upgrading(up) => {
                    up.open.gate.sever();
                    // The handler waits on `done`; dropping the sender makes
                    // its recv fail and the thread exit.
                }
                Connection::Closing(closing) => closing.open.gate.sever(),
                Connection::Tail(_) | Connection::Drain(_) => {}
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
                open.client_ended = true;
            }
            self.turn(id, false, false, now);
        }
    }

    /// Wait for a socket that can go on, a wake-up or the next deadline.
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
                    connecting += usize::from(!open.connected);
                    // Woken at a stream's deadline, or at once past it:
                    // one with bytes still waiting here is reset then
                    // (`expire`), not when its client next reads.
                    if let Some(at) = open.wake_at(clocks) {
                        sooner(at);
                    }
                    let (client, bridge) = open.interest();
                    if !client.is_empty() {
                        sources.push(Source::Client(id));
                        fds.push(PollFd::new(&open.client, client));
                    }
                    if !bridge.is_empty() {
                        sources.push(Source::Bridge(id));
                        fds.push(PollFd::new(&open.bridge, bridge));
                    }
                }
                Connection::Upgrading(up) => {
                    // The deadline of the carried stream and the handshake
                    // safety bound both wake the loop.
                    if let Some(at) = up.open.wake_at(clocks) {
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
                        fds.push(PollFd::new(&up.open.bridge, PollFlags::IN));
                    }
                }
                Connection::Closing(closing) => {
                    // The terminal exchange has its own hard deadline in
                    // addition to any (cleared) request deadline.
                    if let Some(at) = closing.open.wake_at(clocks) {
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
                        fds.push(PollFd::new(&closing.open.bridge, PollFlags::IN));
                    }
                }
                Connection::Tail(tail) => {
                    sooner(tail.until);
                    sources.push(Source::Client(id));
                    fds.push(PollFd::new(&tail.client, PollFlags::IN));
                }
                Connection::Drain(drain) => {
                    sources.push(Source::Bridge(id));
                    fds.push(PollFd::new(&drain.bridge, PollFlags::IN));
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
        let (bridge, connected) = bridge_to(self.backend, source)?;
        let _ = bridge.set_nodelay(true);
        let key = bridge.local_addr()?;
        let id = self.id();
        let gate = Arc::new(Gate::new());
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
                connected,
                up: Pending::default(),
                down: Pending::default(),
                client_ended: false,
                bridge_told: false,
                deadline: StreamDeadline::Unbounded,
                abort_at: None,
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
                // The bridge and its entry go, and the client's answer is
                // whole: closed in order.
                self.peers.remove(&open.key);
                drop(open.bridge);
                self.ended(open.client, &open.gate, now)
            }
            Step::BackendBroken => {
                self.peers.remove(&open.key);
                reset(open.client);
                open.gate.sever();
                None
            }
        }
    }

    /// The client is gone, or is reset here: nothing more reaches it, and
    /// its bridge is drained until tiny_http ends it (module doc).
    fn client_gone(&mut self, open: Open) -> Option<Connection> {
        reset(open.client);
        open.gate.sever();
        if !open.connected {
            // No byte went to tiny_http: it has no request of this client.
            self.peers.remove(&open.key);
            return None;
        }
        if !open.bridge_told {
            let _ = open.bridge.shutdown(Shutdown::Write);
        }
        Some(Connection::Drain(Drain {
            bridge: open.bridge,
            key: open.key,
        }))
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
        match (&drain.bridge).read(&mut self.scratch) {
            Ok(read) if read > 0 => Some(Connection::Drain(drain)),
            Err(error) if not_now(&error) => Some(Connection::Drain(drain)),
            // tiny_http ended it (or it failed): its entry goes with it.
            Ok(_) | Err(_) => {
                self.peers.remove(&drain.key);
                None
            }
        }
    }

    fn asked(&mut self, id: u64, ask: Ask, now: Instant) {
        // Upgrade begins consume (or reinsert) the connection themselves and
        // answer the waiting handler on its begin/done oneshots.
        if let Ask::BeginUpgrade { nonce } = ask {
            self.begin_upgrade(id, &nonce);
            return;
        }
        // R4 terminal close likewise moves the connection to Closing itself
        // and acks the handler's begin oneshot.
        if let Ask::BeginTerminalClose { sentinel, deadline } = ask {
            self.begin_terminal_close(id, &sentinel, deadline);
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
            (Ask::Finish(last), Connection::Open(open)) => self.finish(open, last, now),
            // R4 unconditional request deadline (WI-2): arm/disarm on an
            // Open exchange. An already-expired arm severs immediately.
            (Ask::AbortAt(until), Connection::Open(mut open)) => {
                if until <= Clocks::now().monotonic {
                    self.client_gone(open)
                } else {
                    open.abort_at = Some(until);
                    Some(Connection::Open(open))
                }
            }
            (Ask::ClearAbortAt, Connection::Open(mut open)) => {
                open.abort_at = None;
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
            // sweep honour it.
            (Ask::AbortAt(until), Connection::Upgrading(mut up)) => {
                if until <= Clocks::now().monotonic {
                    self.upgrade_fail(up, UpgradeRefused::Severed)
                } else {
                    up.open.abort_at = Some(until);
                    Some(Connection::Upgrading(up))
                }
            }
            (Ask::ClearAbortAt, Connection::Upgrading(mut up)) => {
                up.open.abort_at = None;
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
            // Tail/Drain/Closing connections are left untouched by these
            // asks; the BeginUpgrade/BeginTerminalClose arms are unreachable
            // here (their early branches in `asked` handle them) but keep
            // the match exhaustive.
            (
                Ask::Bound(_) | Ask::Finish(_) | Ask::AbortAt(_) | Ask::ClearAbortAt,
                connection @ Connection::Tail(_),
            )
            | (_, connection @ (Connection::Drain(_) | Connection::Closing(_)))
            | (Ask::BeginUpgrade { .. } | Ask::BeginTerminalClose { .. }, connection) => {
                Some(connection)
            }
        };
        if let Some(next) = next {
            self.connections.insert(id, next);
        }
    }

    /// Process an [`Ask::BeginUpgrade`]: validate the door state and move the
    /// [`Connection::Open`] into [`Connection::Upgrading`], acking the
    /// handler's begin channel. On refusal the connection is reinserted
    /// unchanged and the reason is sent on the begin channel; the final
    /// outcome sender is dropped. `nonce` is the fresh grant nonce the
    /// handler embeds in its `X-Spawn-Upgrade-Grant` response header.
    fn begin_upgrade(&mut self, id: u64, nonce: &str) {
        let begin_tx = self
            .door
            .begin_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let done_tx = self
            .door
            .upgrade_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let (Some(begin_tx), Some(done_tx)) = (begin_tx, done_tx) else {
            // The caller timed out or gave up and removed its registrations.
            return;
        };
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

    /// Process an [`Ask::BeginTerminalClose`] (R4 WI-2): validate the door
    /// state, perform the immediate ordered teardown (peer entry removal,
    /// freeze/drop client→bridge bytes, bridge write shutdown), move the
    /// [`Connection::Open`] into [`Connection::Closing`] with the sentinel
    /// filter and deadline, and ack the handler's begin oneshot. On any
    /// refusal the connection is reinserted unchanged and `Err(())` is sent.
    fn begin_terminal_close(&mut self, id: u64, sentinel: &str, deadline: Instant) {
        let tx = self
            .door
            .terminal_replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let Some(tx) = tx else {
            // The caller timed out or gave up and removed its registration.
            return;
        };
        let Some(connection) = self.connections.remove(&id) else {
            let _ = tx.send(Err(()));
            return;
        };
        let Connection::Open(mut open) = connection else {
            self.connections.insert(id, connection);
            let _ = tx.send(Err(()));
            return;
        };
        if open.gate.severed() {
            self.connections.insert(id, Connection::Open(open));
            let _ = tx.send(Err(()));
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
        open.client_ended = true;
        open.up = Pending::default();
        if !open.bridge_told {
            let _ = open.bridge.shutdown(Shutdown::Write);
            open.bridge_told = true;
        }
        // The unconditional request deadline is superseded by the terminal
        // exchange's own deadline.
        open.abort_at = None;
        self.connections.insert(
            id,
            Connection::Closing(Closing {
                open,
                filter: SentinelFilter::new(sentinel),
                deadline,
            }),
        );
        let _ = tx.send(Ok(()));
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
        let deadline_passed = || Clocks::now().monotonic >= closing.deadline;

        // Flush queued filtered bytes to the client first: strict byte order.
        if !closing.open.down.is_empty()
            && (deadline_passed() || closing.open.down.flush(&closing.open.client).is_err())
        {
            return self.client_gone(closing.open);
        }
        // Read more bridge bytes only with nothing queued and until the
        // sentinel has been consumed.
        if closing.open.down.is_empty() && !closing.filter.complete() && bridge_ready {
            match closing.open.bridge.read(&mut self.scratch) {
                Ok(0) => {
                    // tiny_http ended the bridge before the marker arrived:
                    // the terminal response is incomplete on the wire.
                    return self.client_gone(closing.open);
                }
                Err(error) if not_now(&error) => {}
                Err(_) => return self.client_gone(closing.open),
                Ok(read) => {
                    let filtered = closing.filter.feed(&self.scratch[..read]);
                    if deadline_passed() {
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
            && (deadline_passed() || closing.open.down.flush(&closing.open.client).is_err())
        {
            return self.client_gone(closing.open);
        }
        // Marker consumed and every filtered byte handed to the client:
        // drain the bridge (tiny_http's writer drop / EOF) under a fresh id
        // and close the real client in order (write shutdown + LINGER tail).
        if closing.filter.complete() && closing.open.down.is_empty() {
            if !closing.open.bridge_told {
                let _ = closing.open.bridge.shutdown(Shutdown::Write);
                closing.open.bridge_told = true;
            }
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
        if deadline_passed() {
            return self.client_gone(closing.open);
        }
        Some(Connection::Closing(closing))
    }

    /// One turn of an ordered upgrade handoff: probe a client hang-up, pump
    /// bridge→client through the grant-line filter with fresh deadline
    /// checks, and grant the lease once the filtered `101` block (grant
    /// stripped, empty line forwarded) is complete and fully flushed; fail
    /// on any socket/timeout/deadline fault.
    fn upgrading_turn(
        &mut self,
        mut up: Upgrading,
        client_ready: bool,
        bridge_ready: bool,
        now: Instant,
    ) -> Option<Connection> {
        // Flush queued `101` bytes to the client before waiting/read; the
        // deadline is read afresh immediately before this write.
        if !up.open.down.is_empty()
            && (up.open.expired(Clocks::now()) || up.open.down.flush(&up.open.client).is_err())
        {
            return self.upgrade_fail(up, UpgradeRefused::Severed);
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
            match (&up.open.bridge).read(&mut self.scratch) {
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
                    // Fresh deadline verdict immediately before the direct
                    // client write.
                    if up.open.expired(Clocks::now()) {
                        return self.upgrade_fail(up, UpgradeRefused::Severed);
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
        // Flush the tail a partial direct write left, again with a fresh
        // deadline check before the write.
        if !up.open.down.is_empty()
            && (up.open.expired(Clocks::now()) || up.open.down.flush(&up.open.client).is_err())
        {
            return self.upgrade_fail(up, UpgradeRefused::Severed);
        }
        // Grant once the filter has passed the whole header block (grant
        // line stripped, empty line forwarded) and every filtered byte is
        // flushed to the client.
        if up.filter.complete() && up.open.down.is_empty() {
            return self.upgrade_grant(up);
        }
        if now.saturating_duration_since(up.started) >= UPGRADE_HANDSHAKE_TIMEOUT {
            return self.upgrade_fail(up, UpgradeRefused::Missing);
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
        let _ = up.open.bridge.shutdown(Shutdown::Write);
        self.peers.remove(&up.open.key);
        let Open {
            client,
            up: pending_up,
            ..
        } = up.open;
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
    fn finish(&mut self, open: Open, last: &[u8], now: Instant) -> Option<Connection> {
        let in_order = open.connected
            && open.down.is_empty()
            && !unread(&open.bridge, &mut self.scratch)
            && matches!(send(&open.client, last), Ok(sent) if sent == last.len());
        if !in_order {
            return self.client_gone(open);
        }
        if !open.bridge_told {
            let _ = open.bridge.shutdown(Shutdown::Write);
        }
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
                // R4 unconditional deadline fires even with empty `down`.
                Connection::Open(open) => {
                    open.abort_at.is_some_and(|at| now >= at)
                        || (!open.down.is_empty() && open.expired(Clocks::now()))
                }
                Connection::Upgrading(up) => {
                    up.open.abort_at.is_some_and(|at| now >= at)
                        || up.open.expired(Clocks::now())
                        || now.saturating_duration_since(up.started) >= UPGRADE_HANDSHAKE_TIMEOUT
                }
                Connection::Tail(tail) => tail.until <= now,
                // The terminal close's hard deadline is enforced unconditionally
                // here even if no poll source fired.
                Connection::Closing(closing) => closing.deadline <= now,
                Connection::Drain(_) => false,
            })
            .map(|(&id, _)| id)
            .collect();
        for id in late {
            let next = match self.connections.remove(&id) {
                Some(Connection::Open(open)) => self.client_gone(open),
                Some(Connection::Upgrading(up)) => {
                    self.upgrade_fail(up, UpgradeRefused::Severed);
                    None
                }
                Some(Connection::Closing(closing)) => self.client_gone(closing.open),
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
