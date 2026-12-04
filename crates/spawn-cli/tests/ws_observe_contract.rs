//! Compact real-binary HTTP admission contracts retained from the qa460
//! black-box dump. Frame-level WebSocket behavior remains in
//! `serve::attach` and `serve::transport`; this file pins only composition
//! that needs a real `spawn serve`: lazy-body refusal, HEAD error framing,
//! ordered HEAD/GET keep-alive, ambiguous-length rejection, and attach-ticket
//! binding, replay, and concurrent redemption.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_spawn");
const MARKER: &[u8] = b"permanent-http-contract-marker-8dQ4mX2";
static SEQ: AtomicU64 = AtomicU64::new(0);

struct Server {
    child: Child,
    dir: PathBuf,
    port: u16,
    master: String,
    viewer: String,
    herdr: FakeHerdr,
}

impl Server {
    fn start() -> Self {
        // Allocate under a short root (`/tmp` when it exists, else
        // std::env::temp_dir()) so the fake herdr socket stays under SUN_LEN
        // even with a ~92-byte TMPDIR. The directory is created atomically
        // and exclusively at 0700 (never create_dir_all over a predictable
        // name in the shared /tmp: an existing entry, symlink included, makes
        // us retry with a fresh sequence). `Server::drop` is the RAII guard
        // and already owns the directory before the socket binds.
        use std::os::unix::fs::DirBuilderExt;
        let root = if Path::new("/tmp").is_dir() {
            fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
        } else {
            std::env::temp_dir()
        };
        let mut dir = None;
        for _ in 0..32 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = root.join(format!("sp-woc-{}-{seq}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => {
                    dir = Some(candidate);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!(
                    "create contract server dir {}: {error}",
                    candidate.display()
                ),
            }
        }
        let dir = dir.expect("could not allocate a unique contract server dir");
        // RAII from the instant the directory exists: any panic while writing
        // files, binding the fake herdr socket, or spawning the child still
        // reaps the directory. The guard is disarmed once `Server` (which has
        // its own `Drop`) takes ownership below.
        let guard = ScratchGuard(dir.clone());
        let herdr_path = dir.join("herdr.sock");
        assert!(
            herdr_path.as_os_str().len() < 100,
            "fake herdr socket path must stay under SUN_LEN: {}",
            herdr_path.display()
        );
        fs::create_dir_all(dir.join("web")).expect("create web dir");
        fs::write(
            dir.join("web/index.html"),
            b"<!doctype html><title>contract</title>",
        )
        .expect("write index");
        fs::write(dir.join("web/marker.txt"), MARKER).expect("write marker");
        let out = fs::File::create(dir.join("serve.out")).expect("create stdout log");
        let err = fs::File::create(dir.join("serve.err")).expect("create stderr log");
        let master = format!("http-contract-master-{}", std::process::id());
        let herdr = FakeHerdr::start(&dir);
        let child = Command::new(BIN)
            .args([
                "serve",
                "--address",
                "127.0.0.1:0",
                "--web",
                dir.join("web").to_str().expect("utf8 web dir"),
            ])
            .env("SPAWN_SERVE_TOKEN", &master)
            .env("HC_SOCKET", herdr.path())
            .env_remove("SPAWN_DATABASE_URL")
            .env_remove("SPAWN_CONFIG")
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .expect("spawn serve");

        // Own the child and temporary directory before the first readiness
        // poll. A timeout or panic below still runs `Server::drop`.
        let mut server = Self {
            child,
            dir,
            port: 0,
            master,
            viewer: String::new(),
            herdr,
        };
        // `Server` now owns the directory via its own `Drop`; disarm the
        // temporary guard so the two destructors do not double-remove.
        std::mem::forget(guard);
        let deadline = Instant::now() + Duration::from_secs(45);
        let port = loop {
            if let Ok(Some(status)) = server.child.try_wait() {
                panic!(
                    "serve exited early: {status}\n{}",
                    fs::read_to_string(server.dir.join("serve.err")).unwrap_or_default()
                );
            }
            let text = fs::read_to_string(server.dir.join("serve.out")).unwrap_or_default();
            if let Some(port) = extract_port(&text) {
                break port;
            }
            assert!(
                Instant::now() < deadline,
                "serve did not become ready: {text}"
            );
            std::thread::sleep(Duration::from_millis(40));
        };
        server.port = port;
        server.viewer = server.mint_viewer_token();
        server
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn mint_viewer_token(&self) -> String {
        let output = Command::new(BIN)
            .args(["serve", "viewer-token", "--ttl", "1h"])
            .env("SPAWN_SERVE_TOKEN", &self.master)
            .env_remove("SPAWN_DATABASE_URL")
            .env_remove("SPAWN_CONFIG")
            .output()
            .expect("mint viewer token");
        assert!(
            output.status.success(),
            "viewer-token failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("UTF-8 viewer token")
            .trim()
            .to_owned()
    }

    fn mint_ticket(&self, address: &str) -> String {
        let host = self.host();
        let mut conn = connect(self.port);
        let raw = request(
            "POST",
            &format!("/api/agents/{address}/attach-ticket"),
            &[
                ("Host", host.clone()),
                ("Origin", format!("http://{host}")),
                ("Authorization", format!("Bearer {}", self.viewer)),
                ("Content-Length", "0".to_owned()),
                ("Connection", "close".to_owned()),
            ],
        );
        conn.get_mut()
            .write_all(&raw)
            .expect("write ticket request");
        let head = read_head(&mut conn);
        let body = read_body(&mut conn, &head);
        assert_eq!(
            head.status,
            200,
            "ticket mint failed: {}",
            String::from_utf8_lossy(&body)
        );
        serde_json::from_slice::<serde_json::Value>(&body)
            .expect("ticket JSON")
            .get("ticket")
            .and_then(serde_json::Value::as_str)
            .expect("ticket string")
            .to_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.herdr.stop();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Stand-in RAII owner for the scratch directory during `Server::start`,
/// covering the window between the exclusive `mkdir` and `Server` ownership.
struct ScratchGuard(PathBuf);

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FakeHerdr {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl FakeHerdr {
    fn start(dir: &Path) -> Self {
        let path = dir.join("herdr.sock");
        let listener = UnixListener::bind(&path).expect("bind fake herdr");
        listener.set_nonblocking(true).expect("nonblocking herdr");
        let accepts = listener.try_clone().expect("clone herdr listener");
        let stop = Arc::new(AtomicBool::new(false));
        let accept_stop = Arc::clone(&stop);
        let accept = std::thread::spawn(move || {
            while !accept_stop.load(Ordering::Relaxed) {
                match accepts.accept() {
                    Ok((stream, _)) => {
                        std::thread::spawn(move || serve_fake_herdr(stream));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            path,
            stop,
            accept: Some(accept),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

impl Drop for FakeHerdr {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve_fake_herdr(mut stream: UnixStream) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone herdr stream"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let Ok(rpc) = serde_json::from_str::<serde_json::Value>(&line) else {
        return;
    };
    let id = rpc.get("id").cloned().unwrap_or(serde_json::Value::Null);
    if rpc.get("method").and_then(serde_json::Value::as_str) != Some("hello") {
        let address = rpc
            .pointer("/params/terminal")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("qa460a");
        let reply = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "address": address,
                "state": "live",
                "labels": {
                    "spawn_owner": "contract-owner",
                    "spawn_terminal": address
                },
                "cols": 80,
                "rows": 24
            }
        });
        let _ = writeln!(stream, "{reply}");
        return;
    }
    let hello = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"framed": true}
    });
    if writeln!(stream, "{hello}").is_err() {
        return;
    }

    let Some((channel, kind, payload)) = read_herdr_frame(&mut reader) else {
        return;
    };
    assert_eq!((channel, kind), (0, 0), "terminal.attach request");
    let attach: serde_json::Value = serde_json::from_slice(&payload).expect("attach JSON");
    assert_eq!(attach["method"], "terminal.attach");
    assert_eq!(attach["params"]["resize_notifications"], true);
    let reply = serde_json::json!({
        "jsonrpc": "2.0",
        "id": attach["id"],
        "result": {"channel": 7, "resize_notifications": true}
    });
    let payload = serde_json::to_vec(&reply).expect("attach reply JSON");
    if stream
        .write_all(&herdr_frame(0, 0, &payload))
        .and_then(|()| stream.flush())
        .is_err()
    {
        return;
    }

    // Ticket minting probes the same attach path and then disconnects. An
    // upgraded session may send input/close frames; drain them until EOF.
    while read_herdr_frame(&mut reader).is_some() {}
}

fn read_herdr_frame(reader: &mut BufReader<UnixStream>) -> Option<(u32, u8, Vec<u8>)> {
    let mut header = [0; 9];
    reader.read_exact(&mut header).ok()?;
    let channel = u32::from_le_bytes(header[0..4].try_into().ok()?);
    let kind = header[4];
    let length = u32::from_le_bytes(header[5..9].try_into().ok()?) as usize;
    if length > 16 * 1024 * 1024 {
        return None;
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).ok()?;
    Some((channel, kind, payload))
}

fn herdr_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    let length = u32::try_from(payload.len()).expect("herdr payload fits u32");
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn extract_port(text: &str) -> Option<u16> {
    let prefix = "http://127.0.0.1:";
    let start = text.find(prefix)? + prefix.len();
    text[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

fn connect(port: u16) -> BufReader<TcpStream> {
    let addr = ("127.0.0.1", port)
        .to_socket_addrs()
        .expect("resolve")
        .next()
        .expect("loopback address");
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    BufReader::new(stream)
}

fn request(method: &str, target: &str, headers: &[(&str, String)]) -> Vec<u8> {
    let mut raw = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
    for (name, value) in headers {
        raw.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    raw.extend_from_slice(b"\r\n");
    raw
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn read_head(reader: &mut BufReader<TcpStream>) -> Head {
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).expect("read HTTP head") > 0,
            "unexpected EOF"
        );
        if line == "\r\n" {
            break;
        }
        lines.push(line);
    }
    let status = lines[0]
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let headers = lines[1..]
        .iter()
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    Head { status, headers }
}

fn read_body(reader: &mut BufReader<TcpStream>, head: &Head) -> Vec<u8> {
    let length = head
        .header("content-length")
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("read declared body");
    body
}

fn assert_giant_length_rejected(server: &Server, host: &str) {
    // A giant request Content-Length gets the same JSON 413 on GET and HEAD;
    // HEAD retains the entity framing but emits zero response-body bytes.
    let giant = (4 * 1024 * 1024 + 1).to_string();
    for method in ["GET", "HEAD"] {
        let raw = request(
            method,
            "/",
            &[
                ("Host", host.to_owned()),
                ("Content-Length", giant.clone()),
                ("Connection", "close".to_owned()),
            ],
        );
        let mut conn = connect(server.port);
        conn.get_mut().write_all(&raw).expect("send giant CL");
        let head = read_head(&mut conn);
        assert_eq!(head.status, 413, "{method}");
        assert_eq!(head.header("content-length"), Some("44"));
        assert_eq!(head.header("connection"), Some("close"));
        if method == "GET" {
            assert_eq!(
                read_body(&mut conn, &head),
                b"{\"error\":\"request content length too large\"}"
            );
        } else {
            let mut trailing = Vec::new();
            conn.read_to_end(&mut trailing).expect("HEAD close");
            assert!(
                trailing.is_empty(),
                "HEAD emitted {} body bytes",
                trailing.len()
            );
        }
    }
}

#[test]
fn http_admission_preserves_lazy_body_head_and_pipeline_contracts() {
    let server = Server::start();
    let host = server.host();

    // An unauthenticated oversized declared body is refused before the
    // server waits for that body. The client sends only the head.
    let stalled = request(
        "POST",
        "/api/agents/contract/attach-ticket",
        &[
            ("Host", host.clone()),
            ("Origin", format!("http://{host}")),
            ("Content-Length", "2048".to_owned()),
            ("Connection", "close".to_owned()),
        ],
    );
    let started = Instant::now();
    let mut refused = connect(server.port);
    refused
        .get_mut()
        .write_all(&stalled)
        .expect("send stalled request");
    let head = read_head(&mut refused);
    assert_eq!(head.status, 401);
    assert!(
        head.header("www-authenticate")
            .is_some_and(|v| v.contains("Bearer"))
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "auth waited for the lazy body"
    );

    assert_giant_length_rejected(&server, &host);

    // GET -> HEAD -> GET pipelined on one connection stays ordered and the
    // HEAD response does not consume the following GET's bytes as a body.
    let get = request("GET", "/marker.txt", &[("Host", host.clone())]);
    let head_req = request("HEAD", "/marker.txt", &[("Host", host.clone())]);
    let mut pipeline = connect(server.port);
    for bytes in [&get, &head_req, &get] {
        pipeline.get_mut().write_all(bytes).expect("write pipeline");
    }
    for index in 0..3 {
        let head = read_head(&mut pipeline);
        assert_eq!(head.status, 200, "pipeline response {index}");
        assert_eq!(
            head.header("content-length"),
            Some(&MARKER.len().to_string()[..])
        );
        if index == 1 {
            // No body follows HEAD; the next loop iteration must parse GET.
            continue;
        }
        assert_eq!(read_body(&mut pipeline, &head), MARKER);
    }

    // Conflicting duplicate CL and TE+CL remain terminal parser refusals.
    let ambiguous: [(&str, Vec<(&str, String)>); 2] = [
        (
            "duplicate-content-length",
            vec![
                ("Content-Length", "0".to_owned()),
                ("Content-Length", "5".to_owned()),
            ],
        ),
        (
            "transfer-and-content-length",
            vec![
                ("Transfer-Encoding", "chunked".to_owned()),
                ("Content-Length", "0".to_owned()),
            ],
        ),
    ];
    for (label, mut headers) in ambiguous {
        headers.push(("Host", host.clone()));
        headers.push(("Connection", "close".to_owned()));
        let raw = request("POST", "/api/agents/contract/attach-ticket", &headers);
        let mut conn = connect(server.port);
        conn.get_mut()
            .write_all(&raw)
            .expect("send ambiguous request");
        assert_eq!(read_head(&mut conn).status, 400, "{label}");
    }
}

const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const RFC_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

fn upgrade(port: u16, address: &str, ticket: &str) -> (Head, BufReader<TcpStream>) {
    let host = format!("127.0.0.1:{port}");
    let raw = request(
        "GET",
        &format!("/api/agents/{address}/attach"),
        &[
            ("Host", host.clone()),
            ("Origin", format!("http://{host}")),
            ("Upgrade", "websocket".to_owned()),
            ("Connection", "Upgrade".to_owned()),
            ("Sec-WebSocket-Key", RFC_KEY.to_owned()),
            ("Sec-WebSocket-Version", "13".to_owned()),
            (
                "Sec-WebSocket-Protocol",
                format!("spawn-terminal.v1, spawn-attach-ticket-{ticket}"),
            ),
        ],
    );
    let mut conn = connect(port);
    conn.get_ref()
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("upgrade read timeout");
    conn.get_mut().write_all(&raw).expect("write upgrade");
    let head = read_head(&mut conn);
    (head, conn)
}

fn assert_accepted(head: &Head) {
    assert_eq!(head.status, 101);
    assert_eq!(
        head.header("sec-websocket-accept"),
        Some(RFC_ACCEPT),
        "RFC6455 accept"
    );
    assert_eq!(
        head.header("sec-websocket-protocol"),
        Some("spawn-terminal.v1")
    );
    assert_eq!(head.header("x-spawn-upgrade-grant"), None);
}

fn close_cleanly(mut conn: BufReader<TcpStream>) {
    // Client frames must be masked. An empty reason is a valid normal close.
    let frame = [0x88, 0x82, 0x11, 0x22, 0x33, 0x44, 0x12, 0xCA];
    conn.get_mut().write_all(&frame).expect("send close");
    let mut header = [0; 2];
    conn.read_exact(&mut header).expect("read close header");
    assert_eq!(header[0] & 0x0f, 8, "server close frame");
    let length = header[1] & 0x7f;
    assert!(length >= 2, "close payload has a status code");
    let mut payload = vec![0; length as usize];
    conn.read_exact(&mut payload).expect("read close payload");
    assert_eq!(u16::from_be_bytes([payload[0], payload[1]]), 1000);
}

enum Redemption {
    Accepted(Head, BufReader<TcpStream>),
    Refused(u16),
}

#[test]
fn attach_ticket_binding_replay_and_concurrent_redemption() {
    let server = Server::start();
    let ticket = server.mint_ticket("qa460a");

    // A ticket minted for A cannot be spent on B. The failed binding check
    // must not consume it, so the very next upgrade of A succeeds.
    let (wrong, mut wrong_conn) = upgrade(server.port, "qa460b", &ticket);
    assert_eq!(wrong.status, 403);
    let body = read_body(&mut wrong_conn, &wrong);
    assert!(
        String::from_utf8_lossy(&body).contains("different terminal"),
        "unexpected binding error: {}",
        String::from_utf8_lossy(&body)
    );

    let (first, first_conn) = upgrade(server.port, "qa460a", &ticket);
    assert_accepted(&first);
    close_cleanly(first_conn);

    let (replay, mut replay_conn) = upgrade(server.port, "qa460a", &ticket);
    assert_eq!(replay.status, 401);
    let _ = read_body(&mut replay_conn, &replay);

    // Four simultaneous upgrades with one fresh ticket have exactly one
    // winner; losing races must not fall through to an unauthenticated 401
    // before redemption or allow a second terminal stream.
    let race_ticket = server.mint_ticket("qa460a");
    let port = server.port;
    let outcomes = std::thread::scope(|scope| {
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let barrier = Arc::clone(&barrier);
            let ticket = race_ticket.clone();
            handles.push(scope.spawn(move || {
                barrier.wait();
                let (head, mut conn) = upgrade(port, "qa460a", &ticket);
                if head.status == 101 {
                    Redemption::Accepted(head, conn)
                } else {
                    let _ = read_body(&mut conn, &head);
                    Redemption::Refused(head.status)
                }
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("upgrade thread"))
            .collect::<Vec<_>>()
    });

    let mut accepted = 0;
    let mut refused = Vec::new();
    for outcome in outcomes {
        match outcome {
            Redemption::Accepted(head, conn) => {
                accepted += 1;
                assert_accepted(&head);
                close_cleanly(conn);
            }
            Redemption::Refused(status) => refused.push(status),
        }
    }
    assert_eq!(accepted, 1, "exactly one concurrent redemption");
    assert_eq!(refused, vec![401; 3], "three single-use race losers");
}
