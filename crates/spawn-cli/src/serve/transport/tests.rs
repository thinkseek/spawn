//! The front door over real sockets: whose request each is, bytes passed
//! on unchanged both ways, a client reset or ended at once, a stream's
//! deadline held at the door itself, and the port given back.

#![cfg(test)]

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tiny_http::Response;

use super::{
    Ask, BoundServer, BridgeHandle, BridgeLink, CLOSE_SENTINEL_LEN, ClientDirection, ClientFraming,
    Clocks, Closing, Connection, Door, FrameError, Gate, Halt, HeaderBodyMode, MAX_ABORT_DEADLINES,
    MAX_CHUNK_SIZE_LINE, MAX_RELAY_CONTENT_LENGTH, MAX_RELAY_HEADER_BYTES, MAX_UPGRADE_TAIL,
    NEXT_ABORT_TOKEN, Open, PeerTable, Pending, PendingReject, Rejecting, Relay, RequestLineInfo,
    RequestLineProtocol, SCRATCH, SentinelFilter, Source, Step, StreamDeadline, TransportAbort,
    UpgradeGrantFilter, UpgradeOutcome, UpgradeRefused, closing_deadline_passed,
    mint_close_sentinel, parse_header_routing, reset, shutdown_bridge_write,
    tiny_http_connection_closes,
};

fn door() -> BoundServer {
    BoundServer::bind("127.0.0.1:0").expect("listen")
}

fn connect(server: &BoundServer) -> TcpStream {
    let client = TcpStream::connect(server.address()).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    client
}

/// Wait at most 5 s for `done`.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "not within 5 s: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Total budget for rebinding a port a dropped door just freed (issue #524).
const REBIND_BUDGET: Duration = Duration::from_millis(500);
/// First and capped doubling backoff between rebind attempts.
const REBIND_BACKOFF_START: Duration = Duration::from_millis(1);
const REBIND_BACKOFF_MAX: Duration = Duration::from_millis(16);

/// Rebind the exact `address` a dropped door held, retrying only
/// `EADDRINUSE`. Under high libtest fan-out a sibling test's `fork()`ed
/// child can inherit a duplicate of the dropped listener's LISTEN open
/// file description and keep the ephemeral port bound for a few
/// milliseconds after this process closed its own fd: `SOCK_CLOEXEC` only
/// closes on a successful `exec`, and a child stuck in a failed-`exec`
/// chain (the missing-`git` ENOENT fixtures) keeps the inherited OFD.
/// The ghost holder closes the dup within milliseconds, so a short capped
/// doubling backoff rides it out; any other bind error or an exhausted
/// budget panics loudly instead of hiding a real regression.
fn rebind_same_port(address: &str) -> BoundServer {
    let deadline = Instant::now() + REBIND_BUDGET;
    let mut backoff = REBIND_BACKOFF_START;
    loop {
        match TcpListener::bind(address) {
            Ok(listener) => {
                return BoundServer::over(listener).unwrap_or_else(|error| {
                    panic!("the door over the rebound listener {address}: {error}")
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "same-port rebind {address} still EADDRINUSE after {REBIND_BUDGET:?}: {error}"
                );
                std::thread::sleep(backoff.min(remaining));
                // Yield so fork-inherited ghost OFD holders finish their
                // exec/exit before the next attempt; the loop then retries.
                std::thread::yield_now();
                backoff = backoff.saturating_mul(2).min(REBIND_BACKOFF_MAX);
            }
            Err(error) => panic!("same-port rebind {address}: {error}"),
        }
    }
}

fn clients(server: &BoundServer) -> usize {
    server.peers.clients.lock().expect("the table's lock").len()
}

/// Read `client` to its end: what came, and whether the end was a clean
/// one (not a reset).
fn read_out(client: &mut TcpStream) -> (Vec<u8>, bool) {
    let mut seen = Vec::new();
    let clean = client.read_to_end(&mut seen).is_ok();
    (seen, clean)
}

/// A request is its client's: the table gives the address of the socket
/// the client holds, never the bridge's, and the entry goes once the
/// exchange is over.
#[test]
fn a_request_is_its_clients_not_the_bridges() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"GET /who HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("send");
    let request = server.recv().expect("a request");
    let bridge = *request.remote_addr().expect("the bridge's address");
    let known = server.peers().client(&request).expect("its client");
    assert_eq!(known.peer, client.local_addr().expect("the client's own"));
    assert_ne!(bridge, known.peer, "tiny_http sees the bridge");
    assert!(bridge.ip().is_loopback(), "{bridge}");
    assert!(!known.abort.severed());
    request
        .respond(Response::from_string("it is you"))
        .expect("answered");
    let (answer, clean) = read_out(&mut client);
    let answer = String::from_utf8_lossy(&answer);
    assert!(clean, "a clean end");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.ends_with("it is you"), "{answer}");
    assert!(known.abort.severed(), "its answer has ended");
    eventually("the entry goes with its bridge", || clients(&server) == 0);
}

/// A connection made to tiny_http's own port is nobody's client.
#[test]
fn a_connection_past_the_door_is_no_client() {
    let server = door();
    let backend = server.http.server_addr().to_ip().expect("an address");
    let mut direct = TcpStream::connect(backend).expect("connect");
    direct
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("send");
    let request = server.recv().expect("a request");
    assert!(server.peers().client(&request).is_none());
    assert_eq!(clients(&server), 0);
}

/// Where the loopback network is all of 127.0.0.0/8, a bridge connects
/// from an address of its own drawing, never from 127.0.0.1.
#[test]
fn a_bridge_connects_from_a_drawn_address_where_the_host_has_them() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("send");
    let request = server.recv().expect("a request");
    let bridge = *request.remote_addr().expect("the bridge's address");
    assert!(server.peers().client(&request).is_some());
    let default = std::net::IpAddr::from([127, 0, 0, 1]);
    if cfg!(target_os = "linux") {
        assert_ne!(bridge.ip(), default, "drawn, not the kernel's default");
    } else {
        assert!(bridge.ip().is_loopback());
    }
}

/// What a client sends and what it is answered pass unchanged, however
/// the writes are cut: 3 MiB up and the same 3 MiB down, to a client that
/// reads nothing at first (HTTP/1.0, so the answer's body is sent as it
/// is, not in chunks).
#[test]
fn bytes_pass_unchanged_both_ways() {
    let server = door();
    let body: Vec<u8> = (0..3usize << 20)
        .map(|at| u8::try_from((at * 31 + at / 251) % 251).expect("a byte"))
        .collect();
    let mut client = connect(&server);
    let echo = std::thread::spawn(move || {
        let mut request = server.recv().expect("a request");
        let mut sent = Vec::new();
        request
            .as_reader()
            .read_to_end(&mut sent)
            .expect("its body");
        request
            .respond(Response::from_data(sent))
            .expect("answered");
        // Dropped only here: a door that stops passes its answers on first.
        drop(server);
    });
    let sending = {
        let mut client = client.try_clone().expect("a second handle");
        let body = body.clone();
        std::thread::spawn(move || {
            write!(
                client,
                "POST /echo HTTP/1.0\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .expect("head");
            client.write_all(&body).expect("body");
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    let (answer, clean) = read_out(&mut client);
    sending.join().expect("sent");
    echo.join().expect("echoed");
    assert!(clean, "a clean end");
    let head_end = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a head")
        + 4;
    assert!(answer.starts_with(b"HTTP/1.0 200") || answer.starts_with(b"HTTP/1.1 200"));
    assert_eq!(answer.len() - head_end, body.len());
    assert!(answer[head_end..] == body[..], "the same bytes");
}

/// `abort` resets a client that stopped reading, at once: the handler's
/// write that waited ends, and the client is handed nothing of what was
/// written but never sent, however long it reads afterwards.
#[test]
fn abort_resets_a_client_that_stopped_reading() {
    const CHUNK: usize = 1 << 20;
    const CHUNKS: usize = 48;
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"GET /stall HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("send");
    let request = server.recv().expect("a request");
    let abort = server.peers().client(&request).expect("its client").abort;
    let writing = std::thread::spawn(move || {
        let mut writer = request.into_writer();
        let chunk = vec![b'x'; CHUNK];
        for _ in 0..CHUNKS {
            if writer
                .write_all(&chunk)
                .and_then(|()| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    // 48 MiB do not fit between here and a client that reads nothing: the
    // handler waits in a write.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!writing.is_finished(), "the write waits for the client");
    let asked = Instant::now();
    abort.abort();
    assert!(abort.severed());
    eventually("the write that waited ends", || writing.is_finished());
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}",
        asked.elapsed()
    );
    writing.join().expect("the writer ended");
    let (seen, clean) = read_out(&mut client);
    assert!(!clean, "reset, not ended in order");
    assert!(
        seen.len() < CHUNKS * CHUNK / 2,
        "{} of {} bytes reached a client that read only after the reset",
        seen.len(),
        CHUNKS * CHUNK
    );
    eventually("the entry goes with its bridge", || clients(&server) == 0);
}

/// `finish` ends an answer in order for a client that has taken all of
/// it: the answer's last bytes, which the door hands over itself, then a
/// clean end, on a connection the client asked to keep. Nothing the
/// handler writes afterwards is passed on.
#[test]
fn finish_ends_a_client_that_took_its_answer_in_order() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"GET /end HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("send");
    let request = server.recv().expect("a request");
    let abort = server.peers().client(&request).expect("its client").abort;
    let mut writer = request.into_writer();
    writer
        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nthe whole answer")
        .expect("written");
    writer.flush().expect("flushed");
    // The client has it all: nothing is on its way.
    let mut answer = read_until(&mut client, b"the whole answer");
    let asked = Instant::now();
    abort.finish(b", and its end");
    assert!(abort.severed());
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}",
        asked.elapsed()
    );
    writer.write_all(b"written too late").expect("written");
    writer.flush().expect("flushed");
    drop(writer);
    let (rest, clean) = read_out(&mut client);
    answer.extend_from_slice(&rest);
    assert!(clean, "ended in order");
    assert!(
        answer.ends_with(b"the whole answer, and its end"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
    eventually("the entry goes with its bridge", || clients(&server) == 0);
}

/// One piece of an answer written in pieces: every piece its own number,
/// at its start and again at its very end.
const PIECE: usize = 16 * 1024;

fn piece(number: usize) -> Vec<u8> {
    let (start, end) = (format!("<piece {number}:"), piece_end(number));
    let mut piece = start.into_bytes();
    piece.resize(PIECE - end.len(), b'x');
    piece.extend_from_slice(&end);
    piece
}

/// The last bytes of piece `number`: a client holds them only once it was
/// handed that whole piece.
fn piece_end(number: usize) -> Vec<u8> {
    format!(":piece {number} ends>").into_bytes()
}

fn holds(seen: &[u8], wanted: &[u8]) -> bool {
    seen.windows(wanted.len()).any(|window| window == wanted)
}

/// Read `client` until what came ends with `wanted`.
fn read_until(client: &mut TcpStream, wanted: &[u8]) -> Vec<u8> {
    let mut seen = Vec::new();
    let mut byte = [0u8; 1];
    while !seen.ends_with(wanted) {
        assert_eq!(client.read(&mut byte).expect("read"), 1, "ended early");
        seen.push(byte[0]);
    }
    seen
}

/// A client whose socket takes little: its receive buffer is set small
/// before it connects. It sends `GET {path}` and then reads nothing.
fn narrow_client(server: &BoundServer, path: &str) -> TcpStream {
    use rustix::net::{AddressFamily, SocketType};
    let socket =
        rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None).expect("a socket");
    rustix::net::sockopt::set_socket_recv_buffer_size(&socket, 8 * 1024).expect("SO_RCVBUF");
    rustix::net::connect(&socket, &server.address()).expect("connect");
    let mut client = TcpStream::from(socket);
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    write!(client, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").expect("send");
    client
}

/// An answer written in pieces to a client that reads nothing, until a
/// write waits: every buffer between the handler and the client is full
/// then. Each piece before that one was written whole (its write ended
/// well), and the last of them is still on its way: at the door, or in
/// the bridge behind it.
struct Backlog {
    /// The number of the last piece whose write ended.
    last_written: usize,
    stop: Arc<AtomicBool>,
    writing: std::thread::JoinHandle<()>,
}

impl Backlog {
    fn fill(mut writer: Box<dyn Write + Send>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tell, written) = std::sync::mpsc::channel();
        let writing = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut number = 0;
                while !stop.load(Ordering::Acquire)
                    && writer
                        .write_all(&piece(number))
                        .and_then(|()| writer.flush())
                        .is_ok()
                    && tell.send(number).is_ok()
                {
                    number += 1;
                }
            })
        };
        let mut last_written = None;
        // No piece for this long: the next one's write waits.
        while let Ok(number) = written.recv_timeout(Duration::from_millis(500)) {
            last_written = Some(number);
        }
        assert!(!writing.is_finished(), "a write waits for the client");
        Self {
            last_written: last_written.expect("a piece was written whole"),
            stop,
            writing,
        }
    }

    /// The writer ends: the write that waited ends once the client is
    /// reset (the door takes what is still written and drops it).
    fn end(self) {
        self.stop.store(true, Ordering::Release);
        self.writing.join().expect("the writer ended");
    }
}

/// The request of a client that reads nothing, and its connection.
fn stalled(server: &BoundServer, path: &str) -> (TcpStream, tiny_http::Request, TransportAbort) {
    let client = narrow_client(server, path);
    let request = server.recv().expect("a request");
    let abort = server.peers().client(&request).expect("its client").abort;
    (client, request, abort)
}

/// Round 4: a stream's deadline is held by the door itself. A frame whose
/// write ended in time, but which the client (it had stopped reading) was
/// not handed by the deadline, waits at the door. At the deadline the door
/// resets the client, with nothing asked of it by the handler; the client,
/// reading again afterwards, finds the reset and never the frame.
#[test]
fn a_deadline_resets_a_client_whose_answer_still_waits_at_the_door() {
    let server = door();
    let (mut client, request, abort) = stalled(&server, "/bounded");
    let closes_at = Instant::now() + Duration::from_secs(3);
    abort.bound(StreamDeadline::Monotonic { closes_at });
    let backlog = Backlog::fill(request.into_writer());
    assert!(
        Instant::now() < closes_at,
        "the pieces were written only after the deadline: the test proves nothing"
    );
    assert!(!abort.severed(), "relayed until its deadline");
    eventually("the door resets the client at its deadline", || {
        abort.severed()
    });
    let reset = Instant::now();
    assert!(reset >= closes_at, "reset before its deadline");
    assert!(
        reset.saturating_duration_since(closes_at) < Duration::from_secs(1),
        "reset {:?} after its deadline",
        reset.saturating_duration_since(closes_at)
    );
    // Well after the deadline the client reads again, to the end.
    std::thread::sleep(Duration::from_millis(300));
    let (seen, clean) = read_out(&mut client);
    assert!(!clean, "reset, not ended in order");
    assert!(
        !holds(&seen, &piece_end(backlog.last_written)),
        "piece {} was written in time but handed over after the deadline",
        backlog.last_written
    );
    backlog.end();
    eventually("the entry goes with its bridge", || clients(&server) == 0);
}

/// Round 4: nothing tiny_http writes after a stream's deadline is passed
/// on, and what it wrote before is.
#[test]
fn nothing_written_after_the_deadline_is_passed_on() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"GET /bounded HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("send");
    let request = server.recv().expect("a request");
    let abort = server.peers().client(&request).expect("its client").abort;
    let closes_at = Instant::now() + Duration::from_millis(600);
    abort.bound(StreamDeadline::Monotonic { closes_at });
    let mut writer = request.into_writer();
    writer.write_all(b"written in time").expect("written");
    writer.flush().expect("flushed");
    let seen = read_until(&mut client, b"written in time");
    assert!(
        Instant::now() < closes_at,
        "handed over before the deadline"
    );
    std::thread::sleep(closes_at.saturating_duration_since(Instant::now()));
    assert!(!abort.severed(), "nothing waited: nothing to reset yet");
    writer.write_all(b"written too late").expect("written");
    writer.flush().expect("flushed");
    eventually("the first late byte resets the client", || abort.severed());
    let (rest, clean) = read_out(&mut client);
    assert!(!clean, "reset, not ended in order");
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    assert!(seen.ends_with(b"written in time"));
}

/// Round 4: `finish` gives an answer's end only with nothing of the answer
/// still on its way. Pieces written whole that the client was not handed
/// are dropped, the client is reset, and it gets neither them nor the end.
#[test]
fn finish_resets_a_client_whose_answer_still_waits_at_the_door() {
    let server = door();
    let (mut client, request, abort) = stalled(&server, "/end");
    let backlog = Backlog::fill(request.into_writer());
    let asked = Instant::now();
    abort.finish(b"<the end in order>");
    assert!(abort.severed());
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}",
        asked.elapsed()
    );
    let (seen, clean) = read_out(&mut client);
    assert!(!clean, "reset, not ended in order");
    assert!(!holds(&seen, b"<the end in order>"), "no end in order");
    assert!(
        !holds(&seen, &piece_end(backlog.last_written)),
        "piece {} reached a client that read only after the end",
        backlog.last_written
    );
    backlog.end();
    eventually("the entry goes with its bridge", || clients(&server) == 0);
}

/// A connection carries one bounded stream: bound a second time, it is
/// reset, since which deadline its bytes fall under could not be told.
#[test]
fn a_connection_bound_a_second_time_is_reset() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"GET /twice HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("send");
    let request = server.recv().expect("a request");
    let abort = server.peers().client(&request).expect("its client").abort;
    let far = || StreamDeadline::Monotonic {
        closes_at: Instant::now() + Duration::from_mins(5),
    };
    abort.bound(far());
    assert!(!abort.severed());
    // A stream with no deadline binds nothing.
    abort.bound(StreamDeadline::Unbounded);
    assert!(!abort.severed());
    abort.bound(far());
    eventually("the second deadline resets the client", || abort.severed());
    let (seen, clean) = read_out(&mut client);
    assert!(!clean && seen.is_empty(), "reset, nothing sent");
    drop(request);
}

/// Many clients at once are relayed by the one thread, each answered with
/// its own request's path.
#[test]
fn many_clients_at_once_are_each_answered() {
    const CLIENTS: usize = 200;
    let server = door();
    let address = server.address();
    let answering = std::thread::spawn(move || {
        for _ in 0..CLIENTS {
            let request = server.recv().expect("a request");
            let path = request.url().to_string();
            request
                .respond(Response::from_string(path))
                .expect("answered");
        }
        drop(server);
    });
    let asking: Vec<_> = (0..CLIENTS)
        .map(|n| {
            std::thread::spawn(move || {
                let mut client = TcpStream::connect(address).expect("connect");
                client
                    .set_read_timeout(Some(Duration::from_secs(20)))
                    .expect("timeout");
                write!(
                    client,
                    "GET /client/{n} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
                )
                .expect("send");
                let (answer, clean) = read_out(&mut client);
                assert!(clean, "client {n}: a clean end");
                let answer = String::from_utf8_lossy(&answer).into_owned();
                assert!(answer.ends_with(&format!("/client/{n}")), "{answer}");
            })
        })
        .collect();
    for asked in asking {
        asked.join().expect("answered");
    }
    answering.join().expect("the server ended");
}

/// A door that is dropped gives its port back at once, and closes the
/// clients it still held.
#[test]
fn a_dropped_door_frees_its_port_and_closes_its_clients() {
    let server = door();
    let address = server.address();
    let mut idle = connect(&server);
    eventually("the idle client is taken", || clients(&server) == 1);
    let peers = server.peers();
    drop(server);
    assert!(
        peers.clients.lock().expect("the table's lock").is_empty(),
        "no request finds a client of a door that is gone"
    );
    let again = rebind_same_port(&address.to_string());
    assert_eq!(again.address(), address);
    let (seen, _) = read_out(&mut idle);
    assert!(seen.is_empty(), "closed, nothing sent");
}

/// The bounded retry is exercised deterministically: a live LISTEN socket
/// held by another thread keeps the exact port `EADDRINUSE` until the
/// holder releases it; the helper's backoff rides the hold out and rebinds
/// the same address (the fork-inherited OFD ghost's observable shape).
#[test]
fn rebind_retry_waits_out_a_held_listen_ofd() {
    let ghost = TcpListener::bind("127.0.0.1:0").expect("the ghost listener");
    let address = ghost.local_addr().expect("the ghost address");
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        drop(ghost);
    });
    let again = rebind_same_port(&address.to_string());
    assert_eq!(again.address(), address);
    release.join().expect("the ghost releaser thread");
    drop(again);
}

/// An `EADDRINUSE` that outlasts the capped budget is a loud panic, not an
/// infinite retry or a swallowed rebind failure.
#[test]
#[should_panic(expected = "still EADDRINUSE after")]
fn rebind_retry_panics_when_the_port_stays_held() {
    // The ghost stays live for the whole call (and is released by unwinding
    // when the test panics).
    let ghost = TcpListener::bind("127.0.0.1:0").expect("the held listener");
    let address = ghost.local_addr().expect("its address");
    let _ = rebind_same_port(&address.to_string());
}

/// A non-`EADDRINUSE` bind error is never retried: an unroutable address
/// panics with the bind error on the first attempt.
#[test]
#[should_panic(expected = "same-port rebind")]
fn rebind_retry_does_not_retry_other_bind_errors() {
    let _ = rebind_same_port("not-a-socket-address");
}

/// Two ends of one loopback connection: the loop's, which waits for
/// nothing, and the other.
fn loopback_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let other = TcpStream::connect(listener.local_addr().expect("its address")).expect("connect");
    let (ours, _) = listener.accept().expect("accept");
    ours.set_nonblocking(true).expect("waits for nothing");
    other
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    (ours, other)
}

/// A connection the loop relays, bound to `deadline`, with `queued` of
/// tiny_http's answer waiting at the door: it, its client's own socket and
/// tiny_http's end of its bridge.
fn relayed(deadline: StreamDeadline, queued: &[u8]) -> (Open, TcpStream, TcpStream) {
    let (client, page) = loopback_pair();
    let (bridge_end, backend) = loopback_pair();
    // R14 M3: mirror production `Relay::admit`: the bridge is an
    // `Arc<BridgeHandle>` whose Drop closes the fd and publishes the shared
    // EOF flag; the gate holds only a `Weak<BridgeHandle>` and a clone of
    // that same flag Arc.
    let bridge_eof = Arc::new(AtomicBool::new(false));
    let bridge = Arc::new(BridgeHandle::new(bridge_end, Arc::clone(&bridge_eof)));
    let key = bridge.stream().local_addr().expect("the bridge's address");
    let gate = Arc::new(Gate::with_bridge(Arc::downgrade(&bridge), bridge_eof));
    let mut down = Pending::default();
    down.keep(queued);
    let open = Open {
        client,
        key,
        bridge,
        gate,
        bridge_link: BridgeLink::Connected,
        up: Pending::default(),
        down,
        client_dir: ClientDirection::Open,
        deadline,
        abort_deadlines: Vec::new(),
        // Existing relay tests exercise raw byte forwarding / upgrade state
        // machines; the R5 framing automaton is covered by its own matrix and
        // relay-level tests. Passthrough preserves the old "bytes go both
        // ways untouched" semantics for these fixtures.
        framing: ClientFraming::Passthrough,
        bridge_used: false,
        pending_reject: None,
        bridge_will_close: false,
    };
    (open, page, backend)
}

/// The loop over `open` alone, as `BoundServer::bind` makes it, with no
/// listener.
fn relay_of(open: Open) -> Relay {
    let (wake, woken) = UnixStream::pair().expect("a pair");
    for end in [&wake, &woken] {
        end.set_nonblocking(true).expect("waits for nothing");
    }
    Relay {
        listener: None,
        backend: open.key,
        sources: None,
        woken,
        door: Arc::new(Door {
            wake,
            asks: Mutex::new(Vec::new()),
            halt: OnceLock::new(),
            until: OnceLock::new(),
        }),
        peers: Arc::new(PeerTable::new()),
        connections: HashMap::from([(0, Connection::Open(open))]),
        next: 1,
        scratch: vec![0; SCRATCH].into_boxed_slice(),
        accept_after: None,
        said_paused: false,
        stopping: None,
    }
}

/// Write to `socket` until it takes nothing more, again after a pause
/// until a whole pass takes nothing: how much it took.
fn fill_up(socket: &TcpStream) -> usize {
    let chunk = vec![b'x'; 64 * 1024];
    let mut to = socket;
    let mut taken = 0;
    loop {
        let mut this_pass = 0;
        loop {
            match to.write(&chunk) {
                Ok(written) => this_pass += written,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("filling the client: {error}"),
            }
        }
        if this_pass == 0 {
            return taken;
        }
        taken += this_pass;
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait at most 5 s for `socket` to be ready for `flags`.
fn ready(socket: &TcpStream, flags: PollFlags) {
    let mut fds = [PollFd::new(socket, flags)];
    let at_most = Timespec::try_from(Duration::from_secs(5)).expect("a timeout");
    assert_eq!(
        poll(&mut fds, Some(&at_most)).expect("poll"),
        1,
        "{flags:?}"
    );
}

/// Round 6: the deadline is read afresh right before each write to the
/// client, never carried from one write to the next. In one turn the
/// bytes waiting at the door go out before the deadline; the deadline
/// passes; and what tiny_http wrote next, read from the bridge in the same
/// turn, is not handed over: the client is reset instead.
#[test]
fn the_deadline_is_read_again_before_each_write_to_the_client() {
    let start = Instant::now();
    let closes_at = start + Duration::from_mins(1);
    let (mut open, mut page, mut backend) =
        relayed(StreamDeadline::Monotonic { closes_at }, b"<queued in time>");
    backend
        .write_all(b"<from the bridge>")
        .expect("tiny_http writes");
    ready(open.bridge.stream(), PollFlags::IN);
    // Before the deadline at the first reading, at it from the second on.
    let reads = Cell::new(0);
    let mut clock = || {
        reads.set(reads.get() + 1);
        let monotonic = if reads.get() == 1 { start } else { closes_at };
        Clocks {
            monotonic,
            wall_ms: None,
        }
    };
    let step = open.turn(true, true, &mut [0u8; 1024], &mut clock);
    assert!(
        matches!(step, Step::ClientGone),
        "the bridge's bytes were passed on by a reading of the clocks taken before the deadline"
    );
    assert_eq!(reads.get(), 2, "one reading before each write");
    read_until(&mut page, b"<queued in time>");
    reset(open.client);
    let (rest, clean) = read_out(&mut page);
    assert!(!clean, "reset, not ended in order");
    assert!(
        !holds(&rest, b"<from the bridge>"),
        "handed over after the deadline: {}",
        String::from_utf8_lossy(&rest)
    );
}

/// Round 6: a deadline the loop finds passed as it goes to wait, with
/// bytes still waiting at the door for a client that takes none, is acted
/// on at once: the wait ends then, not when the client next reads. The
/// client, taking bytes again right after the deadline (writable at
/// expiry), is reset in the loop's next pass and never handed what waited.
#[test]
fn a_client_writable_only_after_its_deadline_is_reset_and_never_handed_what_waited() {
    let (open, mut page, _backend) = relayed(
        StreamDeadline::Monotonic {
            closes_at: Instant::now(),
        },
        b"<queued>",
    );
    // The client takes nothing: every buffer on its way is full.
    let filler = fill_up(&open.client);
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    // Were the deadline slept through, this wakes the wait after 3 s.
    let wake = relay.door.wake.try_clone().expect("the wake end");
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let _ = (&wake).write(&[0]);
    });
    let asked = Instant::now();
    relay.wait().expect("the wait");
    let waited = asked.elapsed();
    assert!(
        waited < Duration::from_secs(1),
        "a deadline already passed with bytes waiting was slept through for {waited:?}"
    );
    // The client reads again: it takes what it was sent before the
    // deadline, and its socket is writable from then on.
    let (took, taken) = std::sync::mpsc::channel();
    let reading = std::thread::spawn(move || {
        let mut sent = vec![0u8; filler];
        page.read_exact(&mut sent).expect("what was sent in time");
        took.send(()).expect("told");
        read_out(&mut page)
    });
    taken
        .recv_timeout(Duration::from_secs(10))
        .expect("the client took what it was sent");
    // The loop's next pass: the client is ready to take more.
    let Some(Connection::Open(open)) = relay.connections.get(&0) else {
        panic!("reset before the client was ready");
    };
    ready(&open.client, PollFlags::OUT);
    relay.turn(0, true, false, Instant::now());
    relay.expire(Instant::now());
    assert!(gate.severed(), "the client was not reset at its deadline");
    let (rest, clean) = reading.join().expect("the reader");
    assert!(!clean, "reset, not ended in order");
    assert!(
        !holds(&rest, b"<queued>"),
        "what waited at the door was handed over after the deadline"
    );
}

/// A drained door gives its workers its own deadline (the drain's grace
/// from when it began to stop), not a fresh one from when it ended.
#[test]
fn a_drained_door_keeps_its_own_deadline_for_the_workers_behind_it() {
    let server = door();
    let asked = Instant::now();
    server.drainer().drain(Duration::from_millis(300));
    assert!(server.recv().is_err(), "a drained door takes no request");
    let until = server.stopped_by();
    assert!(
        until >= asked + Duration::from_millis(300)
            && until <= Instant::now() + Duration::from_millis(300),
        "the drain's deadline: {:?} after the ask",
        until.saturating_duration_since(asked)
    );
}

/// The exact RFC vector accept value for the R1 test key.
const UPGRADE_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

/// A fixed 32-lowercase-hex grant nonce (same shape as
/// [`super::mint_grant_nonce`] produces).
const UPGRADE_GRANT_NONCE: &str = "0123456789abcdef0123456789abcdef";

/// Substring containment for byte buffers (`[u8]::contains` is element-wise).
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The `101` block the session thread writes in R3: the standard headers,
/// the accept line, an optional subprotocol line, and the grant header LAST
/// (immediately before the empty line), exactly as `run_attach_thread`
/// builds it.
fn upgrade_wire_block(nonce: &str, accept: &str, with_protocol: bool) -> Vec<u8> {
    let mut block = Vec::new();
    block.extend_from_slice(b"HTTP/1.1 101 Switching Protocols\r\n");
    block.extend_from_slice(b"Connection: upgrade\r\n");
    block.extend_from_slice(b"Upgrade: websocket\r\n");
    block.extend_from_slice(b"Server: tiny-http (Rust)\r\n");
    block.extend_from_slice(b"Date: Wed, 02 Dec 2026 00:00:00 GMT\r\n");
    block.extend_from_slice(b"Sec-WebSocket-Accept: ");
    block.extend_from_slice(accept.as_bytes());
    block.extend_from_slice(b"\r\n");
    if with_protocol {
        block.extend_from_slice(b"Sec-WebSocket-Protocol: spawn-terminal.v1\r\n");
    }
    block.extend_from_slice(b"X-Spawn-Upgrade-Grant: ");
    block.extend_from_slice(nonce.as_bytes());
    block.extend_from_slice(b"\r\n");
    block.extend_from_slice(b"\r\n");
    block
}

/// The grant line as it appears on the wire (name through its trailing
/// CRLF, WITHOUT the leading CRLF that terminates the previous line).
fn grant_line(nonce: &str, name_casing: &[u8]) -> Vec<u8> {
    let mut line = name_casing.to_vec();
    line.extend_from_slice(b": ");
    line.extend_from_slice(nonce.as_bytes());
    line.extend_from_slice(b"\r\n");
    line
}

/// Feeding the real block in every chunk size from 1 upward strips exactly
/// the grant line (all other bytes byte-identical), completes only at the
/// empty line, and passes later bytes through.
#[test]
fn upgrade_grant_filter_strips_line_across_all_chunk_sizes() {
    for with_protocol in [false, true] {
        let block = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, with_protocol);
        let stripped = grant_line(UPGRADE_GRANT_NONCE, b"X-Spawn-Upgrade-Grant");
        let expected: Vec<u8> = block
            .windows(stripped.len())
            .position(|window| window == stripped)
            .map(|at| {
                let mut out = block[..at].to_vec();
                out.extend_from_slice(&block[at + stripped.len()..]);
                out
            })
            .expect("the grant line is in the block");
        // Sanity: the expected output is the block without the grant line.
        assert!(contains_bytes(&expected, b"Sec-WebSocket-Accept: "));
        assert!(expected.ends_with(b"\r\n\r\n"));
        assert!(!expected.windows(21).any(|w| w == b"X-Spawn-Upgrade-Grant"));

        for chunk in 1..=block.len() {
            let mut filter = UpgradeGrantFilter::new(UPGRADE_GRANT_NONCE);
            let mut output = Vec::new();
            let mut complete_at = None;
            let mut offset = 0;
            while offset < block.len() {
                let end = (offset + chunk).min(block.len());
                let part = filter.feed(&block[offset..end]);
                output.extend_from_slice(&part);
                if filter.complete() && complete_at.is_none() {
                    complete_at = Some(end);
                }
                offset = end;
            }
            assert_eq!(
                output, expected,
                "protocol={with_protocol} chunk={chunk}: filtered bytes"
            );
            assert_eq!(
                complete_at,
                Some(block.len()),
                "protocol={with_protocol} chunk={chunk}: complete only at the block end"
            );
            // After completion every later byte passes unchanged.
            let tail = b"POST-upgrade-stream-bytes";
            assert_eq!(filter.feed(tail), tail);
            assert!(filter.complete());
        }
    }
}

/// The header name is matched ASCII case-insensitively; the nonce is exact.
/// A lowercase `x-spawn-upgrade-grant` name is stripped too.
#[test]
fn upgrade_grant_filter_accepts_lowercase_header_name() {
    let block = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, false);
    // Rebuild with a lowercase name by replacing the canonical line.
    let canonical = grant_line(UPGRADE_GRANT_NONCE, b"X-Spawn-Upgrade-Grant");
    let lowercase = grant_line(UPGRADE_GRANT_NONCE, b"x-spawn-upgrade-grant");
    let block = {
        let at = block
            .windows(canonical.len())
            .position(|w| w == canonical)
            .expect("canonical grant line");
        let mut rebuilt = block[..at].to_vec();
        rebuilt.extend_from_slice(&lowercase);
        rebuilt.extend_from_slice(&block[at + canonical.len()..]);
        rebuilt
    };
    let mut filter = UpgradeGrantFilter::new(UPGRADE_GRANT_NONCE);
    let mut output = Vec::new();
    for byte in &block {
        output.extend_from_slice(&filter.feed(std::slice::from_ref(byte)));
    }
    assert!(filter.complete());
    assert!(
        !output
            .windows(21)
            .any(|w| w.eq_ignore_ascii_case(b"x-spawn-upgrade-grant"))
    );
    assert!(!contains_bytes(&output, UPGRADE_GRANT_NONCE.as_bytes()));
    // The leading CRLF before the stripped name survives as the previous
    // line's ending and the block still ends with the empty-line CRLF.
    assert!(output.ends_with(b"\r\n\r\n"));
}

/// A spoofed grant line carrying the wrong nonce is forwarded verbatim; the
/// real grant line later in the same stream is still stripped.
#[test]
fn upgrade_grant_filter_forwards_wrong_nonce_and_strips_real_one() {
    let mut stream = upgrade_wire_block("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", UPGRADE_ACCEPT, false);
    // Append the real block's grant+terminator tail after the spoofed block's
    // own terminator: a pipelined/spoof look-alike followed by the real line.
    let real = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, false);
    let real_grant = grant_line(UPGRADE_GRANT_NONCE, b"X-Spawn-Upgrade-Grant");
    let real_at = real
        .windows(real_grant.len())
        .position(|w| w == real_grant)
        .expect("real grant line");
    stream.extend_from_slice(&real[real_at..]);

    let mut filter = UpgradeGrantFilter::new(UPGRADE_GRANT_NONCE);
    let mut output = Vec::new();
    // Feed in awkward 3-byte chunks to exercise holdback restarts.
    let mut offset = 0;
    while offset < stream.len() {
        let end = (offset + 3).min(stream.len());
        output.extend_from_slice(&filter.feed(&stream[offset..end]));
        offset = end;
    }
    assert!(filter.complete());
    // The spoofed wrong-nonce line survives verbatim.
    assert!(contains_bytes(
        &output,
        b"X-Spawn-Upgrade-Grant: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n"
    ));
    // The real nonce never reaches the client.
    assert!(!contains_bytes(&output, UPGRADE_GRANT_NONCE.as_bytes()));
    // Everything except the one real grant line is present in order.
    let mut expected = stream.clone();
    let at = expected
        .windows(real_grant.len())
        .rposition(|w| w == real_grant)
        .expect("the real grant line is the last one");
    expected.drain(at..at + real_grant.len());
    assert_eq!(output, expected);
}

/// A malformed candidate (right name, short nonce, no line ending) is
/// released verbatim and the filter keeps scanning to the real line.
#[test]
fn upgrade_grant_filter_releases_malformed_candidate_verbatim() {
    let mut stream = Vec::new();
    stream.extend_from_slice(b"HTTP/1.1 101 Switching Protocols\r\n");
    stream.extend_from_slice(b"X-Spawn-Upgrade-Grant: short\r\n");
    let real = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, true);
    stream.extend_from_slice(&real);

    let mut filter = UpgradeGrantFilter::new(UPGRADE_GRANT_NONCE);
    let output = filter.feed(&stream);
    assert!(filter.complete());
    assert!(contains_bytes(&output, b"X-Spawn-Upgrade-Grant: short\r\n"));
    assert!(!contains_bytes(&output, UPGRADE_GRANT_NONCE.as_bytes()));
}

/// The ordered handoff end to end on real socket pairs: the begin ask moves
/// the connection to `Upgrading`; the relay pumps the exact `101` block from
/// the bridge side to the client side, scans it, and grants the lease with the
/// frozen client→bridge tail; the bridge end is closed so the handler's
/// upgraded drain reaches EOF.
#[test]
fn ordered_upgrade_handoff_pumps_101_and_grants_lease() {
    let (mut open, mut page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    // Bytes the relay read from the real client but never flushed to the
    // bridge when it froze client→bridge forwarding.
    open.up.keep(b"pipelined-client-tail");
    let mut relay = relay_of(open);

    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    let now = Instant::now();
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        now,
    );
    assert_eq!(
        begin_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("begin ack"),
        Ok(())
    );
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Upgrading(_))
    ));

    // tiny_http writes the 101 (here the test stands in for it on the bridge
    // connector end), grant header last, split across two writes to exercise
    // cross-read state.
    let block = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, true);
    let split = block.len() / 2;
    backend.write_all(&block[..split]).expect("101 part 1");
    relay.turn(0, false, true, Instant::now());
    assert!(
        matches!(relay.connections.get(&0), Some(Connection::Upgrading(_))),
        "the partial block keeps the state"
    );
    backend.write_all(&block[split..]).expect("101 part 2");
    let handoff_deadline = Instant::now() + Duration::from_secs(5);
    while relay.connections.contains_key(&0) && Instant::now() < handoff_deadline {
        relay.turn(0, false, true, Instant::now());
        if relay.connections.contains_key(&0) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(
        !relay.connections.contains_key(&0),
        "the completed handoff consumes the connection across bounded turns"
    );

    let outcome = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("grant outcome");
    let mut lease = match outcome {
        UpgradeOutcome::Granted(lease) => lease,
        UpgradeOutcome::Refused(reason) => panic!("upgrade refused: {reason:?}"),
    };
    assert_eq!(lease.trailing, b"pipelined-client-tail");

    // The browser side received the ordered 101 block with the grant line
    // stripped: accept and subprotocol survive, the internal nonce does not.
    let seen = read_until(&mut page, b"\r\n\r\n");
    let text = String::from_utf8_lossy(&seen);
    assert!(text.starts_with("HTTP/1.1 101"), "{text}");
    assert!(
        text.contains(&format!("Sec-WebSocket-Accept: {UPGRADE_ACCEPT}")),
        "{text}"
    );
    assert!(
        text.contains("Sec-WebSocket-Protocol: spawn-terminal.v1"),
        "{text}"
    );
    assert!(
        !text.contains("X-Spawn-Upgrade-Grant"),
        "the grant header must be stripped from the client block: {text}"
    );
    assert!(
        !text.contains(UPGRADE_GRANT_NONCE),
        "the grant nonce must never reach the browser: {text}"
    );

    // The relay closed its bridge end after the grant: the handler's drain of
    // the tiny_http upgraded stream sees EOF.
    let mut buf = [0_u8; 16];
    let n = backend.read(&mut buf).expect("bridge EOF read");
    assert_eq!(n, 0, "the relay dropped its bridge end");

    // The leased real client socket is the same pair the browser holds.
    lease
        .client
        .set_nonblocking(false)
        .expect("blocking lease socket");
    page.write_all(b"live-client-bytes")
        .expect("browser writes");
    let mut got = Vec::new();
    let mut byte = [0_u8; 1];
    while got.len() < b"live-client-bytes".len() {
        let n = lease.client.read(&mut byte).expect("lease client read");
        assert_eq!(n, 1);
        got.push(byte[0]);
    }
    assert_eq!(got, b"live-client-bytes");
}

/// A begin while the door is draining is refused immediately and the Open
/// connection is left in the relay for ordinary relaying.
#[test]
fn begin_upgrade_refused_while_draining_reinserts_open() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    relay
        .door
        .halt
        .set(Halt::Drain(Duration::from_secs(30)))
        .expect("halt once");

    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, _done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("begin reply"),
        Err(UpgradeRefused::Draining)
    );
    assert!(
        matches!(relay.connections.get(&0), Some(Connection::Open(_))),
        "the Open connection is reinserted"
    );
    // R5 P1-3: the refusal rides the embedded begin channel; there are no
    // id-keyed reply maps left to drain.
}

/// A severed gate (client gone) refuses the begin and keeps the connection
/// state for the normal gone-handling path.
#[test]
fn begin_upgrade_refused_when_gate_severed() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    open.gate.sever();
    let mut relay = relay_of(open);

    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, _done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("begin reply"),
        Err(UpgradeRefused::Severed)
    );
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Open(_))
    ));
}

/// A bridge that ends before the scanned 101 completes fails the handoff with
/// `Missing` and the handler's done receiver gets the refusal.
#[test]
fn upgrade_fails_when_bridge_ends_before_101() {
    let (open, _page, backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    // tiny_http closes its bridge end without a 101.
    drop(backend);
    let end_deadline = Instant::now() + Duration::from_secs(5);
    while relay.connections.contains_key(&0) && Instant::now() < end_deadline {
        relay.turn(0, false, true, Instant::now());
        if relay.connections.contains_key(&0) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(
        !relay.connections.contains_key(&0),
        "the bridge FIN must drive BackendEnded and refuse the upgrade across bounded turns"
    );
    match done_rx.recv_timeout(Duration::from_secs(5)).expect("done") {
        UpgradeOutcome::Refused(reason) => assert_eq!(reason, UpgradeRefused::Missing),
        UpgradeOutcome::Granted(_) => panic!("must not grant without a 101"),
    }
}

/// The real client hangs up while the handoff is in flight (before any 101
/// is pumped): the idle Upgrading client is polled for `PollFlags::IN`, so a
/// clean peer FIN makes the socket readable and `Relay::wait` reports the
/// client source; the turn's bounded client drain reads `Ok(0)` and refuses
/// the handoff `Severed`. (An interest mask of 0 would not surface that FIN
/// on Linux.)
#[test]
fn upgrade_fails_when_client_hangs_up_during_handoff() {
    let (open, page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("begin ack"),
        Ok(())
    );
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Upgrading(_))
    ));

    // The browser side vanishes before the 101 is written.
    drop(page);

    // The next wait must surface the client source: the idle Upgrading
    // client is polled for POLLIN, and a clean peer close makes the socket
    // readable with EOF (the turn's probe then reads Ok(0)).
    let sources = relay.wait().expect("wait after hang-up");
    assert!(
        sources
            .iter()
            .any(|source| matches!(source, Source::Client(0))),
        "expected the hung-up client in ready sources: {sources:?}"
    );

    relay.turn(0, true, false, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "the hung-up handoff is torn down"
    );
    match done_rx.recv_timeout(Duration::from_secs(5)).expect("done") {
        UpgradeOutcome::Refused(reason) => assert_eq!(reason, UpgradeRefused::Severed),
        UpgradeOutcome::Granted(_) => panic!("must not grant to a hung-up client"),
    }
}

/// A client that sends one byte and then closes during the handoff: the
/// bounded drain reads the byte into the frozen tail and then sees the FIN
/// (`Ok(0)`), refusing the handoff `Severed`. Under high libtest fan-out
/// the loopback FIN's receive-side processing can land after the first
/// `Relay::turn` (the product drain resumes on later polls), so the test
/// drives the real turn loop until teardown within a loud bounded deadline
/// instead of assuming the EOF is observed in the first turn.
#[test]
fn upgrade_probe_keeps_byte_before_hangup_then_refuses() {
    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    // One byte followed by FIN. The drain loop keeps the byte and reads EOF
    // as the loopback FIN is processed; under 192-thread fan-out the FIN's
    // receive-side processing can land after this turn's WouldBlock resume,
    // so drive the real turn loop with the same bounded-deadline idiom the
    // over-cap pipeline test uses instead of assuming one turn observes EOF.
    page.write_all(b"Z").expect("browser byte");
    drop(page);

    let drain_deadline = Instant::now() + Duration::from_secs(2);
    while relay.connections.contains_key(&0) && Instant::now() < drain_deadline {
        relay.turn(0, true, false, Instant::now());
        if relay.connections.contains_key(&0) {
            // Yield to the kernel's loopback receive processing instead of
            // busy-spinning; the product resumes its chunk drain on later polls.
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(
        !relay.connections.contains_key(&0),
        "the buffered byte plus the immediate FIN tear the handoff down across bounded turns"
    );
    match done_rx.recv_timeout(Duration::from_secs(5)).expect("done") {
        UpgradeOutcome::Refused(reason) => assert_eq!(reason, UpgradeRefused::Severed),
        UpgradeOutcome::Granted(_) => panic!("must refuse after EOF"),
    }
}

/// A pipelining client sends more than MAX_UPGRADE_TAIL bytes while the
/// handoff is still `Upgrading` (before any 101 is pumped). The bounded
/// chunk drain accumulates the frozen tail across turns and trips the hard
/// cap on the byte past it, refusing `Severed` immediately: the tail never
/// grows unbounded and the relay never spins one byte per poll. A writer
/// thread pushes the payload so loopback buffering cannot deadlock the test.
#[test]
fn upgrade_pipelined_tail_over_cap_is_refused_severed() {
    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    // Well over the 128 KiB cap (plus a margin so the trip is unambiguous).
    let writer = std::thread::spawn(move || {
        let payload = vec![b'Q'; MAX_UPGRADE_TAIL + 4096];
        let _ = page.write_all(&payload);
        // Hold the browser end open briefly so a FIN cannot race the cap
        // verdict; the relay trips long before this sleep ends.
        std::thread::sleep(Duration::from_millis(200));
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    while relay.connections.contains_key(&0) && Instant::now() < deadline {
        relay.turn(0, true, false, Instant::now());
        if relay.connections.contains_key(&0) {
            // Yield to the writer and to the kernel; the real loop blocks in
            // `poll` between turns instead of busy-spinning.
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    writer.join().expect("pipeline writer thread");

    assert!(
        !relay.connections.contains_key(&0),
        "the over-cap pipeline must tear the handoff down within the deadline"
    );
    match done_rx.recv_timeout(Duration::from_secs(5)).expect("done") {
        UpgradeOutcome::Refused(reason) => assert_eq!(reason, UpgradeRefused::Severed),
        UpgradeOutcome::Granted(_) => panic!("an over-cap pipelined tail must be refused"),
    }
}

/// Small pipelined client bytes (no FIN) drained during `Upgrading` are
/// preserved in exact wire order as the grant lease trailing, and the grant
/// still completes normally: the bounded drain reads chunks and sleeps on
/// WouldBlock without losing or reordering a byte.
#[test]
fn upgrade_pipelined_small_tail_preserved_in_order_on_grant() {
    // The client bytes go through the real socket pair (not a preloaded
    // `Pending`) so the turn's bounded drain loop is what reads them.
    let (open, mut page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    // Two writes, deliberately separate, to pin order across read chunks.
    page.write_all(b"first-pipeline-chunk-")
        .expect("pipeline chunk 1");
    page.write_all(b"second-pipeline-chunk")
        .expect("pipeline chunk 2");

    // tiny_http's 101 (grant last, production shape) arrives on the bridge.
    backend
        .write_all(&upgrade_wire_block(
            UPGRADE_GRANT_NONCE,
            UPGRADE_ACCEPT,
            true,
        ))
        .expect("101 block");

    let deadline = Instant::now() + Duration::from_secs(10);
    while relay.connections.contains_key(&0) && Instant::now() < deadline {
        relay.turn(0, true, true, Instant::now());
        if relay.connections.contains_key(&0) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(
        !relay.connections.contains_key(&0),
        "the small-tail handoff must grant within the deadline"
    );

    let mut lease = match done_rx.recv_timeout(Duration::from_secs(5)).expect("done") {
        UpgradeOutcome::Granted(lease) => lease,
        UpgradeOutcome::Refused(reason) => panic!("small pipeline must grant: {reason:?}"),
    };
    assert_eq!(
        lease.trailing, b"first-pipeline-chunk-second-pipeline-chunk",
        "pipelined bytes keep exact order and content as the lease tail"
    );

    // The browser side receives the filtered 101 with the grant stripped.
    let seen = read_until(&mut page, b"\r\n\r\n");
    let text = String::from_utf8_lossy(&seen);
    assert!(text.starts_with("HTTP/1.1 101"), "{text}");
    assert!(
        text.contains(&format!("Sec-WebSocket-Accept: {UPGRADE_ACCEPT}")),
        "{text}"
    );
    assert!(
        text.contains("Sec-WebSocket-Protocol: spawn-terminal.v1"),
        "{text}"
    );
    assert!(
        !text.contains("X-Spawn-Upgrade-Grant") && !text.contains(UPGRADE_GRANT_NONCE),
        "the grant line and nonce must be stripped: {text}"
    );

    // The leased socket is the same pair the browser holds and remains live.
    lease
        .client
        .set_nonblocking(false)
        .expect("blocking lease socket");
    page.write_all(b"after-grant")
        .expect("browser write after grant");
    let mut got = Vec::new();
    let mut byte = [0_u8; 1];
    while got.len() < b"after-grant".len() {
        let n = lease.client.read(&mut byte).expect("lease read");
        assert_eq!(n, 1);
        got.push(byte[0]);
    }
    assert_eq!(got, b"after-grant");
}

/// A header line AFTER `X-Spawn-Upgrade-Grant` must not complete the filter
/// on the grant line's own following CRLF: completion waits for the exact
/// empty-line `\r\n` at a line start, and the trailing header is forwarded
/// verbatim in order (R3.1 exact line termination).
#[test]
fn upgrade_grant_filter_waits_for_empty_line_after_trailing_header() {
    let mut block = Vec::new();
    block.extend_from_slice(b"HTTP/1.1 101 Switching Protocols\r\n");
    block.extend_from_slice(b"Sec-WebSocket-Accept: ");
    block.extend_from_slice(UPGRADE_ACCEPT.as_bytes());
    block.extend_from_slice(b"\r\n");
    let grant = grant_line(UPGRADE_GRANT_NONCE, b"X-Spawn-Upgrade-Grant");
    block.extend_from_slice(&grant);
    let trailing = b"Sec-WebSocket-Protocol: spawn.attach.v1\r\n";
    block.extend_from_slice(trailing);
    block.extend_from_slice(b"\r\n"); // the empty line terminating the block

    let mut expected = block.clone();
    let at = expected
        .windows(grant.len())
        .position(|window| window == grant)
        .expect("the grant line is in the block");
    expected.drain(at..at + grant.len());

    let mut filter = UpgradeGrantFilter::new(UPGRADE_GRANT_NONCE);
    let mut output = Vec::new();
    // Byte-by-byte feed pins the regression point: the LF ending the
    // trailing header is at block.len()-3 (its CR at len-4); the old
    // first-CRLF-after-grant automaton would already be Done there.
    for (i, &byte) in block.iter().enumerate() {
        output.extend_from_slice(&filter.feed(std::slice::from_ref(&byte)));
        if i == block.len() - 3 {
            assert!(
                !filter.complete(),
                "the trailing header's own CRLF must not complete the block"
            );
        }
    }
    assert!(
        filter.complete(),
        "only the final empty-line CRLF completes the filter"
    );
    assert_eq!(output, expected, "exactly the grant line is stripped");
    assert!(
        contains_bytes(&output, trailing),
        "the trailing header is forwarded verbatim: {output:?}"
    );
    let mut expected_suffix = trailing.to_vec();
    expected_suffix.extend_from_slice(b"\r\n");
    assert!(
        output.ends_with(&expected_suffix),
        "the trailing header and the empty line survive in order: {output:?}"
    );
    assert!(
        !contains_bytes(&output, b"X-Spawn-Upgrade-Grant"),
        "the grant name is stripped"
    );
    assert!(
        !contains_bytes(&output, UPGRADE_GRANT_NONCE.as_bytes()),
        "the grant nonce is stripped"
    );
    // After completion every later byte passes through unchanged.
    let payload = b"ws-frame-payload";
    assert_eq!(filter.feed(payload), payload);
    assert!(filter.complete());
}

/// R4 WI-2: the terminal-close sentinel is exactly 45 bytes and the
/// streaming matcher strips it across arbitrary chunk boundaries while
/// releasing mismatched candidate prefixes verbatim (including a mismatch
/// byte that is itself the leading NUL).
#[test]
fn sentinel_filter_matches_exact_marker_across_chunks_and_releases_mismatch() {
    let sentinel = "\x00spawn-close:0123456789abcdef0123456789abcdef";
    assert_eq!(sentinel.len(), CLOSE_SENTINEL_LEN);
    assert_eq!(mint_close_sentinel().len(), CLOSE_SENTINEL_LEN);

    let head = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 27\r\n\r\n";
    let body = b"{\"error\":\"busy: x\"}";
    let trailing = b"TRAILING-BRIDGE-BYTES";
    let mut stream = Vec::new();
    stream.extend_from_slice(head);
    stream.extend_from_slice(body);
    stream.extend_from_slice(sentinel.as_bytes());
    stream.extend_from_slice(trailing);
    let expected_prefix: Vec<u8> = head.iter().chain(body).copied().collect();

    // Byte-by-byte feeding: the marker is withheld and dropped, the prefix
    // reaches the output exactly, and post-marker bytes are dropped.
    let mut filter = SentinelFilter::new(sentinel);
    let mut out = Vec::new();
    for &byte in &stream {
        out.extend_from_slice(&filter.feed(std::slice::from_ref(&byte)));
    }
    assert!(filter.complete());
    assert_eq!(out, expected_prefix);
    assert!(!contains_bytes(&out, b"spawn-close:"));
    assert!(!contains_bytes(&out, trailing));

    // Chunked feeding with a deterministic uneven chunk pattern must yield
    // the identical result (the marker may straddle any boundary).
    let mut filter = SentinelFilter::new(sentinel);
    let mut out = Vec::new();
    let mut pos = 0;
    let mut chunk = 1usize;
    while pos < stream.len() {
        let end = (pos + chunk).min(stream.len());
        out.extend_from_slice(&filter.feed(&stream[pos..end]));
        pos = end;
        chunk = chunk % 7 + 1;
    }
    assert!(filter.complete());
    assert_eq!(out, expected_prefix);

    // A NUL followed by a wrong byte: the held NUL is released verbatim and
    // the mismatch byte (not a NUL) is emitted.
    let mut filter = SentinelFilter::new(sentinel);
    assert_eq!(filter.feed(b"\x00"), Vec::<u8>::new());
    assert_eq!(filter.feed(b"X"), b"\x00X");
    assert!(!filter.complete());

    // A false candidate sharing the full prefix up to the first hex digit is
    // released whole when the digit mismatches; the bytes after it pass.
    let false_candidate = b"\x00spawn-close:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
    assert_eq!(false_candidate.len(), CLOSE_SENTINEL_LEN);
    let mut filter = SentinelFilter::new(sentinel);
    let out = filter.feed(false_candidate);
    assert_eq!(out, false_candidate);
    assert!(!filter.complete());
    // The real marker then strips cleanly with no output.
    assert_eq!(filter.feed(sentinel.as_bytes()), Vec::<u8>::new());
    assert!(filter.complete());

    // A mismatch whose byte is the marker's leading NUL rescans that NUL as
    // a fresh candidate start: the withheld prefix is flushed and the new NUL
    // stays held.
    let mut filter = SentinelFilter::new(sentinel);
    let out = filter.feed(b"\x00spawn-close:\x00");
    assert_eq!(out, b"\x00spawn-close:");
    assert!(!filter.complete());
}

/// R4 required test 3 (WI-2), R5 P1-4 tokenized: a short armed deadline on
/// a connection with EMPTY `down` (no response bytes queued) still severs
/// the stalled client: the earliest token deadline merges into
/// `Open::wake_at`, `expire`/`Open::turn` fire `client_gone`, the gate
/// reaches Severed and the client sees an abortive reset (SO_LINGER=0), not
/// a clean EOF. The RAII guard stays live for the whole exchange; its drop
/// clears only its own token.
#[test]
fn abort_at_with_empty_down_severs_stalled_connection() {
    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let abort = TransportAbort {
        connection: 0,
        gate: Arc::clone(&gate),
        door: Arc::clone(&relay.door),
    };

    let armed_at = Instant::now() + Duration::from_millis(50);
    let abort_guard = abort.arm_abort_at(armed_at);
    let token = abort_guard.token;
    assert!(token >= 1, "tokens come from the process-wide atomic");
    // Mimic one run-loop iteration: the arm ask wakes `wait`; drain the wake
    // byte and deliver the queued ask exactly as the loop does.
    let _ = relay.wait().expect("wake wait");
    while matches!((&relay.woken).read(&mut relay.scratch), Ok(read) if read > 0) {}
    let asks = std::mem::take(&mut *relay.door.asks.lock().unwrap());
    assert_eq!(asks.len(), 1, "the arm produced exactly one ask");
    for (id, ask) in asks {
        relay.asked(id, ask, Instant::now());
    }
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Open(open))
            if open.abort_deadlines == vec![(token, armed_at)]
                && open.earliest_abort_at() == Some(armed_at)
    ));

    // Drive expire + turns until the 50 ms deadline fires (both enforcement
    // points are exercised; the loop is bounded to 5 s).
    let start = Instant::now();
    while !gate.severed() {
        assert!(Instant::now().saturating_duration_since(start) < Duration::from_secs(5));
        relay.expire(Instant::now());
        if gate.severed() {
            break;
        }
        relay.turn(0, false, false, Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        gate.severed(),
        "the tokenized abort deadline must sever the empty-down connection"
    );

    // The real client handle gets an abortive reset with no bytes.
    let (seen, clean) = read_out(&mut page);
    assert!(
        seen.is_empty(),
        "no response bytes may reach the client: {seen:?}"
    );
    assert!(!clean, "SO_LINGER=0 teardown is a reset, not a clean EOF");
}

/// R4 required test 7 (WI-5 P2-1): a clean client FIN arriving while the
/// Upgrading connection has queued filtered `101` bytes and the client write
/// side is blocked (full send buffer) is still surfaced by the OUT|IN mask
/// and drained to `Ok(0)` in the same turn, refusing the handoff `Severed`
/// immediately instead of stalling until the handshake timeout.
#[test]
fn upgrading_fin_with_write_blocked_fails_immediately() {
    let (open, page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    // Fill the relay→client send path until writes WouldBlock, then park a
    // queued filtered tail so the wait mask is OUT|IN.
    let Some(Connection::Upgrading(up)) = relay.connections.get_mut(&0) else {
        panic!("expected the connection to be Upgrading after the begin ack");
    };
    let filled = fill_up(&up.open.client);
    assert!(filled > 0, "the fill must push real bytes");
    up.open.down.keep(b"queued-down-bytes");

    // The real client half-closes its write side: a FIN toward the relay.
    page.shutdown(Shutdown::Write).expect("client FIN");

    let sources = relay.wait().expect("wait after FIN while write-blocked");
    assert!(
        sources
            .iter()
            .any(|source| matches!(source, Source::Client(0))),
        "the OUT|IN mask must surface the FIN client source: {sources:?}"
    );

    relay.turn(0, true, false, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "the FIN drain refuses and removes the handoff"
    );
    match done_rx.recv_timeout(Duration::from_secs(5)).expect("done") {
        UpgradeOutcome::Refused(reason) => assert_eq!(reason, UpgradeRefused::Severed),
        UpgradeOutcome::Granted(_) => panic!("must not grant to a FIN'd write-blocked client"),
    }
}

// ───────────────────── R5 P1-2/P1-3/P1-4/P1-7 regression matrix ─────────────────────

/// Feed one slice through a framing automaton and return the validated bytes
/// it emitted.
fn framing_feed(framing: &mut ClientFraming, input: &[u8]) -> Result<Vec<u8>, FrameError> {
    let mut out = Vec::with_capacity(input.len());
    framing.feed(input, &mut out)?;
    Ok(out)
}

/// Drain the door's wake pipe and deliver every queued ask to the relay,
/// exactly as one `Relay::run` iteration's ask phase does.
fn drain_asks(relay: &mut Relay) {
    while matches!((&relay.woken).read(&mut relay.scratch), Ok(read) if read > 0) {}
    let asks = std::mem::take(&mut *relay.door.asks.lock().unwrap());
    for (id, ask) in asks {
        relay.asked(id, ask, Instant::now());
    }
}

/// R5 P1-2: the 431 refusal is an exact raw wire literal and the header cap
/// trips both in one oversized slice and across uneven chunk boundaries,
/// emitting none of the rejected block.
#[test]
fn framing_431_raw_bytes_are_exact_and_trip_across_chunk_boundaries() {
    let expected = FrameError::HeaderTooLarge.raw_response();
    assert_eq!(
        expected,
        b"HTTP/1.1 431 Request Header Fields Too Large\r\n\
          Content-Type: text/plain; charset=utf-8\r\n\
          Content-Length: 0\r\n\
          Connection: close\r\n\r\n"
    );
    assert!(expected.ends_with(b"\r\n\r\n"));

    let big = vec![b'X'; MAX_RELAY_HEADER_BYTES + 1];
    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    let err = framing.feed(&big, &mut out).unwrap_err();
    assert!(matches!(err, FrameError::HeaderTooLarge));
    assert!(out.is_empty(), "the rejected block emits nothing: {out:?}");

    // The same overflow reached across uneven chunk boundaries.
    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut chunk_index = 0usize;
    let mut tripped = false;
    while pos < big.len() {
        let size = (chunk_index % 13) + 1;
        let end = (pos + size).min(big.len());
        match framing.feed(&big[pos..end], &mut out) {
            Ok(()) => {}
            Err(FrameError::HeaderTooLarge) => {
                tripped = true;
                break;
            }
            Err(other) => panic!("expected HeaderTooLarge, got {other:?}"),
        }
        pos = end;
        chunk_index += 1;
    }
    assert!(tripped, "the cap must trip across chunk boundaries");
    assert!(out.is_empty());
}

/// R5 P1-2: conflicting duplicate Content-Length values are a raw 400 with
/// no forwarded byte; identical duplicates are accepted (tiny_http's
/// first-CL-wins reading is unambiguous when the values agree).
#[test]
fn framing_duplicate_cl_conflict_is_raw_400_but_equal_duplicates_pass() {
    let expected = FrameError::BadRequest.raw_response();
    assert_eq!(
        expected,
        b"HTTP/1.1 400 Bad Request\r\n\
          Content-Type: text/plain; charset=utf-8\r\n\
          Content-Length: 0\r\n\
          Connection: close\r\n\r\n"
    );

    let conflict =
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n";
    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    let err = framing.feed(conflict, &mut out).unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));
    assert!(out.is_empty());

    let equal =
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, equal).expect("equal duplicate CL is unambiguous");
    assert_eq!(out, equal);
    assert!(
        matches!(framing, ClientFraming::Headers { .. }),
        "the five body bytes were consumed and the automaton returned to Headers"
    );
}

/// R5 P1-2: every all-digits CL over the 4 MiB cap (including u128/u64
/// overflow) is a raw 413 carrying the exact 44-byte JSON body with a
/// dynamically correct `Content-Length: 44`; exactly 4 MiB passes.
#[test]
fn framing_cl_caps_are_raw_413_with_exact_json_body() {
    let body = b"{\"error\":\"request content length too large\"}";
    assert_eq!(
        body.len(),
        44,
        "the wire Content-Length is the true body length (the work order's 43 was a miscount)"
    );
    let raw = FrameError::ContentTooLarge { is_head: false }.raw_response();
    assert!(raw.starts_with(b"HTTP/1.1 413 Payload Too Large\r\n"));
    assert!(contains_bytes(
        &raw,
        b"Content-Type: application/json; charset=utf-8\r\n"
    ));
    assert!(contains_bytes(&raw, b"Content-Length: 44\r\n"));
    assert!(contains_bytes(&raw, b"Connection: close\r\n\r\n"));
    assert!(raw.ends_with(body));

    let bad_values: &[&[u8]] = &[
        b"4194305",                                 // MAX_RELAY_CONTENT_LENGTH + 1
        b"999999999999999999999999999999999999999", // 40 nines: u128 overflow
        b"18446744073709551616",                    // u64::MAX + 1
    ];
    for value in bad_values {
        let request = format!(
            "POST /ticket HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
            std::str::from_utf8(value).unwrap()
        )
        .into_bytes();
        let mut framing = ClientFraming::new();
        let mut out = Vec::new();
        let err = framing.feed(&request, &mut out).unwrap_err();
        assert!(
            matches!(err, FrameError::ContentTooLarge { .. }),
            "CL {value:?} must be a raw 413, got {err:?}"
        );
        assert!(
            out.is_empty(),
            "CL {value:?} rejected bytes must not be forwarded: {out:?}"
        );
    }

    // Exactly at the cap with no body in the slice: accepted and parked as
    // a FixedBody of the cap size.
    let boundary = b"POST /ticket HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4194304\r\n\r\n";
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, boundary).expect("CL exactly at the cap passes");
    assert_eq!(out, boundary);
    assert!(
        matches!(
            framing,
            ClientFraming::FixedBody { remaining }
                if remaining == MAX_RELAY_CONTENT_LENGTH
        ),
        "boundary CL must enter FixedBody with the full cap remaining"
    );
}

/// R5 P1-2: the chunked automaton tracks size/data/CRLF/trailer states and
/// forwards every validated byte verbatim; non-hex, 2^64-overflow and
/// over-long size lines fail closed 400.
#[test]
fn framing_chunked_valid_tracker_and_rejects_bad_or_oversize_size_line() {
    let header = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    let mut framing = ClientFraming::new();
    let mut out = framing_feed(&mut framing, header).expect("TE header accepted");
    assert!(matches!(framing, ClientFraming::ChunkedSize { .. }));

    out.extend_from_slice(&framing_feed(&mut framing, b"4\r\n").expect("size line"));
    assert!(matches!(
        framing,
        ClientFraming::ChunkedData { remaining: 4 }
    ));

    out.extend_from_slice(&framing_feed(&mut framing, b"Wiki").expect("chunk data"));
    assert!(matches!(
        framing,
        ClientFraming::ChunkedChunkCrlf { seen_cr: false }
    ));

    out.extend_from_slice(&framing_feed(&mut framing, b"\r\n").expect("chunk CRLF"));
    assert!(matches!(framing, ClientFraming::ChunkedSize { .. }));

    out.extend_from_slice(
        &framing_feed(&mut framing, b"0\r\n\r\n").expect("last chunk and trailer end"),
    );
    assert!(matches!(framing, ClientFraming::Headers { .. }));

    let expected = [
        header.as_slice(),
        b"4\r\n".as_slice(),
        b"Wiki".as_slice(),
        b"\r\n".as_slice(),
        b"0\r\n\r\n".as_slice(),
    ]
    .concat();
    assert_eq!(
        out, expected,
        "every validated chunk byte is forwarded verbatim"
    );

    // Non-hex size line.
    let mut framing = ClientFraming::new();
    framing.feed(header, &mut Vec::new()).unwrap();
    let mut out = Vec::new();
    let err = framing.feed(b"ZZ\r\n", &mut out).unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));
    assert!(out.is_empty());

    // Hex size 2^64 overflows u64 (and usize on a 64-bit target).
    let mut framing = ClientFraming::new();
    framing.feed(header, &mut Vec::new()).unwrap();
    let err = framing
        .feed(b"10000000000000000\r\n", &mut Vec::new())
        .unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));

    // A size line longer than MAX_CHUNK_SIZE_LINE with no LF yet.
    let mut framing = ClientFraming::new();
    framing.feed(header, &mut Vec::new()).unwrap();
    let long_line = vec![b'a'; MAX_CHUNK_SIZE_LINE + 1];
    let err = framing.feed(&long_line, &mut Vec::new()).unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));
}

/// R5 P1-2: a first Connection value containing `upgrade` (case-insensitive
/// substring, mirroring tiny_http) enters Passthrough and every later byte
/// passes untouched; ordinary CL pipelining returns to Headers between
/// requests with exact same-slice accounting.
#[test]
fn framing_upgrade_connection_enters_passthrough_and_pipeline_cl_reuses_headers() {
    let upgrade = b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\r\nWS-FRAME-BYTES";
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, upgrade).expect("upgrade block valid");
    assert_eq!(out, upgrade);
    assert!(matches!(framing, ClientFraming::Passthrough));
    let later = framing_feed(&mut framing, b"\x81\x8eabc").expect("passthrough bytes");
    assert_eq!(later, b"\x81\x8eabc");

    let pipeline = b"POST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhelloGET /b HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, pipeline).expect("pipeline valid");
    assert_eq!(out, pipeline);
    assert!(matches!(framing, ClientFraming::Headers { .. }));
}

/// R5 P1-2: a header block whose terminator has not arrived is buffered with
/// zero output, then released verbatim when the final CRLF pair arrives.
#[test]
fn framing_incomplete_header_block_buffers_without_output() {
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, b"GET / HTTP/1.1\r\nHost: x\r\n").expect("partial header");
    assert!(out.is_empty());
    assert!(matches!(framing, ClientFraming::Headers { .. }));
    let out = framing_feed(&mut framing, b"\r\n").expect("terminator completes the block");
    assert_eq!(out, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
}

/// R5 P1-2 end-to-end over a real door: an over-cap CL gets the exact 413
/// raw wire bytes and a clean close, the peer entry is removed, and the
/// request never reaches tiny_http.
#[test]
fn framing_real_socket_413_wire_is_exact_and_never_reaches_tiny_http() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(b"POST /ticket HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4194305\r\n\r\n")
        .expect("write oversized CL");
    let (seen, clean) = read_out(&mut client);
    assert_eq!(
        seen,
        FrameError::ContentTooLarge { is_head: false }.raw_response()
    );
    assert!(
        clean,
        "the raw refusal is followed by a clean close in order"
    );
    eventually("the peer entry is removed after the refusal", || {
        clients(&server) == 0
    });
    let late = server
        .recv_timeout(Duration::from_millis(400))
        .expect("recv_timeout works");
    assert!(
        late.is_none(),
        "the rejected request must never reach tiny_http"
    );
}

/// R5 P1-2 end-to-end: conflicting duplicate CL over a real socket yields the
/// exact raw 400 with `Connection: close`, one status line, peer removal and
/// no tiny_http request.
#[test]
fn framing_real_socket_duplicate_cl_is_raw_400_and_never_reaches_tiny_http() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(
            b"POST /ticket HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n",
        )
        .expect("write conflicting CL");
    let (seen, clean) = read_out(&mut client);
    assert_eq!(seen, FrameError::BadRequest.raw_response());
    assert!(clean);
    let text = String::from_utf8_lossy(&seen);
    assert_eq!(
        text.matches("HTTP/1.1").count(),
        1,
        "exactly one status line: {text}"
    );
    assert!(text.contains("Connection: close"));
    eventually("the peer entry is removed after the refusal", || {
        clients(&server) == 0
    });
    assert!(
        server
            .recv_timeout(Duration::from_millis(300))
            .unwrap()
            .is_none(),
        "the rejected request must never reach tiny_http"
    );
}

/// R5 P1-2 end-to-end across relay reads: 69632 header bytes without a
/// terminator trip the 64 KiB accumulator cap on the second read and the
/// client receives the exact raw 431.
#[test]
fn framing_real_socket_oversized_header_is_raw_431_across_reads() {
    let server = door();
    let mut client = connect(&server);
    client
        .write_all(&vec![b'A'; MAX_RELAY_HEADER_BYTES + 4096])
        .expect("write oversized header");
    let (seen, clean) = read_out(&mut client);
    assert_eq!(seen, FrameError::HeaderTooLarge.raw_response());
    assert!(clean);
    let text = String::from_utf8_lossy(&seen);
    assert_eq!(text.matches("HTTP/1.1").count(), 1);
    assert!(text.starts_with("HTTP/1.1 431"), "{text}");
    eventually("the peer entry is removed after the refusal", || {
        clients(&server) == 0
    });
}

/// R5 P1-2: a refused client does not poison the door — a subsequent good
/// client's request reaches tiny_http and is answered normally.
#[test]
fn framing_refusal_leaves_the_door_healthy_for_the_next_client() {
    let server = door();
    {
        let mut bad = connect(&server);
        bad.write_all(
            b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
        )
        .unwrap();
        let (seen, clean) = read_out(&mut bad);
        assert_eq!(seen, FrameError::BadRequest.raw_response());
        assert!(clean);
        eventually("the bad peer is removed", || clients(&server) == 0);
    }
    let mut good = connect(&server);
    good.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let request = server
        .recv()
        .expect("the healthy request still reaches tiny_http");
    request
        .respond(Response::from_string("ok"))
        .expect("the healthy request is answered");
    let (seen, clean) = read_out(&mut good);
    let text = String::from_utf8_lossy(&seen);
    assert!(clean, "the healthy client gets a clean close");
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.ends_with("ok"), "{text}");
    eventually("the good peer is removed", || clients(&server) == 0);
}

/// R5 P1-2 positive integration: a valid CL request followed by a pipelined
/// close request in one write is forwarded in order to tiny_http; both
/// answers come back in request order and the connection closes cleanly.
#[test]
fn framing_real_socket_forwards_valid_cl_and_pipelined_requests_in_order() {
    let server = door();
    let mut client = connect(&server);
    let pipeline = b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhelloGET /second HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    client.write_all(pipeline).expect("pipeline write");

    let first = server.recv().expect("first pipelined request");
    let second = server.recv().expect("second pipelined request");
    first
        .respond(Response::from_string("one"))
        .expect("answer one");
    second
        .respond(Response::from_string("two"))
        .expect("answer two");

    let (seen, clean) = read_out(&mut client);
    let text = String::from_utf8_lossy(&seen);
    assert!(clean, "both answers and the final close arrive cleanly");
    assert!(text.contains("HTTP/1.1 200"), "{text}");
    let at_one = text.find("one").expect("first body");
    let at_two = text.find("two").expect("second body");
    assert!(at_one < at_two, "answers stay in request order: {text}");
    eventually("the peer is removed after the close", || {
        clients(&server) == 0
    });
}

/// R5 P1-2 ordering: when the rejected request shares a read slice with a
/// validated earlier pipelined request, the earlier bytes reach the bridge
/// first; the raw refusal is parked and flushed only at BackendEnded, after
/// the earlier backend response — never before it.
#[test]
fn deferred_framing_reject_is_delivered_after_earlier_backend_response() {
    let first_req = b"GET /first HTTP/1.1\r\nHost: x\r\n\r\n";
    let bad_req =
        b"POST /x HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n";
    let combined = [first_req.as_slice(), bad_req.as_slice()].concat();

    let (mut open, mut page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    // The relayed fixture defaults to Passthrough for the legacy byte tests;
    // this test exercises the real R5 automaton.
    open.framing = ClientFraming::new();
    let mut relay = relay_of(open);

    page.write_all(&combined)
        .expect("write the pipelined slice");
    // The relay-side client socket is the nonblocking end of a loopback
    // pair; wait for the pipelined bytes to be readable before the parsing
    // turn so a scheduler deferral cannot make it observe WouldBlock first
    // (the same ready() idiom used for the bridge waits).
    let client_socket = match relay.connections.get(&0) {
        Some(Connection::Open(open)) => &open.client,
        _ => panic!("the client connection must be Open before the first F6c turn"),
    };
    ready(client_socket, PollFlags::IN);
    relay.turn(0, true, false, Instant::now());

    let Some(Connection::Open(open)) = relay.connections.get(&0) else {
        panic!("the connection stays Open with a parked reject");
    };
    assert!(
        open.pending_reject.is_some(),
        "the conflict after a validated prefix must park the refusal"
    );

    // The validated first request reached the fake tiny_http, and the
    // end-of-turn freeze shut the relay→bridge write after the empty up
    // backlog drained.
    let mut first = Vec::new();
    backend
        .read_to_end(&mut first)
        .expect("read the forwarded prefix");
    assert_eq!(first, first_req);

    // tiny_http answers the first request; the relay pumps it to the page.
    let fake200 = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
    backend.write_all(fake200).expect("fake backend answer");
    relay.turn(0, false, true, Instant::now());

    // tiny_http ends its side: BackendEnded flushes the parked 400 AFTER
    // the already-pumped 200 bytes. Under high libtest fan-out the loopback
    // FIN can land after this turn's non-blocking bridge read (WouldBlock),
    // so re-pump the real turn loop until ordered flush/teardown or a loud
    // bounded deadline — the same idiom as the upgrade-probe drain above.
    drop(backend);
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < drain_deadline {
        let in_pump = matches!(
            relay.connections.get(&0),
            Some(Connection::Open(_) | Connection::Rejecting(_))
        );
        if !in_pump {
            break;
        }
        let client_ready = matches!(relay.connections.get(&0), Some(Connection::Rejecting(_)));
        relay.turn(0, client_ready, true, Instant::now());
        if matches!(
            relay.connections.get(&0),
            Some(Connection::Open(_) | Connection::Rejecting(_))
        ) {
            // Yield to the kernel's loopback receive processing instead of
            // busy-spinning; the product resumes its drain on later polls.
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(
        matches!(relay.connections.get(&0), Some(Connection::Tail(_)) | None),
        "the pump ends at the ordered Tail/teardown, not still Open/Rejecting"
    );

    let (seen, clean) = read_out(&mut page);
    let expected = [
        fake200.as_slice(),
        FrameError::BadRequest.raw_response().as_slice(),
    ]
    .concat();
    assert_eq!(seen, expected, "the 200 must precede the parked 400");
    assert!(
        clean,
        "BackendEnded closes the client in order after the flush"
    );
}

/// R5 P1-3: two concurrent terminal closes on one connection carry their
/// own embedded ack channels; the first moves the connection to Closing and
/// gets Ok, the second gets Err without any id-keyed map slot clobbering.
#[test]
fn two_concurrent_terminal_closes_use_embedded_acks_without_map_clobber() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);

    let (ack1_tx, ack1_rx) = mpsc::channel::<Result<(), ()>>();
    let (ack2_tx, ack2_rx) = mpsc::channel::<Result<(), ()>>();
    relay.asked(
        0,
        Ask::BeginTerminalClose {
            sentinel: mint_close_sentinel(),
            deadline: Instant::now() + Duration::from_secs(30),
            ack: ack1_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        ack1_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(()),
        "the first begin transitions to Closing"
    );
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Closing(_))
    ));

    relay.asked(
        0,
        Ask::BeginTerminalClose {
            sentinel: mint_close_sentinel(),
            deadline: Instant::now() + Duration::from_secs(30),
            ack: ack2_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        ack2_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Err(()),
        "a second begin on a Closing connection is refused on its own channel"
    );
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Closing(_))
    ));
}

/// R5 P1-3: the production handle path `TransportAbort::begin_terminal_close`
/// mints the sentinel, sends the embedded-ack ask and blocks on its channel;
/// a test thread pumping `drain_asks` completes the handshake and returns
/// the exact 45-byte sentinel while the relay holds Connection::Closing.
#[test]
fn terminal_close_handle_uses_embedded_ack_channel() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let abort = TransportAbort {
        connection: 0,
        gate: Arc::clone(&gate),
        door: Arc::clone(&relay.door),
    };

    let worker = std::thread::spawn(move || {
        abort.begin_terminal_close(Instant::now() + Duration::from_secs(5))
    });
    let start = Instant::now();
    while !worker.is_finished() {
        drain_asks(&mut relay);
        assert!(
            Instant::now().saturating_duration_since(start) < Duration::from_secs(5),
            "the embedded-ack handshake must complete promptly"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let sentinel = worker
        .join()
        .expect("the handle thread must not panic")
        .expect("the relay acks the terminal close");
    assert_eq!(sentinel.len(), CLOSE_SENTINEL_LEN);
    assert!(
        sentinel.starts_with('\0'),
        "the sentinel carries its NUL marker"
    );
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Closing(_))
    ));
}

/// R5 P1-4: two RAII guards mint distinct process-unique tokens; the relay
/// keeps both `(token, deadline)` entries; dropping one guard clears only
/// its own token via its embedded Clear ask; dropping the second empties
/// the set.
#[test]
fn abort_at_guards_have_independent_tokens_and_clear_only_theirs() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let abort = TransportAbort {
        connection: 0,
        gate: Arc::clone(&gate),
        door: Arc::clone(&relay.door),
    };

    let d1 = Instant::now() + Duration::from_secs(30);
    let d2 = Instant::now() + Duration::from_mins(1);
    let g1 = abort.arm_abort_at(d1);
    let g2 = abort.arm_abort_at(d2);
    assert_ne!(g1.token, g2.token, "tokens are process-unique");
    assert!(g2.token > g1.token, "tokens come from a monotonic atomic");
    assert!(
        NEXT_ABORT_TOKEN.load(Ordering::Relaxed) > g2.token,
        "the atomic has advanced past every minted token"
    );

    drain_asks(&mut relay);
    let Some(Connection::Open(open)) = relay.connections.get(&0) else {
        panic!("the connection stays Open with two deadlines");
    };
    assert_eq!(open.abort_deadlines.len(), 2);
    assert!(open.abort_deadlines.contains(&(g1.token, d1)));
    assert!(open.abort_deadlines.contains(&(g2.token, d2)));
    assert_eq!(open.earliest_abort_at(), Some(d1));

    drop(g1);
    drain_asks(&mut relay);
    let Some(Connection::Open(open)) = relay.connections.get(&0) else {
        panic!("the connection stays Open after one clear");
    };
    assert_eq!(
        open.abort_deadlines,
        vec![(g2.token, d2)],
        "the first guard's Clear must remove only its own token"
    );

    drop(g2);
    drain_asks(&mut relay);
    let Some(Connection::Open(open)) = relay.connections.get(&0) else {
        panic!("the connection stays Open after the second clear");
    };
    assert!(
        open.abort_deadlines.is_empty(),
        "the second guard clears its own token: {:?}",
        open.abort_deadlines
    );
}

/// R5 P1-4: the deadline set is capped at MAX_ABORT_DEADLINES; overflow
/// evicts the entry with the latest deadline (with strictly increasing
/// deadlines the newest arms are evicted, leaving the oldest 32).
#[test]
fn abort_deadline_set_caps_at_32_evicting_latest_deadline() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let base = Instant::now();
    for token in 1000..1034u64 {
        let until = base + Duration::from_secs((token - 1000) + 1);
        relay.asked(0, Ask::AbortAt { token, until }, base);
    }
    let Some(Connection::Open(open)) = relay.connections.get(&0) else {
        panic!("the connection stays Open");
    };
    assert_eq!(open.abort_deadlines.len(), MAX_ABORT_DEADLINES);
    let tokens: Vec<u64> = open
        .abort_deadlines
        .iter()
        .map(|(token, _)| *token)
        .collect();
    for token in 1000..1032u64 {
        assert!(
            tokens.contains(&token),
            "the oldest deadline {token} is retained"
        );
    }
    assert!(!tokens.contains(&1032), "the 33rd arm is evicted");
    assert!(!tokens.contains(&1033), "the 34th arm is evicted");
    assert_eq!(
        open.earliest_abort_at(),
        Some(base + Duration::from_secs(1))
    );
}

/// R5 P1-7: the Closing deadline verdict is true only once the hard deadline
/// passed OR the carried stream deadline expired; a fresh future deadline
/// with an unbounded stream is still live.
#[test]
fn closing_deadline_verdict_uses_deadline_or_stream_expiry() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let closing = Closing {
        open,
        filter: SentinelFilter::new(&mint_close_sentinel()),
        deadline: Instant::now() + Duration::from_secs(30),
    };
    assert!(!closing_deadline_passed(&closing));

    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let expired_deadline = Closing {
        open,
        filter: SentinelFilter::new(&mint_close_sentinel()),
        deadline: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
    };
    assert!(closing_deadline_passed(&expired_deadline));

    let past_stream = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    let (open, _page, _backend) = relayed(
        StreamDeadline::Monotonic {
            closes_at: past_stream,
        },
        b"",
    );
    let stream_expired = Closing {
        open,
        filter: SentinelFilter::new(&mint_close_sentinel()),
        deadline: Instant::now() + Duration::from_secs(30),
    };
    assert!(
        closing_deadline_passed(&stream_expired),
        "an expired carried stream deadline must also pass the Closing verdict"
    );
}

/// R5 P1-7 end-to-end sweep: a Closing whose hard deadline is 30 ms out is
/// reaped by `Relay::expire`; the client sees an abortive reset with no
/// terminal bytes (the response was never pumped).
#[test]
fn expired_closing_deadline_resets_client_via_expire_sweep() {
    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let (ack_tx, ack_rx) = mpsc::channel::<Result<(), ()>>();
    relay.asked(
        0,
        Ask::BeginTerminalClose {
            sentinel: mint_close_sentinel(),
            deadline: Instant::now() + Duration::from_millis(30),
            ack: ack_tx,
        },
        Instant::now(),
    );
    assert_eq!(ack_rx.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(()));
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Closing(_))
    ));

    let start = Instant::now();
    while !gate.severed() {
        assert!(
            Instant::now().saturating_duration_since(start) < Duration::from_secs(5),
            "the expire sweep must reap the overdue Closing"
        );
        relay.expire(Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }
    let (seen, clean) = read_out(&mut page);
    assert!(
        seen.is_empty(),
        "no terminal bytes reach the reset client: {seen:?}"
    );
    assert!(
        !clean,
        "deadline expiry resets with SO_LINGER=0, not a clean EOF"
    );
}

// ───────────── R6 Codex CR R5 parity teeth (P1-1/P1-3/P1-4/P1-5/P2-4) ─────────────

/// R6 P1-3 parity with chunked_transfer 1.5.0 (the decoder tiny_http 0.12
/// uses): after the zero chunk size line `0\r\n` there is NO trailer
/// section — the only legal continuation is the literal final CRLF
/// `\r\n`, after which the automaton returns to Headers and a pipelined
/// follow-up request parses in the same slice or a later feed. The old R5
/// multi-line-trailer behavior is intentionally removed.
#[test]
fn r6_chunked_zero_final_crlf_then_pipeline_ok_across_feeds_and_one_slice() {
    let header = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    let zero_final = b"0\r\n\r\n";
    let followup = b"GET /next HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";

    // Uneven feeds: header, `0\r\n`, the final CR, the final LF, follow-up.
    let mut framing = ClientFraming::new();
    let mut emitted = Vec::new();
    for chunk in [
        header.as_slice(),
        b"0\r\n".as_slice(),
        b"\r".as_slice(),
        b"\n".as_slice(),
        followup.as_slice(),
    ] {
        emitted.extend_from_slice(
            &framing_feed(&mut framing, chunk).expect("valid final CRLF + pipeline"),
        );
    }
    let expected: Vec<u8> = [header.as_slice(), zero_final, followup].concat();
    assert_eq!(
        emitted, expected,
        "every validated final-CRLF/pipeline byte is forwarded exactly once"
    );
    assert!(
        matches!(framing, ClientFraming::Headers { .. }),
        "the final CRLF returns to Headers"
    );

    let more = b"GET /again HTTP/1.1\r\nHost: x\r\n\r\n";
    let out = framing_feed(&mut framing, more).expect("a later request parses cleanly");
    assert_eq!(out, more);

    // The whole sequence in ONE slice exercises the outer re-drive loop and
    // the zero-copy ChunkedSize/Headers paths.
    let whole: Vec<u8> = [header.as_slice(), zero_final, followup].concat();
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, &whole).expect("one-slice final CRLF + pipeline");
    assert_eq!(out, whole);
    assert!(matches!(framing, ClientFraming::Headers { .. }));

    // `0\r\n\r\n` with NO follow-up in one slice is the canonical end.
    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    framing.feed(header, &mut out).unwrap();
    framing
        .feed(zero_final, &mut out)
        .expect("canonical zero-chunk final CRLF");
    assert_eq!(out, [header.as_slice(), zero_final].concat());
    assert!(matches!(framing, ClientFraming::Headers { .. }));
}

/// R6 P1-3 required teeth: any non-empty trailer-shaped continuation after
/// `0\r\n` is a raw 400 BEFORE the offending byte is forwarded — a real
/// trailer field (`X-Foo: bar\r\n\r\n`), a whitespace-only line
/// (`"   \r\n"`), and the same shapes split across feeds.
#[test]
fn r6_chunked_nonempty_or_whitespace_trailer_is_raw_400() {
    let prefix = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n";

    // A genuine trailer field: chunked_transfer 1.5.0 cannot parse it.
    let mut framing = ClientFraming::new();
    framing_feed(&mut framing, prefix).expect("reach ChunkedFinalCrlf");
    assert!(matches!(
        framing,
        ClientFraming::ChunkedFinalCrlf { seen_cr: false }
    ));
    let mut out = Vec::new();
    let err = framing.feed(b"X-Foo: bar\r\n\r\n", &mut out).unwrap_err();
    assert!(
        matches!(err, FrameError::BadRequest),
        "trailer field: {err:?}"
    );
    assert!(out.is_empty(), "the trailer byte is not forwarded: {out:?}");

    // Whitespace-only line as the first final-CRLF byte.
    let mut framing = ClientFraming::new();
    framing_feed(&mut framing, prefix).expect("reach ChunkedFinalCrlf");
    let mut out = Vec::new();
    let err = framing.feed(b"   \r\n", &mut out).unwrap_err();
    assert!(
        matches!(err, FrameError::BadRequest),
        "whitespace final line: {err:?}"
    );
    assert!(out.is_empty());

    // Whitespace after a cross-slice CR already consumed: the next byte is
    // a space where LF is required.
    let mut framing = ClientFraming::new();
    framing_feed(&mut framing, prefix).expect("reach ChunkedFinalCrlf");
    framing_feed(&mut framing, b"\r").expect("the final CR is valid");
    let err = framing.feed(b" ", &mut Vec::new()).unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));

    // The exact old R5 multi-trailer wire shape is now rejected whole.
    let old_trailers = [
        prefix.as_slice(),
        b"X-Foo: bar\r\n".as_slice(),
        b"X-Baz: qux\r\n".as_slice(),
        b"\r\n".as_slice(),
    ]
    .concat();
    let mut framing = ClientFraming::new();
    let err = framing.feed(&old_trailers, &mut Vec::new()).unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));

    assert!(
        FrameError::BadRequest
            .raw_response()
            .starts_with(b"HTTP/1.1 400")
    );
}

/// R6 P1-3: a bare CR inside a chunk extension / size line (after the
/// mandatory trailing CRLF's CR is stripped) is a raw 400. The vector
/// `1;x\ry\r\n` carries a stray CR in the extension and must fail the
/// strict size-line grammar before the line is forwarded.
#[test]
fn r6_chunked_bare_cr_in_extension_is_raw_400() {
    let vectors: &[&[u8]] = &[
        b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1;x\ry\r\n",
        b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1;foo\rbar\r\n",
        b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX\r\n",
    ];
    for msg in vectors {
        let mut framing = ClientFraming::new();
        let mut out = Vec::new();
        let err = framing.feed(msg, &mut out).unwrap_err();
        assert!(
            matches!(err, FrameError::BadRequest),
            "bare-CR chunk shape {msg:?}: {err:?}"
        );
        // Only the accepted header block may be in `out`; the bad size/final
        // line bytes are never emitted.
        assert!(
            !out.windows(2).any(|w| w == b"\r\n") || out.starts_with(b"POST /c"),
            "unexpected forwarded prefix: {out:?}"
        );
    }

    // A legitimate extension with a semicolon and OWS still parses and the
    // chunk data + final CRLF pass byte-exact.
    let ok = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1;ext=ok\r\na\r\n0\r\n\r\n";
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, ok).expect("valid chunk extension");
    assert_eq!(out, ok);
    assert!(matches!(framing, ClientFraming::Headers { .. }));
}

/// R6 P1-5 linear framing teeth: 2000 small chunks (`1\r\na\r\n`) followed
/// by `0\r\n\r\n` in ONE slice must parse exactly, emit the entire input
/// verbatim, and return to Headers — the ChunkedSize path scans the LF in
/// the input without extending the accumulator past it (no O(n²) copy).
#[test]
fn r6_linear_2000_chunks_in_one_slice_parse_exactly() {
    let header = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    let mut body = Vec::with_capacity(2000 * 5 + 5);
    for _ in 0..2000 {
        body.extend_from_slice(b"1\r\n");
        body.push(b'a');
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\n\r\n");
    let mut whole = Vec::from(header.as_slice());
    whole.extend_from_slice(&body);

    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    framing.feed(header, &mut out).expect("header accepted");
    let before = out.len();
    framing
        .feed(&body, &mut out)
        .expect("2000 chunks + final CRLF in one slice");
    assert_eq!(out.len(), whole.len());
    assert_eq!(out, whole, "every chunk byte is forwarded verbatim");
    assert_eq!(out[before..], body);
    assert!(matches!(framing, ClientFraming::Headers { .. }));

    // The same mega-slice including the header in a single feed (outer
    // re-drive across every state transition) is exact too.
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, &whole).expect("whole mega message");
    assert_eq!(out, whole);
    assert!(matches!(framing, ClientFraming::Headers { .. }));
}

/// R6 P1-5 header terminator located across the buf/input boundary and
/// wholly inside a fresh input slice both parse and emit the exact block,
/// including a pipelined follow-up.
#[test]
fn r6_header_terminator_crosses_buffer_boundary_and_pipelines() {
    // Split right after `Host: x\r\n`: the missing empty line `\r\n` is the
    // whole second slice (cross-boundary double CRLF).
    let first = b"GET / HTTP/1.1\r\nHost: x\r\n";
    let second = b"\r\n";
    let mut framing = ClientFraming::new();
    assert!(framing_feed(&mut framing, first).unwrap().is_empty());
    let out = framing_feed(&mut framing, second).expect("cross-boundary terminator");
    assert_eq!(out, b"GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(matches!(framing, ClientFraming::Headers { .. }));

    // Partial last header line in buf; the terminator AND a pipelined
    // request arrive wholly in the new slice.
    let prefix = b"GET / HTTP/1.1\r\nHost: x";
    let rest = b"\r\n\r\nGET /next HTTP/1.1\r\nHost: y\r\n\r\n";
    let mut framing = ClientFraming::new();
    assert!(framing_feed(&mut framing, prefix).unwrap().is_empty());
    let out = framing_feed(&mut framing, rest).expect("terminator wholly in input + pipeline");
    let expected: Vec<u8> = [prefix.as_slice(), rest].concat();
    assert_eq!(out, expected);
    assert!(matches!(framing, ClientFraming::Headers { .. }));
    let follow = b"GET /again HTTP/1.1\r\nHost: z\r\n\r\n";
    assert_eq!(framing_feed(&mut framing, follow).unwrap(), follow);
}

/// R6 P1-1 header-line byte parity with tiny_http's `Header::from_str` /
/// `HeaderField::FromStr` (common.rs:229-235 rejects whitespace inside the
/// field name and non-ASCII) plus the R6 control-byte guard. Every header
/// line after the request line rejects C0 controls other than TAB (VT/FF/
/// NUL/CR/LF) and bytes >= 0x7f (DEL / non-ASCII) with a raw 400 before
/// forwarding. The request line itself stays lenient for the hostile-legacy
/// path (covered by `r5steer_request_line_bare_cr_lf_passes_routing_header_rejects`).
#[test]
fn r6_header_line_control_bytes_and_spaced_field_name_are_raw_400() {
    let bad_lines: &[&[u8]] = &[
        b"X-Bad: v\x0b",    // VT at end of a header line
        b"X-Bad: v\x0c",    // FF
        b"X-Bad: v\x00",    // NUL
        b"X-Bad: v\x7f",    // DEL
        b"X-Bad: \xff",     // non-ASCII value byte
        b"X-B\x01ad: v",    // C0 inside the field name
        b"HeaderName : 1",  // SP before the colon -> HeaderField parse error
        b"Header\tName: 1", // HT inside the field name
        b"X-Bad : v",       // SP before colon
        b"X-Bad\t: v",      // HT before colon
        b": value",         // empty field name
        b"X-Bad",           // no colon at all
    ];
    for bad in bad_lines {
        let mut msg = Vec::from(b"GET / HTTP/1.1\r\nHost: x\r\n");
        msg.extend_from_slice(bad);
        msg.extend_from_slice(b"\r\n\r\n");
        let mut framing = ClientFraming::new();
        let mut out = Vec::new();
        let err = framing.feed(&msg, &mut out).unwrap_err();
        assert!(
            matches!(err, FrameError::BadRequest),
            "bad header line {bad:?} must be raw 400, got {err:?}"
        );
        // Nothing of the rejected header block is forwarded.
        assert!(
            out.is_empty() || !contains_bytes(&out, bad),
            "rejected header bytes leaked downstream for {bad:?}: {out:?}"
        );
    }

    // Positive parity: TAB/SP OWS around field values is trimmed exactly as
    // tiny_http's `v.trim()` (ASCII whitespace), and a TAB inside the VALUE
    // (after the colon, surrounded by OWS) is legal.
    let ok = b"GET / HTTP/1.1\r\nHost: x\r\nX-Trim: \t  value  \t\r\nX-Tab-Val: a\tb\r\n\r\n";
    let routing = parse_header_routing(&ok[..ok.len() - 4]).expect("OWS/TAB values accepted");
    assert!(!routing.connection_close);
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, ok).expect("lenient OWS values parse");
    assert_eq!(out, ok);
    assert!(matches!(framing, ClientFraming::Headers { .. }));

    // The exact `HeaderName : 1` wire shape from the Codex finding pins the
    // 400 contract end-to-end through the raw response.
    let wire = b"GET / HTTP/1.1\r\nHeaderName : 1\r\n\r\n";
    let err = parse_header_routing(&wire[..wire.len() - 4]).unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));
    assert!(contains_bytes(
        &FrameError::BadRequest.raw_response(),
        b"HTTP/1.1 400 Bad Request"
    ));
}

/// R6 P2-4 + P1-4 predicate table (R7 P2-4 migrated to
/// `RequestLineInfo::parse`): the request-line facts (HEAD token with the
/// R7 byte-trim set SP/HT/VT/FF/CR/LF; HTTP/1.0 third token; the
/// tiny_http WrongRequestLine reject set) and
/// `tiny_http_connection_closes` mirror tiny_http client.rs:246-262 exactly:
/// FIRST Connection header lowercased; `contains("close")` closes; else
/// `contains("upgrade")` closes for the relay's bridge-lifetime latch; else
/// HTTP/1.0 without `keep-alive` closes; HTTP/1.0 with keep-alive and
/// HTTP/1.1 default keep alive.
#[test]
fn r6_request_line_and_connection_close_predicate_table() {
    // (request line, expected is_head, expected http10, expected
    // tiny_http_rejects). HTTP methods are case-sensitive tokens: only the
    // canonical uppercase `HEAD` sets is_head; lowercase `head` does not,
    // matching tiny_http's Method parse. R7 P2-4 trims SP/HT/VT/FF/CR/LF
    // from BOTH ends before splitting on SP, so a leading TAB before HEAD
    // now yields is_head=true (the R6 row pinned the old SP-only trim).
    let lines: &[(&[u8], bool, bool, bool)] = &[
        (b"GET / HTTP/1.1", false, false, false),
        (b"HEAD /x HTTP/1.1", true, false, false),
        (b"head /x HTTP/1.1", false, false, false),
        (b"  HEAD /x HTTP/1.1", true, false, false),
        (b"\tHEAD /x HTTP/1.1", true, false, false),
        (b"GET / HTTP/1.0", false, true, false),
        (b"POST /c HTTP/1.0", false, true, false),
        (b"HEAD / HTTP/1.0", true, true, false),
        (b"GET / HTTP/2.0", false, false, false), // HTTP/2.0 is a supported version token
        // R7 P2-4 pinned trim/version/reject vectors.
        (b"  GET / HTTP/1.0", false, true, false),
        (b"\tHEAD / HTTP/1.1", true, false, false),
        (b"  GET / HTTP/1.1  ", false, false, false),
        (b"\x0bGET / HTTP/1.1\x0c", false, false, false),
        (b"GET / HTTP/1.1\r", false, false, false),
        (b"GET / HTTP/0.9", false, false, false),
        (b"GET / HTTP/3.0", false, false, false),
        (b"GET / HTTP/1.9", false, false, true), // unknown version -> WrongRequestLine
        (b"GET /", false, false, true),          // missing version token
        (b"GET", false, false, true),            // missing path + version
        (b"GET /\xff HTTP/1.1", false, false, true), // non-ASCII line
        // Embedded bare CR/LF inside the target stays lenient (R5 Fix A):
        // three SP tokens with a supported version -> no tiny_http reject.
        (
            b"GET /api/session/x\rX-Injected:1 HTTP/1.1",
            false,
            false,
            false,
        ),
        (
            b"GET /api/session/x\nX-Injected:1 HTTP/1.1",
            false,
            false,
            false,
        ),
    ];
    for (line, want_head, want_http10, want_rejects) in lines {
        let info = RequestLineInfo::parse(line);
        assert_eq!(info.is_head, *want_head, "is_head for {line:?}");
        assert_eq!(
            info.protocol == RequestLineProtocol::Http10,
            *want_http10,
            "http10 for {line:?}"
        );
        assert_eq!(
            info.protocol == RequestLineProtocol::Rejected,
            *want_rejects,
            "tiny_http_rejects for {line:?}"
        );
    }

    // (http10, FIRST Connection value ALREADY ASCII-lowercased, expected close)
    let conn: &[(bool, Option<&[u8]>, bool)] = &[
        (false, None, false), // HTTP/1.1 default keep-alive
        (false, Some(b"keep-alive"), false),
        (false, Some(b"close"), true),
        (false, Some(b"keep-alive, close"), true), // contains close
        (false, Some(b"upgrade"), true),           // P1-4 latch: upgrade ends bridge
        (true, None, true),                        // HTTP/1.0 no Connection -> close
        (true, Some(b"keep-alive"), false),
        (true, Some(b"close"), true),
        (true, Some(b"upgrade"), true),
        (true, Some(b"keep-alive, close"), true),
    ];
    for (http10, value, want) in conn {
        let got = tiny_http_connection_closes(*http10, *value);
        assert_eq!(got, *want, "close predicate http10={http10} conn={value:?}");
    }

    // Production wiring lowercases the FIRST Connection value before the
    // predicate and records the upgrade fact for request_has_lazy_body.
    // `parse_header_routing` receives the block up to (not including) the
    // terminating `\r\n\r\n`, exactly as the Headers arm passes `&input[..end]`.
    let routing_of = |wire: &[u8]| parse_header_routing(&wire[..wire.len() - 4]);
    let routed = routing_of(b"GET / HTTP/1.1\r\nConnection: Upgrade\r\n\r\n").unwrap();
    assert_eq!(routed.body, HeaderBodyMode::Upgrade);
    assert!(routed.connection_close);
    let routed = routing_of(b"GET / HTTP/1.1\r\nConnection: Keep-Alive, Close\r\n\r\n").unwrap();
    assert!(routed.connection_close);
    let routed = routing_of(b"GET / HTTP/1.0\r\n\r\n").unwrap();
    assert!(
        routed.connection_close,
        "HTTP/1.0 without Connection closes"
    );
    let routed = routing_of(b"GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n").unwrap();
    assert!(!routed.connection_close);

    // End-to-end HEAD over the CL cap carries is_head=true into the 413.
    let err = routing_of(b"HEAD /big HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n").unwrap_err();
    assert!(matches!(err, FrameError::ContentTooLarge { is_head: true }));
    let err = routing_of(b"GET /big HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n").unwrap_err();
    assert!(matches!(
        err,
        FrameError::ContentTooLarge { is_head: false }
    ));
}

/// R6 P2-4 wire teeth: a HEAD request whose declared Content-Length exceeds
/// the relay body cap is refused with the raw 413 head carrying
/// `Content-Length: 44` (the JSON body length) and ZERO body bytes, whereas
/// the same GET/POST refusal appends the 44-byte JSON body.
#[test]
fn r6_head_oversized_cl_raw_413_keeps_length_and_omits_body() {
    let head_raw = FrameError::ContentTooLarge { is_head: true }.raw_response();
    assert!(
        head_raw.starts_with(b"HTTP/1.1 413 Payload Too Large\r\n"),
        "status line: {head_raw:?}"
    );
    assert!(
        contains_bytes(&head_raw, b"Content-Length: 44\r\n"),
        "head must advertise the 44-byte JSON body length: {head_raw:?}"
    );
    assert_eq!(
        head_raw.len(),
        head_raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map_or(0, |p| p + 4),
        "HEAD raw response must be headers-only (no body): {head_raw:?}"
    );
    assert!(
        !contains_bytes(&head_raw, b"request content length too large"),
        "the JSON body must be omitted for HEAD"
    );

    let get_raw = FrameError::ContentTooLarge { is_head: false }.raw_response();
    assert!(contains_bytes(&get_raw, b"Content-Length: 44\r\n"));
    assert!(
        get_raw.ends_with(b"{\"error\":\"request content length too large\"}"),
        "non-HEAD appends the exact 44-byte body: {get_raw:?}"
    );
    assert_eq!(get_raw.len() - head_raw.len(), 44);
}

/// Fix 3(a): every non-all-digit or empty Content-Length is a raw 400 — in
/// particular the steer vector `+18446744073709551615`, which Rust's
/// integer `FromStr` accepts with a leading `+` and which previously
/// bypassed the all-digits cap into tiny_http's usize parse.
#[test]
fn r5steer_content_length_plus_sign_or_empty_is_raw_400() {
    let bad_values: &[&[u8]] = &[b"+18446744073709551615", b"", b"-1", b"5 0", b"0x10"];
    for value in bad_values {
        let request = [
            b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: ".as_slice(),
            value,
            b"\r\n\r\n".as_slice(),
        ]
        .concat();
        let mut framing = ClientFraming::new();
        let err = framing.feed(&request, &mut Vec::new()).unwrap_err();
        assert!(
            matches!(err, FrameError::BadRequest),
            "CL {value:?} must be a raw 400, got {err:?}"
        );
    }

    let plus = b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: +18446744073709551615\r\n\r\n";
    let mut framing = ClientFraming::new();
    let err = framing.feed(plus, &mut Vec::new()).unwrap_err();
    assert!(matches!(err, FrameError::BadRequest));
    assert_eq!(
        FrameError::BadRequest.raw_response(),
        b"HTTP/1.1 400 Bad Request\r\n\
          Content-Type: text/plain; charset=utf-8\r\n\
          Content-Length: 0\r\n\
          Connection: close\r\n\r\n"
    );
}

/// Fix 3(b): a COMPLETE header block (>64 KiB, terminating `\r\n\r\n` in one
/// slice) trips the cumulative cap as raw 431 BEFORE parsing/forwarding —
/// the cap must be evaluated on `block_end`, not only on the no-terminator
/// accumulator branch.
#[test]
fn r5steer_complete_oversized_header_block_in_one_slice_is_raw_431() {
    let mut block = b"GET / HTTP/1.1\r\nHost: x\r\nX-Pad: ".to_vec();
    block.extend(vec![b'A'; MAX_RELAY_HEADER_BYTES]);
    block.extend_from_slice(b"\r\n\r\n");
    assert!(block.len() > MAX_RELAY_HEADER_BYTES);

    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    let err = framing.feed(&block, &mut out).unwrap_err();
    assert!(
        matches!(err, FrameError::HeaderTooLarge),
        "complete oversized block: {err:?}"
    );
    assert!(
        out.is_empty(),
        "the cap trips before parse and before any forward: {out:?}"
    );
    assert!(
        FrameError::HeaderTooLarge
            .raw_response()
            .starts_with(b"HTTP/1.1 431")
    );
}

/// Fix 3(c) + pre-commit steer Fix A: the strict CRLF splitter rejects a
/// bare LF / stray CR INSIDE A HEADER SEGMENT (tiny_http's line reader
/// only terminates lines on CRLF, so the relay's CRLF-accounted automaton
/// must not diverge on header framing). Bare CR/LF in the REQUEST LINE is
/// intentionally exempt and is pinned by
/// `r5steer_request_line_bare_cr_lf_passes_routing_header_rejects`.
#[test]
fn r5steer_bare_lf_in_header_block_is_raw_400() {
    let shapes: &[&[u8]] = &[
        // Bare LF between two header lines (no CR before the LF).
        b"GET / HTTP/1.1\r\nHost: x\nX-Y: z\r\n\r\n",
        // Stray LF inside the last header segment while a proper CRLFCRLF ends.
        b"GET / HTTP/1.1\r\nHost: x\r\nX-Y: z\n\r\n\r\n",
        // Stray CR inside a header segment (CR not followed by LF).
        b"GET / HTTP/1.1\r\nHost: x\rX-Y: z\r\n\r\n",
        // Bare LF inside an injected header field line.
        b"GET / HTTP/1.1\r\nHost: x\r\nX-Injected: 1\nX-Real: 2\r\n\r\n",
    ];
    for msg in shapes {
        let mut framing = ClientFraming::new();
        let mut out = Vec::new();
        let err = framing.feed(msg, &mut out).unwrap_err();
        assert!(
            matches!(err, FrameError::BadRequest),
            "header bare-CR/LF shape {msg:?}: {err:?}"
        );
        assert!(
            out.is_empty(),
            "malformed header block is never forwarded: {out:?}"
        );
    }
}

/// Pre-commit steer Fix A: the hostile-legacy-path wire shape puts a bare
/// LF (and a stray CR) INSIDE THE REQUEST TARGET/request line. tiny_http
/// 0.12 accepts it (its line terminator is CRLF only, but the request line
/// is split on spaces and the target may contain the control byte), so the
/// request must reach the handler for the application's own 401 +
/// sanitization. `parse_header_routing` therefore accepts the request-line
/// control bytes and the framing automaton forwards the block verbatim;
/// the same control bytes in a header line remain a raw 400.
#[test]
fn r5steer_request_line_bare_cr_lf_passes_routing_header_rejects() {
    // Exact first vector of serve::tests::a_hostile_legacy_path_...
    let bare_lf_request = b"GET /api/session/x\nX-Injected:1 HTTP/1.1\r\nHost: 127.0.0.1\r\n";
    let routing = parse_header_routing(b"GET /api/session/x\nX-Injected:1 HTTP/1.1\r\nHost: x")
        .expect("bare LF inside the request line is left to tiny_http");
    assert_eq!(routing.body, HeaderBodyMode::None);

    // Stray CR in the request line is likewise accepted.
    parse_header_routing(b"GET /api/session/x\rX-Injected:1 HTTP/1.1\r\nHost: x")
        .expect("bare CR inside the request line is left to tiny_http");

    // The full wire message feeds the automaton: Ok, byte-exact forward,
    // and the connection returns to the Headers state for pipelining.
    let hostile_lf = b"GET /api/session/x\nX-Injected:1 HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    framing
        .feed(hostile_lf, &mut out)
        .expect("the hostile request-line shape is forwarded, not refused");
    assert_eq!(out, hostile_lf);
    assert!(matches!(framing, ClientFraming::Headers { .. }));

    // The integration test's second vector (stray CR in the target) also
    // forwards verbatim.
    let hostile_cr = b"GET /api/session/x\rX-Injected:1 HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    framing
        .feed(hostile_cr, &mut out)
        .expect("bare CR request-line shape is forwarded");
    assert_eq!(out, hostile_cr);

    // The same control bytes in a HEADER line still fail routing raw 400.
    assert!(matches!(
        parse_header_routing(b"GET / HTTP/1.1\r\nHost: x\nX-Y: z"),
        Err(FrameError::BadRequest)
    ));
    assert!(matches!(
        parse_header_routing(b"GET / HTTP/1.1\r\nHost: x\rX-Y: z"),
        Err(FrameError::BadRequest)
    ));

    // Empty block / empty request line remain 400.
    assert!(matches!(
        parse_header_routing(b""),
        Err(FrameError::BadRequest)
    ));
    assert!(matches!(
        parse_header_routing(b"\r\nHost: x"),
        Err(FrameError::BadRequest)
    ));

    // The exact integration vector with its trailing CRLF parses too.
    assert!(parse_header_routing(bare_lf_request).is_ok());
}

// ───────────── R6 P1-4 Open error-branch table + P2-1 upgrade deadline ─────────────

/// A fresh non-passthrough Open with an empty door queue and a clock that
/// always reads "now". The R6 framing automaton starts in Headers (the
/// `relayed` fixture defaults to Passthrough for the older byte tests).
fn r6_open_fixture() -> (Open, TcpStream, TcpStream) {
    let (mut open, page, backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::new();
    (open, page, backend)
}

fn r6_now_clock() -> impl FnMut() -> Clocks {
    || Clocks {
        monotonic: Instant::now(),
        wall_ms: None,
    }
}

/// R6 P1-4 branch 2: a header-block error with NOTHING validated reaching the
/// bridge (`bridge_used == false`) returns `Step::RefuseNow` carrying the
/// exact raw 400, parks no reject, and does not end the client direction.
#[test]
fn r6_open_header_error_before_bridge_use_refuses_now() {
    let (mut open, mut page, _backend) = r6_open_fixture();
    page.write_all(b"GET / HTTP/1.1\r\nX-Bad: \x01\r\n\r\n")
        .expect("write hostile header");
    let mut clock = r6_now_clock();
    let step = open.turn(true, false, &mut [0u8; 8192], &mut clock);
    let Step::RefuseNow(raw) = step else {
        panic!("a first-block header error must RefuseNow, got {step:?}");
    };
    assert!(raw.starts_with(b"HTTP/1.1 400 Bad Request"), "{raw:?}");
    assert!(
        open.pending_reject.is_none(),
        "no parked reject on the immediate path"
    );
    assert_eq!(
        open.client_dir,
        ClientDirection::Open,
        "the immediate-refuse path leaves the client to the caller"
    );
    assert!(!open.bridge_used);
}

/// R6 P1-4 branch 3: a validated first pipelined request on a keep-alive
/// connection is already with tiny_http when the SECOND header block fails.
/// The turn must keep the loop alive (`Step::Keep`), freeze the client read
/// direction, park the exact 400 for ordered delivery at BackendEnded, and
/// shut the bridge write side so the backend reads exactly request 1 then
/// clean EOF.
#[test]
fn r6_open_pipeline_header_error_keepalive_parks_reject_and_ends_bridge_write() {
    let (mut open, mut page, mut backend) = r6_open_fixture();
    let request1 = b"GET /one HTTP/1.1\r\nHost: x\r\n\r\n";
    let bad2 = b"GET /two HTTP/1.1\r\nX-Bad: \x01\r\n\r\n";
    page.write_all(&[request1.as_slice(), bad2.as_slice()].concat())
        .expect("write pipeline");

    let mut clock = r6_now_clock();
    let step = open.turn(true, false, &mut [0u8; 8192], &mut clock);
    assert!(
        matches!(step, Step::Keep),
        "park path keeps the loop: {step:?}"
    );
    assert!(open.bridge_used);
    assert_eq!(
        open.client_dir,
        ClientDirection::BridgeNotified,
        "the client read direction is frozen -> bridge write shutdown"
    );
    let parked = open
        .pending_reject
        .as_ref()
        .expect("the 400 is parked behind request 1");
    assert!(
        parked.raw.starts_with(b"HTTP/1.1 400 Bad Request"),
        "{:?}",
        parked.raw
    );
    assert!(
        !open.bridge_will_close,
        "HTTP/1.1 without Connection stays keep-alive"
    );

    // A second turn is a no-op flush/sweep and must not lose the park.
    let step = open.turn(false, false, &mut [0u8; 8192], &mut clock);
    assert!(matches!(step, Step::Keep));
    assert!(open.pending_reject.is_some());

    let (seen, clean) = read_out(&mut backend);
    assert_eq!(
        seen, request1,
        "the backend got exactly the validated first request"
    );
    assert!(
        clean,
        "the bridge write shutdown is a clean FIN to tiny_http"
    );
}

/// R6 P1-4 branch 4: the same pipeline shape but request 1 carries
/// `Connection: close` (the tiny_http client.rs:246-262 close predicate is
/// latched). tiny_http ends this exchange itself, so the framing error parks
/// NOTHING: the client direction is ended only and the bridge write is shut.
#[test]
fn r6_open_pipeline_header_error_connection_close_parks_nothing() {
    let (mut open, mut page, mut backend) = r6_open_fixture();
    let request1 = b"GET /one HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let bad2 = b"GET /two HTTP/1.1\r\nX-Bad: \x01\r\n\r\n";
    page.write_all(&[request1.as_slice(), bad2.as_slice()].concat())
        .expect("write pipeline");

    let mut clock = r6_now_clock();
    let step = open.turn(true, false, &mut [0u8; 8192], &mut clock);
    assert!(matches!(step, Step::Keep), "{step:?}");
    assert!(
        open.bridge_will_close,
        "the close predicate latches from request 1"
    );
    assert_eq!(open.client_dir, ClientDirection::BridgeNotified);
    assert!(
        open.pending_reject.is_none(),
        "no ordered slot exists on a closing connection"
    );

    let (seen, clean) = read_out(&mut backend);
    assert_eq!(seen, request1);
    assert!(clean);
}

/// R6 P1-4 branch 1: a BODY-level framing error (a bare CR in a chunk
/// extension after the TE header block was forwarded) leaves the automaton
/// in `ChunkedSize`, NOT Headers. The relay must never inject a synthetic
/// refusal into the exchange tiny_http has already started: it ends the
/// client direction, parks nothing, and the backend received exactly the
/// validated header block followed by clean EOF.
#[test]
fn r6_open_body_state_chunk_error_after_headers_parks_nothing() {
    let (mut open, mut page, mut backend) = r6_open_fixture();
    let header = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    let bad_size = b"1;x\ry\r\n";
    page.write_all(&[header.as_slice(), bad_size.as_slice()].concat())
        .expect("write chunked body");

    let mut clock = r6_now_clock();
    let step = open.turn(true, false, &mut [0u8; 8192], &mut clock);
    assert!(matches!(step, Step::Keep), "{step:?}");
    assert!(open.bridge_used);
    assert_eq!(open.client_dir, ClientDirection::BridgeNotified);
    assert!(
        open.pending_reject.is_none(),
        "body-state errors never park a synthetic reject"
    );
    assert!(
        matches!(open.framing, ClientFraming::ChunkedSize { .. }),
        "the failing size line leaves the automaton in ChunkedSize"
    );

    let (seen, clean) = read_out(&mut backend);
    assert_eq!(
        seen, header,
        "only the validated TE header block reached the bridge"
    );
    assert!(clean);
}

/// R6 P2-1: an expired tokenized abort deadline on an Upgrading connection
/// fires at the TOP of `upgrading_turn` — even when the filtered `101` block
/// is already complete and the client-facing tail is empty (the exact
/// condition that would otherwise call `upgrade_grant`) — and refuses the
/// handoff `UpgradeRefused::Severed`, removing the connection.
#[test]
fn r6_upgrading_expired_token_abort_fails_severed_before_grant() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    let block = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, false);
    let expired_at = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    {
        let Some(Connection::Upgrading(up)) = relay.connections.get_mut(&0) else {
            panic!("the begin ack must install Connection::Upgrading");
        };
        let filtered = up.filter.feed(&block);
        assert!(
            !filtered.is_empty(),
            "the filter forwards the 101 minus the grant line"
        );
        assert!(
            up.filter.complete(),
            "the whole block completes the grant filter"
        );
        assert!(
            up.open.down.is_empty(),
            "no filtered tail is queued to the client"
        );
        up.open
            .abort_deadlines
            .push((NEXT_ABORT_TOKEN.fetch_add(1, Ordering::Relaxed), expired_at));
    }

    // No fd is ready: the top-of-turn deadline guard must still fire before
    // the `filter.complete() && down.is_empty()` grant arm.
    relay.turn(0, false, false, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "the expired abort severs and removes the handoff"
    );
    match done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("done outcome")
    {
        UpgradeOutcome::Refused(reason) => assert_eq!(reason, UpgradeRefused::Severed),
        UpgradeOutcome::Granted(_) => panic!("an expired token abort must prevent the grant"),
    }
}

/// R6 P2-1 pure predicate teeth: `any_deadline_expired` is false with no
/// deadlines and a live stream, true once the earliest token instant is in
/// the past, and the earliest of several deadlines wins.
#[test]
fn r6_open_any_deadline_expired_union_table() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let now = Clocks {
        monotonic: Instant::now(),
        wall_ms: None,
    };
    assert!(!open.any_deadline_expired(now));

    let mut open = open;
    open.abort_deadlines
        .push((1, Instant::now() + Duration::from_mins(1)));
    assert!(!open.any_deadline_expired(Clocks {
        monotonic: Instant::now(),
        wall_ms: None,
    }));
    open.abort_deadlines.push((
        2,
        Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap(),
    ));
    assert!(open.any_deadline_expired(Clocks {
        monotonic: Instant::now(),
        wall_ms: None,
    }));

    // A bound stream deadline expiring also counts even with no tokens.
    let (mut open, _page, _backend) = relayed(
        StreamDeadline::Monotonic {
            closes_at: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
        },
        b"",
    );
    open.abort_deadlines.clear();
    assert!(open.any_deadline_expired(Clocks {
        monotonic: Instant::now(),
        wall_ms: None,
    }));
}

/// Fix 3(d): a message carrying both Transfer-Encoding and Content-Length is
/// RFC 9112 §6.3 smuggling ambiguity and is rejected raw 400 before any byte
/// reaches the bridge, in either header order and even with CL: 0.
#[test]
fn r5steer_te_and_content_length_together_is_raw_400() {
    let messages: &[&[u8]] = &[
        b"POST /t HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n",
        b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nTransfer-Encoding: chunked\r\n\r\n",
        b"POST /t HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nContent-Length: 4096\r\n\r\n",
    ];
    for msg in messages {
        let mut framing = ClientFraming::new();
        let mut out = Vec::new();
        let err = framing.feed(msg, &mut out).unwrap_err();
        assert!(
            matches!(err, FrameError::BadRequest),
            "TE+CL must be 400: {err:?}"
        );
        assert!(
            out.is_empty(),
            "the ambiguous block is never forwarded: {out:?}"
        );
    }
}

/// Fix 3(e): when the first `Connection` value contains `upgrade` AND a TE
/// header is present, the automaton chooses Passthrough FIRST — matching
/// tiny_http request.rs's upgrade-before-chunked decision (a WebSocket
/// upgrade may also carry TE). TE without upgrade still enters ChunkedSize.
#[test]
fn r5steer_connection_upgrade_with_te_enters_passthrough_first() {
    let msg = b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\
                Transfer-Encoding: chunked\r\n\r\nWS-FRAME";
    let mut framing = ClientFraming::new();
    let out = framing_feed(&mut framing, msg).expect("upgrade+TE block is valid");
    assert_eq!(out, msg);
    assert!(
        matches!(framing, ClientFraming::Passthrough),
        "Connection: upgrade must win over TE: {framing:?}"
    );

    let te_only = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    let mut framing = ClientFraming::new();
    framing_feed(&mut framing, te_only).unwrap();
    assert!(matches!(framing, ClientFraming::ChunkedSize { .. }));
}

/// Fix 6: a chunk-size line must end with CRLF (bare LF → 400) and the
/// complete line including CRLF is bounded by MAX_CHUNK_SIZE_LINE; a normal
/// CRLF size line with chunk extensions is accepted and tracked.
#[test]
fn r5steer_chunked_size_line_requires_crlf_and_respects_complete_line_cap() {
    let header = b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";

    let mut framing = ClientFraming::new();
    framing_feed(&mut framing, header).unwrap();
    let err = framing.feed(b"4\n", &mut Vec::new()).unwrap_err();
    assert!(
        matches!(err, FrameError::BadRequest),
        "bare-LF size line: {err:?}"
    );

    let mut framing = ClientFraming::new();
    framing_feed(&mut framing, header).unwrap();
    let mut long_line = vec![b'a'; MAX_CHUNK_SIZE_LINE];
    long_line.extend_from_slice(b"\r\n");
    let err = framing.feed(&long_line, &mut Vec::new()).unwrap_err();
    assert!(
        matches!(err, FrameError::BadRequest),
        "complete size line over {MAX_CHUNK_SIZE_LINE} bytes: {err:?}"
    );

    let mut framing = ClientFraming::new();
    framing_feed(&mut framing, header).unwrap();
    let out = framing_feed(&mut framing, b"4;foo=bar\r\n").expect("CRLF size with extension");
    assert_eq!(out, b"4;foo=bar\r\n");
    assert!(matches!(
        framing,
        ClientFraming::ChunkedData { remaining: 4 }
    ));
}

/// Fix 5 unit tooth: `Open::stream_wake_at` reports the deadline even when
/// `down` is empty and already expired (where `wake_at` suppresses the
/// Expired wake), and reports the remaining instant for a live deadline.
#[test]
fn r5steer_stream_wake_at_is_unconditional_for_expired_empty_down() {
    let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    let (open, _page, _backend) = relayed(StreamDeadline::Monotonic { closes_at: past }, b"");
    assert!(open.down.is_empty());
    let clocks = Clocks::now();
    assert!(
        open.wake_at(clocks).is_none(),
        "wake_at gates the Expired wake on queued bytes"
    );
    let wake = open
        .stream_wake_at(clocks)
        .expect("stream_wake_at wakes at expiry");
    assert!(
        wake <= clocks.monotonic + Duration::from_millis(50),
        "the expired wake is now/past: {wake:?}"
    );

    let future = Instant::now() + Duration::from_secs(30);
    let (open, _page, _backend) = relayed(StreamDeadline::Monotonic { closes_at: future }, b"");
    let clocks = Clocks::now();
    let wake = open
        .stream_wake_at(clocks)
        .expect("a remaining deadline wakes");
    assert!(wake >= clocks.monotonic + Duration::from_secs(29));
    assert!(wake <= future + Duration::from_millis(50));

    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    assert!(open.stream_wake_at(Clocks::now()).is_none());
}

/// Fix 5 wiring tooth: a `Closing` with an already-expired stream deadline and
/// an EMPTY filtered backlog arms a ~zero poll timeout via the new
/// `stream_wake_at` call in `Relay::wait`; the wait returns promptly instead
/// of blocking until the 30 s hard Closing deadline.
#[test]
fn r5steer_wait_returns_promptly_when_closing_stream_deadline_expired() {
    let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    let (closing_open, _page, _backend) =
        relayed(StreamDeadline::Monotonic { closes_at: past }, b"");
    let closing = Closing {
        open: closing_open,
        filter: SentinelFilter::new(&mint_close_sentinel()),
        deadline: Instant::now() + Duration::from_secs(30),
    };
    let (dummy, _dp, _db) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(dummy);
    relay.connections.insert(0, Connection::Closing(closing));

    let start = Instant::now();
    let sources = relay.wait().expect("the zero-timeout poll succeeds");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "the expired stream wake must make wait return immediately, took {elapsed:?}"
    );
    assert!(
        sources.is_empty(),
        "idle fds with a zero timeout report nothing: {sources:?}"
    );
}

/// Fix 2: a `Rejecting` drain whose first non-blocking write is short parks
/// the suffix in `down` and stays Rejecting; a reader thread then drains the
/// whole payload across turns and the state completes through `ended` to
/// Tail with the gate severed and every byte delivered exactly once.
#[test]
fn r5steer_rejecting_partial_write_parks_suffix_and_drains() {
    let (client, mut page) = loopback_pair();
    // A tiny SEND buffer on the relay side makes the first single
    // non-blocking write deterministically short (the peer is not reading
    // yet). Do NOT shrink the peer's receive buffer: an 8 KiB SO_RCVBUF on
    // the reader plus coarse turn pacing triggers a pathological delayed-ACK
    // drain on loopback (~50 KB/s in this kernel); the production refusal
    // literals are ~200 bytes and are poll-POLLOUT driven regardless.
    let _ = rustix::net::sockopt::set_socket_send_buffer_size(&client, 8 * 1024);
    page.set_read_timeout(None)
        .expect("the draining reader has no timeout");

    let payload = vec![b'R'; 256 * 1024];
    let gate = Arc::new(Gate::new());
    let mut down = Pending::default();
    down.keep(&payload);
    let rejecting = Rejecting {
        client,
        gate: Arc::clone(&gate),
        down,
        deadline: Instant::now() + Duration::from_secs(30),
        stream_deadline: StreamDeadline::Unbounded,
    };
    let (dummy, _dp, _db) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(dummy);
    relay
        .connections
        .insert(0, Connection::Rejecting(rejecting));

    relay.turn(0, true, false, Instant::now());
    let saw_partial = match relay.connections.get(&0) {
        Some(Connection::Rejecting(r)) => r.down.pending() > 0,
        _ => panic!("expected a parked Rejecting with a non-empty suffix after one flush"),
    };
    assert!(
        saw_partial,
        "the 256 KiB payload must leave a suffix after one short write"
    );

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let _ = page.read_to_end(&mut seen);
        let _ = tx.send(seen);
    });

    let start = Instant::now();
    let mut received = None;
    // The reader drops its peer socket as soon as read_to_end returns, which
    // makes the following Tail turn observe EOF and remove the connection;
    // record the Tail transition the moment a turn produces it.
    let mut saw_tail = false;
    while start.elapsed() < Duration::from_secs(5) {
        relay.turn(0, true, false, Instant::now());
        if matches!(relay.connections.get(&0), Some(Connection::Tail(_))) {
            saw_tail = true;
        }
        match rx.try_recv() {
            Ok(seen) => {
                received = Some(seen);
                break;
            }
            Err(mpsc::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
            Err(mpsc::TryRecvError::Disconnected) => panic!("the reader thread vanished"),
        }
    }
    let seen = received.expect("the parked suffix drains to the reader within 5 s");
    assert_eq!(
        seen, payload,
        "the reader receives every parked byte exactly once"
    );
    reader.join().expect("the reader thread joins");
    assert!(gate.severed(), "completion via ended() severs the gate");
    assert!(saw_tail, "a fully drained refusal completes to Tail");
}

/// Fix 2: a Rejecting state whose own 500 ms drain deadline is already past
/// is removed on the next turn: client reset (RST), gate severed, no tail
/// bytes written.
#[test]
fn r5steer_rejecting_deadline_expiry_resets_and_severs() {
    let (client, mut page) = loopback_pair();
    let gate = Arc::new(Gate::new());
    let mut down = Pending::default();
    down.keep(b"partial-tail-bytes");
    let rejecting = Rejecting {
        client,
        gate: Arc::clone(&gate),
        down,
        deadline: Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap(),
        stream_deadline: StreamDeadline::Unbounded,
    };
    let (dummy, _dp, _db) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(dummy);
    relay
        .connections
        .insert(0, Connection::Rejecting(rejecting));

    relay.turn(0, true, false, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "an overdue Rejecting is removed"
    );
    assert!(gate.severed(), "deadline expiry severs the gate");
    let (seen, clean) = read_out(&mut page);
    assert!(
        seen.is_empty(),
        "no tail bytes are written after expiry: {seen:?}"
    );
    assert!(
        !clean,
        "expiry resets with SO_LINGER=0 rather than a clean close"
    );
}

/// Fix 2: the carried stream deadline expiring while a refusal is still
/// draining likewise resets/severs even though the Rejecting's own deadline
/// is far in the future.
#[test]
fn r5steer_rejecting_stream_expiry_resets_and_severs() {
    let (client, mut page) = loopback_pair();
    let gate = Arc::new(Gate::new());
    let mut down = Pending::default();
    down.keep(b"partial-tail-bytes");
    let past = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    let rejecting = Rejecting {
        client,
        gate: Arc::clone(&gate),
        down,
        deadline: Instant::now() + Duration::from_secs(30),
        stream_deadline: StreamDeadline::Monotonic { closes_at: past },
    };
    let (dummy, _dp, _db) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(dummy);
    relay
        .connections
        .insert(0, Connection::Rejecting(rejecting));

    relay.turn(0, true, false, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "a stream-expired Rejecting is removed"
    );
    assert!(gate.severed());
    let (seen, clean) = read_out(&mut page);
    assert!(seen.is_empty());
    assert!(!clean);
}

/// Fix 2 core regression: when the bridge fails (`Step::BackendBroken`)
/// while a raw refusal is parked behind an already-forwarded earlier
/// request, the parked refusal is NOT delivered — the connection is reset and
/// its gate severed. The old code ran the blocking flush here and could emit
/// the deferred 400 after a broken backend (and froze the Relay thread).
#[test]
fn r5steer_backend_broken_does_not_deliver_parked_reject() {
    let (mut open, mut page, backend) = relayed(StreamDeadline::Unbounded, b"");
    open.framing = ClientFraming::new();
    // The exact parked shape Open::turn leaves after a validated prefix plus
    // a rejected pipelined second request.
    open.bridge_used = true;
    open.client_dir = ClientDirection::Ended;
    open.pending_reject = Some(PendingReject {
        raw: FrameError::BadRequest.raw_response(),
    });
    let gate = Arc::clone(&open.gate);

    // Force the bridge end to RST so the relay's next bridge read is
    // BackendBroken rather than a clean BackendEnded (read-to-end = 0).
    reset(backend);
    ready(open.bridge.stream(), PollFlags::IN);

    let mut relay = relay_of(open);
    relay.turn(0, false, true, Instant::now());

    assert!(
        !relay.connections.contains_key(&0),
        "BackendBroken removes the connection"
    );
    assert!(gate.severed(), "BackendBroken severs the gate");
    let (seen, clean) = read_out(&mut page);
    assert!(
        seen.is_empty(),
        "the parked refusal must not be delivered on BackendBroken: {seen:?}"
    );
    assert!(
        !clean,
        "the client is reset with SO_LINGER=0, not closed cleanly"
    );
}

// ───────────── R7 Codex CR R6 verdict FIX: P1-1 / P2-4 / P2-5 / P2-6 ─────────────

/// R7 P2-4: the request-line parser parity table named in the R7 work order.
/// The broad 22-row matrix lives in
/// `r6_request_line_and_connection_close_predicate_table`; this test pins the
/// exact trim/version/reject contract plus two end-to-end routing teeth that
/// the pre-R7 SP-only split got wrong (a leading TAB before HEAD hid the HEAD
/// fact; leading spaces before `GET / HTTP/1.0` failed to latch the
/// HTTP/1.0 close predicate).
#[test]
fn r7_request_line_info_parity_table() {
    let parse = RequestLineInfo::parse;
    // Work-order pins.
    assert_eq!(
        parse(b"  GET / HTTP/1.0"),
        RequestLineInfo {
            is_head: false,
            protocol: RequestLineProtocol::Http10,
        }
    );
    assert_eq!(
        parse(b"\tHEAD / HTTP/1.1"),
        RequestLineInfo {
            is_head: true,
            protocol: RequestLineProtocol::OtherSupported,
        }
    );
    assert_eq!(
        parse(b"  GET / HTTP/1.1  "),
        RequestLineInfo {
            is_head: false,
            protocol: RequestLineProtocol::OtherSupported,
        }
    );
    // Unknown / missing version and missing path are WrongRequestLine.
    assert_eq!(
        parse(b"GET / HTTP/1.9").protocol,
        RequestLineProtocol::Rejected
    );
    assert_eq!(parse(b"GET /").protocol, RequestLineProtocol::Rejected);
    assert_eq!(parse(b"GET").protocol, RequestLineProtocol::Rejected);
    // Non-ASCII anywhere rejects.
    assert_eq!(
        parse(b"GET /\xff HTTP/1.1").protocol,
        RequestLineProtocol::Rejected
    );
    assert_eq!(
        parse(b"GET / HTTP/1.1\xff").protocol,
        RequestLineProtocol::Rejected
    );
    // Supported version tokens tiny_http 0.12 accepts.
    for version in [
        b"HTTP/0.9".as_slice(),
        b"HTTP/1.0",
        b"HTTP/1.1",
        b"HTTP/2.0",
        b"HTTP/3.0",
    ] {
        let mut line = b"GET / ".to_vec();
        line.extend_from_slice(version);
        assert_ne!(
            parse(&line).protocol,
            RequestLineProtocol::Rejected,
            "{version:?} must be a supported version"
        );
    }
    // Embedded bare CR/LF inside the target stays lenient (R5 Fix A parity
    // with the hostile-legacy integration vector: the injected segment has
    // no SP after its colon, so the line still has exactly three SP tokens).
    assert_ne!(
        parse(b"GET /x\rY:1 HTTP/1.1").protocol,
        RequestLineProtocol::Rejected
    );
    assert_ne!(
        parse(b"GET /x\nY:1 HTTP/1.1").protocol,
        RequestLineProtocol::Rejected
    );
    // VT/FF and trailing CR are line-trim whitespace.
    assert_ne!(
        parse(b"\x0bGET / HTTP/1.1\x0c").protocol,
        RequestLineProtocol::Rejected
    );
    assert!(parse(b"HEAD /x HTTP/1.1\r").is_head);

    // End-to-end tooth 1: a leading TAB before HEAD now carries is_head into
    // the oversized-CL 413 (the R6 parser saw method `\tHEAD` and omitted the
    // HEAD-only no-body rule).
    let tab_head = b"\tHEAD /big HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n";
    let err = parse_header_routing(&tab_head[..tab_head.len() - 4]).unwrap_err();
    assert!(
        matches!(err, FrameError::ContentTooLarge { is_head: true }),
        "leading-TAB HEAD must parse as HEAD: {err:?}"
    );

    // End-to-end tooth 2: leading spaces before an HTTP/1.0 request line trim
    // correctly and latch the tiny_http HTTP/1.0 default-close predicate.
    let spaced_http10 = b"  GET / HTTP/1.0\r\n\r\n";
    let routed = parse_header_routing(&spaced_http10[..spaced_http10.len() - 4]).unwrap();
    assert!(
        routed.connection_close,
        "trimmed HTTP/1.0 defaults to close"
    );
    assert!(!parse(b"  GET / HTTP/1.0").is_head);
}

/// R7 P1-1 cases (b) and (c): only the FIRST `Expect` header decides the
/// 417 close latch, and `100-continue` (case-insensitive, OWS-trimmed) does
/// not fail. A non-`100-continue` first Expect latches `connection_close` so
/// the Open error table takes branch 4 for a later pipelined malformed block.
#[test]
fn r7_expect_first_value_latch_table() {
    let routing_of = |wire: &[u8]| parse_header_routing(&wire[..wire.len() - 4]).unwrap();

    // (b) `Expect: 100-continue` -> latch false on HTTP/1.1.
    let routed = routing_of(b"GET /a HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\n\r\n");
    assert!(!routed.connection_close);

    // Case-insensitive token and OWS trimming.
    let routed = routing_of(b"GET /a HTTP/1.1\r\nExpect: 100-CONTINUE\r\n\r\n");
    assert!(!routed.connection_close);
    let routed = routing_of(b"GET /a HTTP/1.1\r\nExpect:  100-continue  \r\n\r\n");
    assert!(!routed.connection_close);

    // A non-100 first Expect fails -> close latch (tiny_http emits 417).
    let routed = routing_of(b"GET /a HTTP/1.1\r\nExpect: unsupported\r\n\r\n");
    assert!(routed.connection_close);
    let routed = routing_of(b"GET /a HTTP/1.1\r\nExpect: nope\r\n\r\n");
    assert!(routed.connection_close);
    // An empty Expect value is not 100-continue: fail closed.
    let routed = routing_of(b"GET /a HTTP/1.1\r\nExpect:\r\n\r\n");
    assert!(routed.connection_close);

    // (c) FIRST Expect wins: 100-continue first, unsupported second -> the
    // second is ignored for the decision (still forwarded verbatim).
    let routed =
        routing_of(b"GET /a HTTP/1.1\r\nExpect: 100-continue\r\nExpect: unsupported\r\n\r\n");
    assert!(
        !routed.connection_close,
        "the FIRST Expect (100-continue) must govern: {routed:?}"
    );

    // Reverse order: the first unsupported value governs even though a later
    // 100-continue is present.
    let routed =
        routing_of(b"GET /a HTTP/1.1\r\nExpect: unsupported\r\nExpect: 100-continue\r\n\r\n");
    assert!(
        routed.connection_close,
        "the FIRST Expect (unsupported) must govern: {routed:?}"
    );

    // The Expect latch composes with (does not suppress) the Connection
    // predicate: 100-continue plus `Connection: close` still closes.
    let routed =
        routing_of(b"GET /a HTTP/1.1\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n");
    assert!(routed.connection_close);
}

/// R7 P1-1 case (a): `Expect: unsupported` on request 1 plus a malformed
/// pipelined header block in the same read slice must take Open branch 4 via
/// the latched `bridge_will_close`: the relay parks/appends NO 400, forwards
/// exactly request 1 to the bridge and half-closes the bridge write. The
/// bridge's own 417 is then pumped to the client as the sole response.
#[test]
fn r7_expect_unsupported_pipelined_malformed_only_417() {
    let (mut open, mut page, mut backend) = r6_open_fixture();
    let request1 = b"GET /attach HTTP/1.1\r\nHost: x\r\nExpect: unsupported\r\n\r\n";
    let bad2 = b"GET /two HTTP/1.1\r\nX-Bad: \x01\r\n\r\n";
    page.write_all(&[request1.as_slice(), bad2.as_slice()].concat())
        .expect("write Expect request + pipelined malformed block");

    let mut clock = r6_now_clock();
    let step = open.turn(true, false, &mut [0u8; 8192], &mut clock);
    assert!(
        matches!(step, Step::Keep),
        "branch-4 turn keeps the loop: {step:?}"
    );
    assert!(open.bridge_used, "request 1 reached the bridge");
    assert!(
        open.bridge_will_close,
        "the first unsupported Expect latches bridge_will_close"
    );
    assert_eq!(
        open.client_dir,
        ClientDirection::BridgeNotified,
        "the bridge write side is half-closed"
    );
    assert!(
        open.pending_reject.is_none(),
        "branch 4 parks no relay 400 behind the bridge's 417"
    );

    // The mock tiny_http reads exactly request 1 and observes the clean FIN.
    let (seen, clean) = read_out(&mut backend);
    assert_eq!(seen, request1, "the bridge got exactly the Expect request");
    assert!(clean, "the bridge read ends cleanly after request 1");

    // tiny_http's own 417 (request.rs:162-170) is the response the client
    // must receive, and it is the ONLY one.
    let bridge_417 =
        b"HTTP/1.1 417 Expectation Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    backend
        .write_all(bridge_417)
        .expect("bridge writes its 417");
    backend
        .shutdown(Shutdown::Write)
        .expect("bridge closes its write after the 417");

    // Turn 2 pumps the bridge 417 to the real client through the same path.
    let step = open.turn(false, true, &mut [0u8; 8192], &mut clock);
    assert!(
        matches!(step, Step::Keep),
        "the 417 pump keeps the loop: {step:?}"
    );
    let mut client_got = vec![0_u8; bridge_417.len()];
    page.read_exact(&mut client_got)
        .expect("the client reads the bridge 417 bytes");
    assert_eq!(
        &client_got, bridge_417,
        "the client receives exactly the bridge's 417, byte-for-byte"
    );
    assert!(
        !client_got.windows(3).any(|w| w == b"400"),
        "no relay-appended 400 may ride after the 417: {client_got:?}"
    );
    assert!(open.pending_reject.is_none());

    // Turn 3 observes the bridge's clean EOF after the 417 close. A
    // scheduler deferral can leave the FIN unreadable on the first turn, so
    // re-pump the same bounded idiom until BackendEnded or a loud deadline.
    let end_deadline = Instant::now() + Duration::from_secs(5);
    let mut step = open.turn(false, true, &mut [0u8; 8192], &mut clock);
    while !matches!(step, Step::BackendEnded) && Instant::now() < end_deadline {
        std::thread::sleep(Duration::from_millis(2));
        step = open.turn(false, true, &mut [0u8; 8192], &mut clock);
    }
    assert!(
        matches!(step, Step::BackendEnded),
        "the bridge close after 417 must end the backend across bounded turns: {step:?}"
    );
}

/// R7 P2-5: the chunk CRLF arms emit CR and LF atomically. A `\rX` pair in
/// one slice is a BadRequest with ZERO bytes appended (the R6 arm pushed the
/// CR before validating the LF); a lone `\r` at a slice boundary is deferred
/// with zero output and only paired with the next `\n`; the same contract
/// holds for both the per-chunk and the final zero-chunk CRLF states.
#[test]
fn r7_chunk_crlf_atomic_no_malformed_bytes() {
    // One-slice `\rX` in the fresh state: error and zero emitted bytes, and
    // the state is left at `seen_cr = false` (no partial transition).
    for fresh in [
        ClientFraming::ChunkedChunkCrlf { seen_cr: false },
        ClientFraming::ChunkedFinalCrlf { seen_cr: false },
    ] {
        let mut framing = fresh;
        let mut out = Vec::new();
        let err = framing.feed(b"\rX", &mut out).unwrap_err();
        assert!(matches!(err, FrameError::BadRequest), "{err:?}");
        assert!(
            out.is_empty(),
            "no CR may be emitted before LF validation: {out:?}"
        );
        match framing {
            ClientFraming::ChunkedChunkCrlf { seen_cr }
            | ClientFraming::ChunkedFinalCrlf { seen_cr } => {
                assert!(!seen_cr, "a rejected two-byte pair must not latch seen_cr");
            }
            other => panic!("the state must remain a CRLF state after the error: {other:?}"),
        }
    }

    // Pre-latched seen_cr with a wrong next byte: error, still zero output.
    for latched in [
        ClientFraming::ChunkedChunkCrlf { seen_cr: true },
        ClientFraming::ChunkedFinalCrlf { seen_cr: true },
    ] {
        let mut framing = latched;
        let mut out = Vec::new();
        let err = framing.feed(b"X", &mut out).unwrap_err();
        assert!(matches!(err, FrameError::BadRequest), "{err:?}");
        assert!(
            out.is_empty(),
            "the deferred CR must never be emitted on a bad LF: {out:?}"
        );
    }

    // Cross-slice happy path for the per-chunk CRLF: lone CR emits nothing,
    // then the LF completes exactly one atomic `\r\n` and moves to ChunkedSize.
    let mut framing = ClientFraming::ChunkedChunkCrlf { seen_cr: false };
    let mut out = Vec::new();
    framing.feed(b"\r", &mut out).unwrap();
    assert!(
        out.is_empty(),
        "a lone boundary CR is deferred, not emitted"
    );
    assert!(
        matches!(framing, ClientFraming::ChunkedChunkCrlf { seen_cr: true }),
        "the lone CR latches seen_cr"
    );
    framing.feed(b"\n", &mut out).unwrap();
    assert_eq!(out, b"\r\n", "the cross-slice pair emits exactly one CRLF");
    assert!(
        matches!(framing, ClientFraming::ChunkedSize { .. }),
        "the chunk CRLF transitions to the next size line"
    );

    // One-slice happy path for the final CRLF transitions back to Headers.
    let mut framing = ClientFraming::ChunkedFinalCrlf { seen_cr: false };
    let mut out = Vec::new();
    framing.feed(b"\r\n", &mut out).unwrap();
    assert_eq!(out, b"\r\n");
    assert!(
        matches!(framing, ClientFraming::Headers { .. }),
        "the final CRLF returns to Headers for pipelining"
    );

    // Cross-slice happy path for the final CRLF via the latched arm.
    let mut framing = ClientFraming::ChunkedFinalCrlf { seen_cr: true };
    let mut out = Vec::new();
    framing.feed(b"\n", &mut out).unwrap();
    assert_eq!(out, b"\r\n");
    assert!(matches!(framing, ClientFraming::Headers { .. }));

    // End-to-end regression: a complete chunked body with its CRLFs split
    // across arbitrary feed boundaries forwards byte-exactly.
    let wire =
        b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
    let mut framing = ClientFraming::new();
    let mut out = Vec::new();
    // Feed one byte at a time through the whole message.
    for byte in wire {
        framing.feed(std::slice::from_ref(byte), &mut out).unwrap();
    }
    assert_eq!(
        out, wire,
        "byte-at-a-time feeding must forward the whole message"
    );
    assert!(matches!(framing, ClientFraming::Headers { .. }));
}

/// R7 P2-6: the 10 s upgrade handshake budget is checked at the TOP of
/// `upgrading_turn` (point 1), before any filtered 101 byte is written and
/// before the `filter.complete() && down.is_empty()` grant arm. A backdated
/// `started` with a complete filter therefore refuses `UpgradeRefused::Missing`
/// (not Severed), resets the client with zero bytes sent, removes the
/// connection and delivers the refusal on the done channel.
#[test]
fn r7_upgrading_handshake_timeout_fails_missing_before_grant() {
    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    let block = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, false);
    {
        let Some(Connection::Upgrading(up)) = relay.connections.get_mut(&0) else {
            panic!("the begin ack must install Connection::Upgrading");
        };
        // The exact grant condition is satisfied: the whole 101 block has
        // passed the grant filter and no filtered tail is queued.
        let filtered = up.filter.feed(&block);
        assert!(!filtered.is_empty());
        assert!(up.filter.complete());
        assert!(up.open.down.is_empty());
        // R7 P2-6: the handshake started 11 s ago (> 10 s budget).
        up.started = Instant::now().checked_sub(Duration::from_secs(11)).unwrap();
    }

    relay.turn(0, false, false, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "the expired handshake refuses and removes the handoff"
    );
    assert!(gate.severed(), "the fail path severs the client gate");
    match done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("done outcome")
    {
        UpgradeOutcome::Refused(reason) => {
            assert_eq!(
                reason,
                UpgradeRefused::Missing,
                "handshake timeout is Missing"
            );
        }
        UpgradeOutcome::Granted(_) => panic!("an expired handshake must never grant"),
    }

    // Zero client bytes were ever written (the filtered block was dropped in
    // setup and the point-1 guard fires before the write pump); the reset is
    // an RST, so the peer sees an empty failed read rather than a clean EOF.
    let (seen, clean) = read_out(&mut page);
    assert!(
        seen.is_empty(),
        "no 101 byte may reach the client after timeout: {seen:?}"
    );
    assert!(!clean, "the timeout fail resets with SO_LINGER=0");
}

/// R8 P2-1 shared setup for the scripted-clock handshake tests: install a
/// real `BeginUpgrade` handoff through the `relayed`/`relay_of` harness,
/// write the complete grant block into the bridge peer, and run ONE
/// `upgrading_turn_with_clock` with a clock that stays `started + 500 ms`
/// (inside the 10 s budget) for the first `stale_from_call - 1` readings
/// and reads `started + UPGRADE_HANDSHAKE_TIMEOUT + 1 ms` (expired) from
/// the `stale_from_call`-th reading on. R9 P2-2 collapsed every checkpoint
/// onto one `Upgrading::expired_reason(clock())` reading; on the full
/// bridge-read path with an empty client tail the call order is:
/// 1 entry verdict (CP1), 2 pre-`send(101)` verdict after the bridge
/// filter (CP3), 3 pre-grant verdict (CP5). The queued-tail checkpoints
/// (CP2/CP4) make no clock call while `up.open.down` is empty.
fn r8_scripted_handshake_turn(
    stale_from_call: usize,
) -> (mpsc::Receiver<UpgradeOutcome>, Arc<Gate>, TcpStream) {
    let (open, page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(()),
        "the BeginUpgrade ask must be acked"
    );

    let Connection::Upgrading(up) = relay
        .connections
        .remove(&0)
        .expect("the begin ack must install Connection::Upgrading")
    else {
        panic!("the begin ack must install Connection::Upgrading");
    };
    let started = up.started;

    // The real 101 block (grant line last, immediately before the empty
    // line) is waiting on the bridge so the turn takes the genuine
    // bridge-read -> filter -> verdict -> send path.
    let block = upgrade_wire_block(UPGRADE_GRANT_NONCE, UPGRADE_ACCEPT, false);
    backend
        .write_all(&block)
        .expect("write the 101 block into the bridge peer");
    let _ = backend.flush();

    let fresh = started + Duration::from_millis(500);
    let stale = started + super::UPGRADE_HANDSHAKE_TIMEOUT + Duration::from_millis(1);
    let mut calls = 0usize;
    let mut clock = move || {
        calls += 1;
        let monotonic = if calls >= stale_from_call {
            stale
        } else {
            fresh
        };
        Clocks {
            monotonic,
            wall_ms: None,
        }
    };

    let next = relay.upgrading_turn_with_clock(up, false, true, &mut clock);
    assert!(
        next.is_none(),
        "an expired-handshake refusal terminates the handoff (no reinserted connection)"
    );
    (done_rx, gate, page)
}

/// R8 P2-1 (a), re-indexed by R9 P2-2: the scripted clock is fresh at the
/// entry verdict (call 1) but expires at the PRE-SEND unified verdict
/// (clock call 2, CP3 after the bridge filter). The turn must refuse
/// `Missing` before writing any filtered 101 byte to the client, sever the
/// gate, and deliver no grant lease.
#[test]
fn r8_upgrading_scripted_clock_expiry_at_pre_send_refuses_missing_zero_bytes() {
    let (done_rx, gate, mut page) = r8_scripted_handshake_turn(2);
    assert!(gate.severed(), "the fail path severs the client gate");
    match done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the done outcome is delivered")
    {
        UpgradeOutcome::Refused(reason) => {
            assert_eq!(
                reason,
                UpgradeRefused::Missing,
                "the pre-send handshake budget verdict is Missing"
            );
        }
        UpgradeOutcome::Granted(_) => panic!("a pre-send expiry must never grant the lease"),
    }
    assert!(
        done_rx.try_recv().is_err(),
        "exactly one terminal outcome is sent"
    );

    let (seen, clean) = read_out(&mut page);
    assert!(
        seen.is_empty(),
        "zero client bytes may be written before the pre-send verdict: {seen:?}"
    );
    assert!(!clean, "the timeout fail resets with SO_LINGER=0");
}

/// R8 P2-1 (b), re-indexed by R9 P2-2: the clock stays inside the budget
/// through the entry and pre-send verdicts (calls 1–2, so the filtered 101
/// block is written to the client) and expires only at the PRE-GRANT unified
/// verdict (clock call 3, CP5). The turn must still refuse `Missing` and
/// must never deliver the grant lease.
#[test]
fn r8_upgrading_scripted_clock_expiry_at_pre_grant_refuses_missing_no_lease() {
    let (done_rx, gate, mut page) = r8_scripted_handshake_turn(3);
    assert!(gate.severed(), "the fail path severs the client gate");
    match done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the done outcome is delivered")
    {
        UpgradeOutcome::Refused(reason) => {
            assert_eq!(
                reason,
                UpgradeRefused::Missing,
                "the pre-grant handshake budget verdict is Missing"
            );
        }
        UpgradeOutcome::Granted(_) => panic!("a pre-grant expiry must never grant the lease"),
    }
    assert!(
        done_rx.try_recv().is_err(),
        "exactly one terminal outcome is sent"
    );

    // The pre-send verdict was fresh, so the grant-filtered 101 block
    // (grant line stripped) reached the client before the pre-grant reset.
    // The RST may surface after the buffered bytes; `read_to_end` still
    // returns the queued prefix in `seen`.
    let mut buf = vec![0u8; 4096];
    page.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the page read timeout");
    let mut wire = Vec::new();
    loop {
        match page.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => wire.extend_from_slice(&buf[..n]),
        }
    }
    assert!(
        wire.starts_with(b"HTTP/1.1 101 Switching Protocols"),
        "the filtered 101 block must have been sent before the pre-grant \
         verdict; wire={wire:?}"
    );
    assert!(
        !contains_bytes(&wire, b"X-Spawn-Upgrade-Grant"),
        "the grant line is stripped before the client write; wire={wire:?}"
    );
}

/// R9 P2-2 (a): the scripted clock is fresh at the entry verdict (call 1)
/// but expires at the PRE-READ queued-tail flush checkpoint (CP2, call 2)
/// while `up.open.down` holds unflushed `101` tail bytes. The unified
/// verdict must refuse `Missing` BEFORE `down.flush`, so the client receives
/// ZERO tail bytes. The R8 guard at this site sampled only
/// `any_deadline_expired(clock())` once and could flush a partial 101 when
/// the handshake budget expired in the same window.
#[test]
fn r9_upgrading_scripted_clock_expiry_at_pre_flush_tail_refuses_missing_zero_bytes() {
    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"partial-101-tail");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(()),
        "the BeginUpgrade ask must be acked"
    );

    let Connection::Upgrading(up) = relay
        .connections
        .remove(&0)
        .expect("the begin ack must install Connection::Upgrading")
    else {
        panic!("the begin ack must install Connection::Upgrading");
    };
    let started = up.started;
    assert!(
        !up.open.down.is_empty(),
        "the fixture carries a queued tail"
    );

    let fresh = started + Duration::from_millis(500);
    let stale = started + super::UPGRADE_HANDSHAKE_TIMEOUT + Duration::from_millis(1);
    let calls = Cell::new(0usize);
    let mut clock = || {
        let n = calls.get() + 1;
        calls.set(n);
        let monotonic = if n >= 2 { stale } else { fresh };
        Clocks {
            monotonic,
            wall_ms: None,
        }
    };

    let next = relay.upgrading_turn_with_clock(up, false, false, &mut clock);
    assert!(
        next.is_none(),
        "the pre-flush expiry terminates the handoff (no reinserted connection)"
    );
    assert_eq!(
        calls.get(),
        2,
        "exactly the entry and pre-flush checkpoints read the clock"
    );

    assert!(gate.severed(), "the fail path severs the client gate");
    match done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the done outcome is delivered")
    {
        UpgradeOutcome::Refused(reason) => {
            assert_eq!(
                reason,
                UpgradeRefused::Missing,
                "handshake expiry at the pre-flush checkpoint is Missing"
            );
        }
        UpgradeOutcome::Granted(_) => panic!("an expired pre-flush verdict must never grant"),
    }
    assert!(
        done_rx.try_recv().is_err(),
        "exactly one terminal outcome is sent"
    );

    let (seen, clean) = read_out(&mut page);
    assert!(
        seen.is_empty(),
        "zero tail bytes may be flushed after the expiry verdict: {seen:?}"
    );
    assert!(!clean, "the timeout fail resets with SO_LINGER=0");
}

/// R9 P2-2 (b): `Relay::expire` reaping an `Upgrading` that is past the
/// 10 s handshake budget (with unbounded stream and abort deadlines) must
/// deliver `UpgradeOutcome::Refused(UpgradeRefused::Missing)`. The R8
/// expire arm mapped every Upgrading reap to `Severed`, mislabeling a pure
/// handshake timeout.
#[test]
fn r9_relay_expire_upgrading_handshake_timeout_refuses_missing() {
    let (open, _page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
            begin: begin_tx,
            done: done_tx,
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(()),
        "the BeginUpgrade ask must be acked"
    );

    let gate = match relay.connections.get(&0) {
        Some(Connection::Upgrading(up)) => Arc::clone(&up.open.gate),
        Some(_) => panic!("connection 0 must be Upgrading after the begin ack"),
        None => panic!("connection 0 must exist after the begin ack"),
    };
    if let Some(Connection::Upgrading(up)) = relay.connections.get_mut(&0) {
        up.started = Instant::now()
            .checked_sub(Duration::from_secs(11))
            .expect("11 seconds ago fits an Instant");
    } else {
        panic!("the begin ack must install Connection::Upgrading");
    }

    relay.expire(Instant::now());

    assert!(
        !relay.connections.contains_key(&0),
        "expire removes the reaped Upgrading handoff"
    );
    assert!(gate.severed(), "the fail path severs the client gate");
    match done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the done outcome is delivered")
    {
        UpgradeOutcome::Refused(reason) => {
            assert_eq!(
                reason,
                UpgradeRefused::Missing,
                "a pure handshake timeout reaped by expire is Missing"
            );
        }
        UpgradeOutcome::Granted(_) => panic!("an expired handshake must never grant"),
    }
    assert!(
        done_rx.try_recv().is_err(),
        "exactly one terminal outcome is sent"
    );
}

// ───────────────────── R12 F1/F2: direct bridge-EOF guarantee ─────────────────────

/// R12 F1 (P1) + F2 (P2): an `Ask::Abort` dispatched through the real relay
/// `client_gone` ordering must shut the bridge write side and publish the
/// gate's `bridge_eof` flag BEFORE the gate reaches `Severed`. Therefore a
/// serve thread whose `abort_within` just returned `true` can immediately
/// read EOF from tiny_http's end of the bridge — the structural precondition
/// for dropping a lazy request writer inline without blocking in
/// `EqualReader::drop`.
#[test]
fn r12_client_gone_marks_bridge_eof_before_abort_within_returns() {
    let (open, _page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    let gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let abort = TransportAbort {
        connection: 0,
        gate: Arc::clone(&gate),
        door: Arc::clone(&relay.door),
    };
    // A second handle for assertions after the worker thread consumed its.
    let probe = abort.clone();

    let worker = std::thread::spawn(move || abort.abort_within(Duration::from_secs(5)));

    // Wait until the worker's `Ask::Abort` is queued on the shared door.
    let queued_at = Instant::now();
    loop {
        let asks = relay.door.asks.lock().unwrap();
        if asks
            .iter()
            .any(|(id, ask)| *id == 0 && matches!(ask, Ask::Abort))
        {
            break;
        }
        drop(asks);
        assert!(
            Instant::now().saturating_duration_since(queued_at) < Duration::from_secs(5),
            "the abort worker must queue its Ask::Abort"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    // Drain the wake pipe and deliver the queued ask exactly as one
    // `Relay::run` iteration's ask phase does.
    while matches!((&relay.woken).read(&mut relay.scratch), Ok(read) if read > 0) {}
    let asks = std::mem::take(&mut *relay.door.asks.lock().unwrap());
    for (id, ask) in asks {
        relay.asked(id, ask, Instant::now());
    }

    let returned = worker.join().expect("the abort_within worker joins");
    assert!(returned, "the relay must sever the gate within the budget");
    assert!(
        probe.bridge_eof() && gate.bridge_eof(),
        "bridge EOF must be published on the shared gate before Severed"
    );

    // tiny_http's end of the bridge observes immediate clean EOF:
    // `client_gone` shut the bridge write side before `gate.sever()`.
    backend
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout for the EOF assertion");
    let mut buf = [0u8; 64];
    let read = backend.read(&mut buf).expect("the bridge peer reads EOF");
    assert_eq!(
        read, 0,
        "the bridge peer must observe EOF after client_gone"
    );

    // The connection is handed to the Drain arm with the bridge Arc retained
    // by the relay for the drain-to-EOF phase.
    assert!(
        matches!(relay.connections.get(&0), Some(Connection::Drain(_))),
        "client_gone on a connected Open moves it to Drain"
    );
}

/// R12 F1/F2 test seam: `TransportAbort::test_unresponsive_with_bridge` keeps
/// the inert-door / never-severs shape of `test_unresponsive` (so
/// `abort_within(80ms)` waits the full budget and returns `false`) but its
/// fresh gate clones the REAL relay gate's bridge `Weak` AND, since R14 M3,
/// the canonical shared `Arc<AtomicBool>` EOF flag inside the
/// `Arc<BridgeHandle>`. Calling `ensure_bridge_eof` must shut the live
/// loopback bridge write side directly — the exact production full-queue
/// overflow path — while queuing NO ask on the relay door and leaving the
/// relay connection in `Open`. The confirmed shutdown publishes the shared
/// flag on BOTH gates (the R14 single-source-of-truth invariant; the R12-era
/// assertion that the clone carried a private flag is obsolete after the
/// `BridgeHandle` refactor mandated by the R14 work order).
#[test]
fn r12_test_unresponsive_with_bridge_shuts_live_bridge_without_relay_wake() {
    let (open, _page, mut backend) = relayed(StreamDeadline::Unbounded, b"");
    let real_gate = Arc::clone(&open.gate);
    let mut relay = relay_of(open);
    let real_abort = TransportAbort {
        connection: 0,
        gate: Arc::clone(&real_gate),
        door: Arc::clone(&relay.door),
    };

    let inert = real_abort.test_unresponsive_with_bridge(42);
    assert_eq!(inert.connection_id(), 42);
    assert!(!inert.bridge_eof(), "the clone gate starts without EOF");

    // The inert door has no relay draining it: `abort_within` must wait the
    // whole budget and report that Severed was never reached.
    let started = Instant::now();
    assert!(
        !inert.abort_within(Duration::from_millis(80)),
        "an undrained inert door never reaches Severed"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(60),
        "abort_within must actually wait its budget, not return early"
    );

    // The direct O(1) bridge shutdown confirms EOF on the clone gate.
    assert!(
        inert.ensure_bridge_eof(),
        "a live bridge shuts write side OK"
    );
    assert!(inert.bridge_eof(), "the clone gate publishes bridge EOF");
    // A second call takes the fast flag path.
    assert!(inert.ensure_bridge_eof());

    // The bridge's peer (tiny_http's end) sees immediate EOF.
    backend
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout for the EOF assertion");
    let mut buf = [0u8; 64];
    let read = backend.read(&mut buf).expect("the bridge peer reads EOF");
    assert_eq!(read, 0, "ensure_bridge_eof shut the live bridge write side");

    // Nothing was asked of the real relay door: its ask queue is empty and
    // its wake pipe carries no byte (the inert handle has its own door).
    assert!(
        relay.door.asks.lock().unwrap().is_empty(),
        "the bridge-direct path must not queue an Ask on the relay door"
    );
    let mut wake_buf = [0u8; 16];
    match relay.woken.read(&mut wake_buf) {
        Ok(0) => panic!("the relay wake socket pair must stay open"),
        Ok(n) => panic!("no wake byte may reach the relay door, got {n} bytes"),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(error) => panic!("unexpected relay wake read error: {error}"),
    }

    // R14 M3: the inert clone's gate shares the canonical EOF flag Arc with
    // the relay's real gate and the BridgeHandle, so the confirmed direct
    // shutdown is visible on the relay gate too — one flag per bridge,
    // published by any confirmed shutdown or the final handle drop. What the
    // direct path must NOT do is touch the relay door or move the connection
    // out of Open (asserted below).
    assert!(
        real_gate.bridge_eof(),
        "R14 shared flag: the confirmed direct shutdown publishes EOF on the \
         relay's gate as well"
    );
    assert!(
        matches!(relay.connections.get(&0), Some(Connection::Open(_))),
        "the relay connection is untouched by the direct bridge shutdown"
    );
}

/// R14 M3(a): `BridgeHandle` publishes its shared EOF flag ONLY from its
/// `Drop`, and only after the inner `TcpStream` has been synchronously
/// closed (`stream.take()` -> `close(fd)`). While two strong
/// `Arc<BridgeHandle>`s exist the flag stays false and bytes written through
/// the surviving handle reach the peer; dropping one strong ref is a no-op
/// for the flag; dropping the FINAL strong handle closes the fd (the peer
/// observes clean FIN/EOF) and only then flips the shared flag that the
/// `Gate` reads. This is the ordering the R13 `Arc::into_inner` helper used
/// to provide, now structural in the handle itself.
#[test]
fn r14_bridge_handle_publishes_eof_only_after_final_strong_drop() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind r14 m3a listener");
    let addr = listener.local_addr().expect("listener addr");
    let mut peer = TcpStream::connect(addr).expect("connect r14 m3a peer");
    peer.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("peer read timeout");
    let (server_side, _) = listener.accept().expect("accept r14 m3a bridge");

    // The Gate and the BridgeHandle share ONE flag Arc (the production
    // `Relay::admit` wiring).
    let shared_eof = Arc::new(AtomicBool::new(false));
    let handle = Arc::new(BridgeHandle::new(server_side, Arc::clone(&shared_eof)));
    let gate = Arc::new(Gate::with_bridge(
        Arc::downgrade(&handle),
        Arc::clone(&shared_eof),
    ));
    assert!(!gate.bridge_eof(), "fresh gate has no confirmed bridge EOF");

    // The relay ownership shape: the Open owns one strong Arc and a second
    // strong clone is held (e.g. moved toward a Drain / an upgraded weak
    // upgrade in `ensure_bridge_eof`).
    let relay_held = Arc::clone(&handle);
    assert_eq!(Arc::strong_count(&handle), 2);

    // Drop one strong reference while another survives: BridgeHandle::Drop
    // does NOT run, so the flag stays unpublished and the fd stays open.
    drop(handle);
    assert!(
        !shared_eof.load(Ordering::Acquire),
        "EOF must not publish while a strong handle survives"
    );
    assert!(!gate.bridge_eof());
    assert_eq!(Arc::strong_count(&relay_held), 1);

    // The surviving handle still owns the live fd: bytes written through
    // `.stream()` reach the peer unchanged.
    relay_held
        .stream()
        .write_all(b"r14-handle-still-open")
        .expect("write through the surviving BridgeHandle");
    let mut buf = [0_u8; 32];
    let read = peer.read(&mut buf).expect("peer reads the live bridge");
    assert_eq!(&buf[..read], b"r14-handle-still-open");

    // Drop the final strong handle: Drop closes the fd synchronously FIRST
    // and stores the EOF flag ONLY THEN. Both the shared Arc and the gate
    // observe it immediately after `drop` returns.
    drop(relay_held);
    assert!(
        shared_eof.load(Ordering::Acquire),
        "the final BridgeHandle drop must publish EOF after close(fd)"
    );
    assert!(
        gate.bridge_eof(),
        "the gate's shared flag must observe the BridgeHandle Drop"
    );
    let read = peer
        .read(&mut buf)
        .expect("peer read after the final handle drop");
    assert_eq!(read, 0, "the peer must observe FIN/EOF after the fd closed");

    // The confirmed-shutdown path still publishes through the gate and the
    // peer sees the write-side FIN (the `shutdown_bridge_write` contract
    // with the new `BridgeHandle::stream()` accessor).
    let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind r14 m3a listener 2");
    let addr2 = listener2.local_addr().expect("listener addr 2");
    let mut peer2 = TcpStream::connect(addr2).expect("connect r14 m3a peer 2");
    peer2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("peer2 read timeout");
    let (bridge2, _) = listener2.accept().expect("accept r14 m3a bridge 2");
    let gate2 = Gate::new();
    assert!(
        shutdown_bridge_write(&bridge2, &gate2),
        "first Write shutdown confirms EOF"
    );
    assert!(gate2.bridge_eof(), "shutdown(Write) publishes EOF");
    assert!(
        shutdown_bridge_write(&bridge2, &gate2),
        "a repeated shutdown (Ok/NotConnected) still confirms EOF"
    );
    let read = peer2.read(&mut buf).expect("peer2 sees the write FIN");
    assert_eq!(read, 0, "shutdown(Write) sends FIN to the peer");
    drop(bridge2);
    drop(peer2);
}

/// R14 M3(b): a Gate whose bridge `Weak<BridgeHandle>` can no longer upgrade
/// but whose `bridge_eof` flag is still `false` must make
/// `TransportAbort::ensure_bridge_eof()` return `false` and leave the flag
/// unpublished. The R13 code had a `Weak::upgrade() == None =>
/// mark_bridge_eof(); return true;` fallback that published EOF on a failed
/// upgrade alone — the R14 sequence removed it: EOF is published only by a
/// confirmed shutdown or by `BridgeHandle::Drop` after the fd close.
#[test]
fn r14_ensure_bridge_eof_failed_upgrade_without_flag_is_false() {
    // A live socket pair gives the doomed handle a real TcpStream.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind r14 m3b listener");
    let addr = listener.local_addr().expect("listener addr");
    let _peer = TcpStream::connect(addr).expect("connect r14 m3b peer");
    let (dummy_stream, _) = listener.accept().expect("accept r14 m3b bridge");

    // The weak points at a handle whose ONLY strong Arc is dropped here;
    // its own internal flag flips in Drop (and its fd closes), but the
    // gate below is wired with a DIFFERENT, still-false flag Arc — the
    // exact artificial state the old fallback could mis-publish.
    let handle_own_eof = Arc::new(AtomicBool::new(false));
    let strong = Arc::new(BridgeHandle::new(dummy_stream, Arc::clone(&handle_own_eof)));
    let weak = Arc::downgrade(&strong);
    drop(strong);
    assert!(weak.upgrade().is_none(), "the weak must be dead");
    assert!(
        handle_own_eof.load(Ordering::Acquire),
        "the dropped handle's own flag is published by its Drop"
    );

    let gate_eof = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(Gate::with_bridge(weak, Arc::clone(&gate_eof)));
    let abort = TransportAbort::test_with_gate(0x460_1403, gate);

    assert!(!abort.bridge_eof(), "precondition: gate flag starts false");
    let confirmed = abort.ensure_bridge_eof();
    assert!(
        !confirmed,
        "a failed Weak upgrade with no published flag must NOT confirm EOF"
    );
    assert!(
        !abort.bridge_eof(),
        "ensure_bridge_eof must not publish on Weak::upgrade() == None"
    );
    assert!(
        !gate_eof.load(Ordering::Acquire),
        "the shared gate flag Arc must remain false"
    );
}
