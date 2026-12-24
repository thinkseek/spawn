//! Shared by the gateway's integration tests: the golden fixtures of
//! `spawn-node-proto`, a gateway served in-process on `127.0.0.1:0`, and a
//! raw HTTP/1.1 client (so every byte on the wire is the test's).

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use spawn_node_gateway::http::Timeouts;
use spawn_node_gateway::{Connector, Gateway, Settings, StagingLimits, spawn_with};
use spawn_node_proto::response::{RequestId, verify_response};
use spawn_node_proto::{Method, NodeSigner, SigningKey};

pub fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../spawn-node-proto/testdata/node-protocol-v1")
}

pub fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

pub fn vectors() -> Value {
    serde_json::from_slice(&read("vectors.json")).expect("vectors.json")
}

pub fn v(key: &str) -> String {
    vectors()[key].as_str().expect(key).to_string()
}

fn seed(key: &str) -> [u8; 32] {
    let text = v(key);
    let bytes = spawn_node_proto::codec::unhex(&text, 64).expect("a hex seed");
    bytes.try_into().expect("32 bytes")
}

pub fn node_key() -> SigningKey {
    SigningKey::from_seed(&seed("node_seed_hex")).unwrap()
}

pub fn primary_key() -> SigningKey {
    SigningKey::from_seed(&seed("primary_seed_hex")).unwrap()
}

pub fn boot_id() -> String {
    v("boot_id")
}

pub fn node_id() -> String {
    v("node_id")
}

pub fn signer() -> NodeSigner {
    NodeSigner::new(node_key(), &boot_id()).unwrap()
}

pub fn now_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A test's scratch directory, emptied first.
pub fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "spawn-node-gateway-it-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Core gateway harness shared by every integration test binary: binds a
/// loopback gateway and removes its scratch tree on drop.
pub struct CoreHarness {
    pub addr: SocketAddr,
    /// The test's scratch directory, removed when the harness is dropped.
    pub root: PathBuf,
}

impl Drop for CoreHarness {
    fn drop(&mut self) {
        // The workers keep running (they end with the process); open files
        // under the directory do not keep it from going.
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl CoreHarness {
    pub fn start_inner(
        name: &str,
        connector: Connector,
        prefix: &str,
        timeouts: Timeouts,
        workers: usize,
        staging_limits: StagingLimits,
    ) -> (Self, Arc<Gateway>, Arc<AtomicU64>) {
        let root = scratch(name);
        let artifacts = root.join("artifacts");
        let results = root.join("results");
        let cas_dir = root.join("cas");
        std::fs::create_dir_all(&artifacts).unwrap();
        std::fs::create_dir_all(&results).unwrap();
        std::fs::create_dir_all(&cas_dir).unwrap();
        let clock = Arc::new(AtomicU64::new(0));
        let ticking = Arc::clone(&clock);
        let gateway = Arc::new(
            Gateway::new(Settings {
                primary: primary_key(),
                cells: vec!["c0".to_string()],
                public_prefix: prefix.to_string(),
                artifacts,
                results,
                cas_dir: Some(cas_dir),
                staging_limits,
                s3_offload: None,
                raw_archive_pubkey: None,
                raw_sessions_dir: None,
                clock: Arc::new(move || match ticking.load(Ordering::SeqCst) {
                    0 => now_ms(),
                    fixed => fixed,
                }),
                connector,
                db_pool: spawn_node_gateway::DEFAULT_DB_POOL,
                db_acquire_ms: spawn_node_gateway::dbpool::DEFAULT_DB_ACQUIRE_MS,
            })
            .expect("the results spool is this gateway's"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = spawn_with(listener, &gateway, workers, timeouts)
            .unwrap()
            .addr();
        (Self { addr, root }, gateway, clock)
    }

    /// A request with these headers (and `Content-Length` when `body` is
    /// not `None`).
    pub fn send(
        &self,
        method: &str,
        target: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Reply {
        send_to(self.addr, method, target, headers, body)
    }

    /// A request signed by `signer` (see [`Req`]), with `extra` headers.
    pub fn signed(
        &self,
        signer: &NodeSigner,
        request: &Req<'_>,
        extra: &[(String, String)],
    ) -> Reply {
        let envelope = signer
            .sign(
                request.method,
                request.target,
                request.seq,
                request.ts_ms,
                request.signed_body,
            )
            .unwrap();
        let mut headers: Vec<(String, String)> = envelope
            .to_headers()
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect();
        headers.extend_from_slice(extra);
        self.send(
            request.method.as_str(),
            request.target,
            &headers,
            request.body,
        )
    }
}

/// One raw request to `addr`, its answer (a `HEAD`'s has no body).
pub fn raw_to(addr: SocketAddr, bytes: &[u8]) -> Reply {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .unwrap();
    // A refused upload may be closed before all of it is written.
    let _ = stream.write_all(bytes);
    if bytes.starts_with(b"HEAD ") {
        Reply::read_with(&mut stream, true)
    } else {
        Reply::read_from(&mut stream)
    }
}

/// A request to `addr` with these headers (and `Content-Length` when
/// `body` is not `None`).
pub fn send_to(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Reply {
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: gateway\r\n");
    for (name, value) in headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if let Some(body) = body {
        let _ = write!(head, "Content-Length: {}\r\n", body.len());
    }
    head.push_str("Connection: close\r\n\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body.unwrap_or_default());
    raw_to(addr, &bytes)
}

/// A request to sign: the signature covers `signed_body` (the whole body,
/// or a result's metadata line); `body` is sent (with its
/// `Content-Length`) when not `None`.
pub struct Req<'a> {
    pub method: Method,
    pub target: &'a str,
    pub seq: u64,
    pub ts_ms: u64,
    pub signed_body: &'a [u8],
    pub body: Option<&'a [u8]>,
}

/// An answer as received.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn read_from(stream: &mut TcpStream) -> Self {
        Self::read_with(stream, false)
    }

    fn read_with(stream: &mut TcpStream, head_only: bool) -> Self {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("a status line");
        let status = line
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("status line {line:?}"));
        let mut headers = Vec::new();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let text = line.trim_end_matches(['\r', '\n']);
            if text.is_empty() {
                break;
            }
            let (name, value) = text.split_once(':').unwrap();
            headers.push((name.to_string(), value.trim().to_string()));
        }
        let len: usize = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
            .map(|(_, value)| value.parse().unwrap())
            .expect("every answer has a Content-Length");
        let mut body = vec![0; len];
        if head_only {
            body.clear();
        } else {
            reader.read_exact(&mut body).unwrap();
        }
        Self {
            status,
            headers,
            body,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| {
            panic!(
                "{} body {:?}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    /// Checks the response signature against the fixtures' primary for the
    /// request `(node_id, boot_id, seq)`; returns `server_time_ms`.
    pub fn verify(&self, node_id: &str, boot_id: &str, seq: u64) -> u64 {
        verify_response(
            &primary_key().public_key(),
            self.status,
            RequestId {
                node_id,
                boot_id,
                seq,
            },
            self.header("Spawn-Primary-Key").expect("Spawn-Primary-Key"),
            self.header("Spawn-Primary-Sig").expect("Spawn-Primary-Sig"),
            &self.body,
        )
        .unwrap_or_else(|error| panic!("{} answer does not verify: {error}", self.status))
    }
}
