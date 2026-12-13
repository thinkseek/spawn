//! Shared raw-HTTP test harness for the `serve` handler.
//!
//! These helpers live outside the (very large) `serve.rs` so the server
//! module stays under its code-health line cap. They are test-only and are
//! reused by `serve`'s own unit tests and the subscription center tests
//! (`serve/subscriptions/tests.rs`).

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;

use super::transport::BoundServer;
use super::{Shared, handle, open_networks, server_hosts};

/// One answer of `serve`'s request handler.
#[derive(Debug)]
pub(super) struct Answer {
    pub(super) status: u16,
    /// The status line and headers.
    pub(super) head: String,
    pub(super) body: serde_json::Value,
}

/// One raw exchange with `serve`'s request handler, `token` set (or
/// none), `open` as `SPAWN_SERVE_OPEN_NETWORKS` and `owner` as
/// `SPAWN_DATABASE_URL`: `raw` is sent as it is, `PORT` replaced by the
/// server's port.
pub(super) fn exchange(
    token: Option<&'static str>,
    open: &str,
    owner: Option<String>,
    raw: &str,
) -> Answer {
    use std::io::{Read, Write};
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let port = server.address().port();
    let shared = Shared {
        web: std::env::temp_dir(),
        token: token.map(str::to_string),
        port: Some(port),
        hosts: server_hosts("127.0.0.1:0", port),
        open: open_networks(Some(open)).expect("networks"),
        pools: Shared::pools_from_owner(owner),
        agent_socket: None,
        local_open: false,
        herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
        device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
        test_devices: None,
        subscriptions: super::subscriptions::Store::in_memory(),
        gateway_bridge: None,
        peers: server.peers(),
    };
    let worker = std::thread::spawn(move || {
        let request = server.recv().expect("request");
        handle(request, &shared).expect("answered");
    });
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .write_all(raw.replace("PORT", &port.to_string()).as_bytes())
        .expect("send");
    let mut answer = String::new();
    client.read_to_string(&mut answer).expect("read");
    worker.join().expect("handler");
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
    Answer {
        status: head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .expect("status line"),
        head: head.to_string(),
        body: serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
    }
}

/// A POST of `body` to `path`, sending `headers` (each ending in CRLF,
/// `PORT` replaced) and its length, to a server set up as [`exchange`]
/// says.
pub(super) fn post(
    token: Option<&'static str>,
    open: &str,
    owner: Option<String>,
    path: &str,
    headers: &str,
    body: &str,
) -> Answer {
    exchange(
        token,
        open,
        owner,
        &format!(
            "POST {path} HTTP/1.1\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
}
