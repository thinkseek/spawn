//! The front door over real sockets: whose request each is, bytes passed
//! on unchanged both ways, a client reset or ended at once, a stream's
//! deadline held at the door itself, and the port given back.

#![cfg(test)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tiny_http::Response;

use super::{BoundServer, StreamDeadline, TransportAbort};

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
