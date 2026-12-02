//! The front door over real sockets: whose request each is, bytes passed
//! on unchanged both ways, a client reset or ended at once, a stream's
//! deadline held at the door itself, and the port given back.

#![cfg(test)]

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tiny_http::Response;

use super::{
    Ask, BoundServer, CLOSE_SENTINEL_LEN, Clocks, Connection, Door, Gate, Halt, MAX_UPGRADE_TAIL,
    Open, PeerTable, Pending, Relay, SCRATCH, SentinelFilter, Source, Step, StreamDeadline,
    TransportAbort, UpgradeGrantFilter, UpgradeOutcome, UpgradeRefused, mint_close_sentinel, reset,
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
    let again = BoundServer::bind(&address.to_string()).expect("the same port again");
    assert_eq!(again.address(), address);
    let (seen, _) = read_out(&mut idle);
    assert!(seen.is_empty(), "closed, nothing sent");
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
    let (bridge, backend) = loopback_pair();
    let mut down = Pending::default();
    down.keep(queued);
    let open = Open {
        client,
        key: bridge.local_addr().expect("the bridge's address"),
        bridge,
        gate: Arc::new(Gate::new()),
        connected: true,
        up: Pending::default(),
        down,
        client_ended: false,
        bridge_told: false,
        deadline,
        abort_at: None,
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
            begin_replies: Mutex::new(HashMap::new()),
            upgrade_replies: Mutex::new(HashMap::new()),
            terminal_replies: Mutex::new(HashMap::new()),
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
    ready(&open.bridge, PollFlags::IN);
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
    relay
        .door
        .begin_replies
        .lock()
        .expect("begin map")
        .insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .expect("done map")
        .insert(0, done_tx);

    let now = Instant::now();
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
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
    relay.turn(0, false, true, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "the completed handoff consumes the connection"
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
    relay
        .door
        .begin_replies
        .lock()
        .expect("begin map")
        .insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .expect("done map")
        .insert(0, done_tx);

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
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
    assert!(relay.door.begin_replies.lock().unwrap().is_empty());
    assert!(relay.door.upgrade_replies.lock().unwrap().is_empty());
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
    relay
        .door
        .begin_replies
        .lock()
        .expect("begin map")
        .insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .expect("done map")
        .insert(0, done_tx);

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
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
    relay.door.begin_replies.lock().unwrap().insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .unwrap()
        .insert(0, done_tx);

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    // tiny_http closes its bridge end without a 101.
    drop(backend);
    relay.turn(0, false, true, Instant::now());
    assert!(!relay.connections.contains_key(&0));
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
    relay
        .door
        .begin_replies
        .lock()
        .expect("begin map")
        .insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .expect("done map")
        .insert(0, done_tx);

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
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
/// bounded drain reads the byte into the frozen tail and then immediately
/// sees the FIN (`Ok(0)`) in the SAME turn, so the handoff is refused
/// `Severed` at once (R3.1 drain semantics replace the old one-byte probe
/// that needed a second turn to observe EOF).
#[test]
fn upgrade_probe_keeps_byte_before_hangup_then_refuses() {
    let (open, mut page, _backend) = relayed(StreamDeadline::Unbounded, b"");
    let mut relay = relay_of(open);
    let (begin_tx, begin_rx) = mpsc::channel::<Result<(), UpgradeRefused>>();
    let (done_tx, done_rx) = mpsc::channel::<UpgradeOutcome>();
    relay.door.begin_replies.lock().unwrap().insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .unwrap()
        .insert(0, done_tx);
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
        },
        Instant::now(),
    );
    assert_eq!(
        begin_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(())
    );

    // One byte followed by FIN. The drain loop keeps the byte and then reads
    // EOF within the same turn.
    page.write_all(b"Z").expect("browser byte");
    drop(page);

    relay.turn(0, true, false, Instant::now());
    assert!(
        !relay.connections.contains_key(&0),
        "the buffered byte plus the immediate FIN tear the handoff down in one turn"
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
    relay.door.begin_replies.lock().unwrap().insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .unwrap()
        .insert(0, done_tx);
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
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
    relay.door.begin_replies.lock().unwrap().insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .unwrap()
        .insert(0, done_tx);
    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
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

/// R4 required test 3 (WI-2): a short unconditional `abort_at` on a connection
/// with EMPTY `down` (no response bytes queued) still severs the stalled
/// client: the deadline merges into `Open::wake_at`, `expire`/`Open::turn`
/// fire `client_gone`, the gate reaches Severed and the client sees an
/// abortive reset (SO_LINGER=0), not a clean EOF.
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

    abort.abort_at(Instant::now() + Duration::from_millis(50));
    // Mimic one run-loop iteration: the ask wake makes `wait` return the
    // Wake source; drain it and deliver the queued ask.
    let _ = relay.wait().expect("wake wait");
    while matches!((&relay.woken).read(&mut relay.scratch), Ok(read) if read > 0) {}
    let asks = std::mem::take(&mut *relay.door.asks.lock().unwrap());
    for (id, ask) in asks {
        relay.asked(id, ask, Instant::now());
    }
    assert!(matches!(
        relay.connections.get(&0),
        Some(Connection::Open(open)) if open.abort_at.is_some()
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
        "abort_at must sever the empty-down connection"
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
    relay.door.begin_replies.lock().unwrap().insert(0, begin_tx);
    relay
        .door
        .upgrade_replies
        .lock()
        .unwrap()
        .insert(0, done_tx);

    relay.asked(
        0,
        Ask::BeginUpgrade {
            nonce: UPGRADE_GRANT_NONCE.to_owned(),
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
