//! The front door over real sockets: whose request each is, bytes passed
//! on unchanged both ways, a client reset or ended at once, and the port
//! given back.

#![cfg(test)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use tiny_http::Response;

use super::BoundServer;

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

/// `finish` ends an answer in order for a client that reads: all of it,
/// then a clean end, on a connection the client asked to keep.
#[test]
fn finish_ends_a_reading_client_in_order() {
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
    drop(writer);
    let asked = Instant::now();
    abort.finish();
    assert!(abort.severed());
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}",
        asked.elapsed()
    );
    let (answer, clean) = read_out(&mut client);
    assert!(clean, "ended in order");
    assert!(
        answer.ends_with(b"the whole answer"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
    eventually("the entry goes with its bridge", || clients(&server) == 0);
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
