//! Real `spawn serve` HTTP admission and WebSocket attach-ticket contracts:
//! lazy-body auth refusal, giant Content-Length 413 on GET/HEAD, GET->HEAD->GET
//! keep-alive pipelining, ambiguous CL/TE 400 rejection, and attach-ticket
//! terminal binding, replay refusal, and 4-way concurrent redemption race.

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
const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const RFC_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
static SEQ: AtomicU64 = AtomicU64::new(0);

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
        let l = UnixListener::bind(&path).unwrap();
        l.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&stop);
        let accept = std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match l.accept() {
                    Ok((s, _)) => {
                        std::thread::spawn(move || serve_fake_herdr(s));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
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
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }
}
impl Drop for FakeHerdr {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_herdr_frame(r: &mut BufReader<UnixStream>) -> Option<(u32, u8, Vec<u8>)> {
    let mut h = [0u8; 9];
    r.read_exact(&mut h).ok()?;
    let len = u32::from_le_bytes(h[5..9].try_into().ok()?) as usize;
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).ok()?;
    Some((u32::from_le_bytes(h[0..4].try_into().ok()?), h[4], buf))
}

fn serve_fake_herdr(mut s: UnixStream) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut line = String::new();
    if r.read_line(&mut line).is_err() {
        return;
    }
    let Ok(rpc) = serde_json::from_str::<serde_json::Value>(&line) else {
        return;
    };
    let id = rpc.get("id").cloned().unwrap_or(serde_json::Value::Null);
    if rpc.get("method").and_then(serde_json::Value::as_str) != Some("hello") {
        let addr = rpc
            .pointer("/params/terminal")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("qa460a");
        let _ = writeln!(
            s,
            "{}",
            serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"address": addr, "state": "live", "labels": {"spawn_owner": "contract-owner", "spawn_terminal": addr}, "cols": 80, "rows": 24}})
        );
        return;
    }
    if writeln!(
        s,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"framed": true}})
    )
    .is_err()
    {
        return;
    }
    let Some((0, 0, payload)) = read_herdr_frame(&mut r) else {
        return;
    };
    let att: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(
        (&att["method"], &att["params"]["resize_notifications"]),
        (
            &serde_json::json!("terminal.attach"),
            &serde_json::json!(true)
        )
    );
    let rep = serde_json::to_vec(&serde_json::json!({"jsonrpc": "2.0", "id": att["id"], "result": {"channel": 7, "resize_notifications": true}})).unwrap();
    let mut frame = Vec::with_capacity(9 + rep.len());
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame.push(0);
    frame.extend_from_slice(&u32::try_from(rep.len()).unwrap().to_le_bytes());
    frame.extend_from_slice(&rep);
    if s.write_all(&frame).and_then(|()| s.flush()).is_err() {
        return;
    }
    while read_herdr_frame(&mut r).is_some() {}
}

struct Server {
    child: Child,
    dir: PathBuf,
    port: u16,
    viewer: String,
    herdr: FakeHerdr,
}
impl Server {
    fn start() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let root = if Path::new("/tmp").is_dir() {
            fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
        } else {
            std::env::temp_dir()
        };
        let dir = (0..32)
            .find_map(|_| {
                let cand = root.join(format!(
                    "sp-woc-{}-{}",
                    std::process::id(),
                    SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&cand)
                    .ok()
                    .map(|()| cand)
            })
            .expect("unique dir");
        let guard = ScratchGuard(dir.clone());
        fs::create_dir_all(dir.join("web")).unwrap();
        fs::write(
            dir.join("web/index.html"),
            b"<!doctype html><title>contract</title>",
        )
        .unwrap();
        fs::write(dir.join("web/marker.txt"), MARKER).unwrap();
        let master = format!("http-contract-master-{}", std::process::id());
        let herdr = FakeHerdr::start(&dir);
        let child = Command::new(BIN)
            .args([
                "serve",
                "--address",
                "127.0.0.1:0",
                "--web",
                dir.join("web").to_str().unwrap(),
            ])
            .env("SPAWN_SERVE_TOKEN", &master)
            .env("HC_SOCKET", &herdr.path)
            .env_remove("SPAWN_DATABASE_URL")
            .env_remove("SPAWN_CONFIG")
            .stdout(Stdio::from(
                fs::File::create(dir.join("serve.out")).unwrap(),
            ))
            .stderr(Stdio::from(
                fs::File::create(dir.join("serve.err")).unwrap(),
            ))
            .spawn()
            .unwrap();
        let mut srv = Self {
            child,
            dir,
            port: 0,
            viewer: String::new(),
            herdr,
        };
        std::mem::forget(guard);
        let dl = Instant::now() + Duration::from_secs(45);
        srv.port = loop {
            if let Ok(Some(st)) = srv.child.try_wait() {
                panic!(
                    "serve exited ({st}): {}",
                    fs::read_to_string(srv.dir.join("serve.err")).unwrap_or_default()
                );
            }
            let txt = fs::read_to_string(srv.dir.join("serve.out")).unwrap_or_default();
            if let Some(i) = txt.find("http://127.0.0.1:") {
                let d: String = txt[i + 17..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if let Ok(p) = d.parse::<u16>() {
                    break p;
                }
            }
            assert!(Instant::now() < dl);
            std::thread::sleep(Duration::from_millis(40));
        };
        let tok = Command::new(BIN)
            .args(["serve", "viewer-token", "--ttl", "1h"])
            .env("SPAWN_SERVE_TOKEN", &master)
            .env_remove("SPAWN_DATABASE_URL")
            .env_remove("SPAWN_CONFIG")
            .output()
            .unwrap();
        assert!(tok.status.success());
        String::from_utf8(tok.stdout)
            .unwrap()
            .trim()
            .clone_into(&mut srv.viewer);
        srv
    }
    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
    fn mint_ticket(&self, address: &str) -> String {
        let h = self.host();
        let mut c = connect(self.port);
        c.get_mut()
            .write_all(&req(
                "POST",
                &format!("/api/agents/{address}/attach-ticket"),
                &[
                    ("Host", h.clone()),
                    ("Origin", format!("http://{h}")),
                    ("Authorization", format!("Bearer {}", self.viewer)),
                    ("Content-Length", "0".into()),
                    ("Connection", "close".into()),
                ],
            ))
            .unwrap();
        let hd = read_head(&mut c);
        let body = read_body(&mut c, &hd);
        assert_eq!(hd.status, 200, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["ticket"]
            .as_str()
            .unwrap()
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

fn connect(port: u16) -> BufReader<TcpStream> {
    let addr = ("127.0.0.1", port)
        .to_socket_addrs()
        .unwrap()
        .next()
        .unwrap();
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    BufReader::new(s)
}

fn req(method: &str, target: &str, hdrs: &[(&str, String)]) -> Vec<u8> {
    let mut raw = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
    for (k, v) in hdrs {
        raw.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    raw.extend_from_slice(b"\r\n");
    raw
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
}
impl Head {
    fn h(&self, k: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }
}

fn read_head(r: &mut BufReader<TcpStream>) -> Head {
    let mut lines = Vec::new();
    loop {
        let mut l = String::new();
        assert!(r.read_line(&mut l).unwrap() > 0);
        if l == "\r\n" {
            break;
        }
        lines.push(l);
    }
    let status = lines[0].split_whitespace().nth(1).unwrap().parse().unwrap();
    let headers = lines[1..]
        .iter()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().into(), v.trim().into()))
        .collect();
    Head { status, headers }
}

fn read_body(r: &mut BufReader<TcpStream>, h: &Head) -> Vec<u8> {
    let len = h
        .h("content-length")
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).unwrap();
    buf
}

fn upgrade(port: u16, address: &str, ticket: &str) -> (Head, BufReader<TcpStream>) {
    let h = format!("127.0.0.1:{port}");
    let mut c = connect(port);
    c.get_mut()
        .write_all(&req(
            "GET",
            &format!("/api/agents/{address}/attach"),
            &[
                ("Host", h.clone()),
                ("Origin", format!("http://{h}")),
                ("Upgrade", "websocket".into()),
                ("Connection", "Upgrade".into()),
                ("Sec-WebSocket-Key", RFC_KEY.into()),
                ("Sec-WebSocket-Version", "13".into()),
                (
                    "Sec-WebSocket-Protocol",
                    format!("spawn-terminal.v1, spawn-attach-ticket-{ticket}"),
                ),
            ],
        ))
        .unwrap();
    let hd = read_head(&mut c);
    (hd, c)
}

fn close_ws(mut c: BufReader<TcpStream>) {
    c.get_mut()
        .write_all(&[0x88, 0x82, 0x11, 0x22, 0x33, 0x44, 0x12, 0xCA])
        .unwrap();
    let mut h = [0u8; 2];
    c.read_exact(&mut h).unwrap();
    assert_eq!(h[0] & 0x0f, 8);
    let mut p = vec![0u8; (h[1] & 0x7f) as usize];
    c.read_exact(&mut p).unwrap();
    assert_eq!(u16::from_be_bytes([p[0], p[1]]), 1000);
}

fn verify_attach_ticket_binding_and_replay_race(srv: &Server) {
    let ticket = srv.mint_ticket("qa460a");
    let (wrong, mut wrong_conn) = upgrade(srv.port, "qa460b", &ticket);
    assert_eq!(wrong.status, 403);
    assert!(
        String::from_utf8_lossy(&read_body(&mut wrong_conn, &wrong)).contains("different terminal")
    );
    let (ok, ok_conn) = upgrade(srv.port, "qa460a", &ticket);
    assert_eq!(
        (
            ok.status,
            ok.h("sec-websocket-accept"),
            ok.h("sec-websocket-protocol"),
            ok.h("x-spawn-upgrade-grant")
        ),
        (101, Some(RFC_ACCEPT), Some("spawn-terminal.v1"), None)
    );
    close_ws(ok_conn);
    assert_eq!(upgrade(srv.port, "qa460a", &ticket).0.status, 401);

    let race = srv.mint_ticket("qa460a");
    let port = srv.port;
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let barrier = Arc::new(Barrier::new(4));
        (0..4)
            .map(|_| {
                let (bar, tok) = (Arc::clone(&barrier), race.clone());
                scope.spawn(move || {
                    bar.wait();
                    let (head, mut conn) = upgrade(port, "qa460a", &tok);
                    if head.status == 101 {
                        close_ws(conn);
                    } else {
                        let _ = read_body(&mut conn, &head);
                    }
                    head.status
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    assert_eq!(statuses.iter().filter(|&&x| x == 101).count(), 1);
    assert_eq!(statuses.iter().filter(|&&x| x == 401).count(), 3);
}

#[test]
fn http_admission_and_attach_ticket_binding_replay_race_contracts() {
    let srv = Server::start();
    let host = srv.host();

    let t0 = Instant::now();
    let mut conn = connect(srv.port);
    conn.get_mut()
        .write_all(&req(
            "POST",
            "/api/agents/contract/attach-ticket",
            &[
                ("Host", host.clone()),
                ("Origin", format!("http://{host}")),
                ("Content-Length", "2048".into()),
                ("Connection", "close".into()),
            ],
        ))
        .unwrap();
    let head = read_head(&mut conn);
    assert_eq!(head.status, 401);
    assert!(
        head.h("www-authenticate")
            .is_some_and(|v| v.contains("Bearer"))
            && t0.elapsed() < Duration::from_secs(3)
    );

    let giant = (4 * 1024 * 1024 + 1).to_string();
    for method in ["GET", "HEAD"] {
        let mut req_conn = connect(srv.port);
        req_conn
            .get_mut()
            .write_all(&req(
                method,
                "/",
                &[
                    ("Host", host.clone()),
                    ("Content-Length", giant.clone()),
                    ("Connection", "close".into()),
                ],
            ))
            .unwrap();
        let resp = read_head(&mut req_conn);
        assert_eq!(
            (resp.status, resp.h("content-length"), resp.h("connection")),
            (413, Some("44"), Some("close"))
        );
        if method == "GET" {
            assert_eq!(
                read_body(&mut req_conn, &resp),
                b"{\"error\":\"request content length too large\"}"
            );
        } else {
            let mut extra_bytes = Vec::new();
            req_conn.read_to_end(&mut extra_bytes).unwrap();
            assert!(extra_bytes.is_empty());
        }
    }

    let mut pipe = connect(srv.port);
    for method in ["GET", "HEAD", "GET"] {
        pipe.get_mut()
            .write_all(&req(method, "/marker.txt", &[("Host", host.clone())]))
            .unwrap();
    }
    for i in 0..3 {
        let resp = read_head(&mut pipe);
        assert_eq!(resp.status, 200);
        if i != 1 {
            assert_eq!(read_body(&mut pipe, &resp), MARKER);
        }
    }
    for hdrs in [
        vec![
            ("Content-Length", "0".into()),
            ("Content-Length", "5".into()),
            ("Host", host.clone()),
            ("Connection", "close".into()),
        ],
        vec![
            ("Transfer-Encoding", "chunked".into()),
            ("Content-Length", "0".into()),
            ("Host", host.clone()),
            ("Connection", "close".into()),
        ],
    ] {
        let mut bad_conn = connect(srv.port);
        bad_conn
            .get_mut()
            .write_all(&req("POST", "/api/agents/contract/attach-ticket", &hdrs))
            .unwrap();
        assert_eq!(read_head(&mut bad_conn).status, 400);
    }
    verify_attach_ticket_binding_and_replay_race(&srv);
}
