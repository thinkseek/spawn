//! Shared raw-HTTP test harness for the `serve` handler.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;

use super::transport::BoundServer;
use super::{Shared, handle, open_networks, server_hosts};

#[derive(Debug)]
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) head: String,
    pub(super) body: serde_json::Value,
}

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
        agent_leases: Arc::new(super::agent_lease::AgentLeaseStore::default()),
        test_devices: None,
        gateway_bridge: None,
        cookie_domain: None,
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
    let mut raw_answer = Vec::new();
    client.read_to_end(&mut raw_answer).expect("read");
    worker.join().expect("handler");
    let sep = raw_answer.windows(4).position(|w| w == b"\r\n\r\n");
    let (head_bytes, body_bytes) = sep.map_or((raw_answer.as_slice(), &[][..]), |i| {
        (&raw_answer[..i], &raw_answer[i + 4..])
    });
    let head = String::from_utf8_lossy(head_bytes).into_owned();
    let is_chunked = head.lines().any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.split(',')
                    .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
        })
    });
    let decoded = if is_chunked {
        decode_chunked(body_bytes)
    } else {
        body_bytes.to_vec()
    };
    Answer {
        status: head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .expect("status line"),
        head,
        body: serde_json::from_slice(&decoded).unwrap_or(serde_json::Value::Null),
    }
}

fn decode_chunked(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") {
        let size_field = &rest[..line_end];
        let hex = size_field
            .split(|&b| b == b';')
            .next()
            .unwrap_or(size_field);
        let Ok(size) = usize::from_str_radix(String::from_utf8_lossy(hex).trim(), 16) else {
            break;
        };
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        let end = size.min(rest.len());
        out.extend_from_slice(&rest[..end]);
        rest = rest.get(end + 2..).unwrap_or(&[]);
    }
    out
}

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

#[test]
fn decode_chunked_preserves_multibyte_utf8_across_chunk_boundaries() {
    let json = r#"{"label":"Google · 中文"}"#.as_bytes();
    let dot_mid = json.iter().position(|&b| b == 0xC2).unwrap() + 1;
    let cjk_mid = json.windows(3).position(|w| w == "中".as_bytes()).unwrap() + 2;
    let mut framed = Vec::new();
    for (i, chunk) in [&json[..dot_mid], &json[dot_mid..cjk_mid], &json[cjk_mid..]]
        .into_iter()
        .enumerate()
    {
        let ext = if i == 1 { ";ext=1" } else { "" };
        framed.extend_from_slice(format!("{:x}{ext}\r\n", chunk.len()).as_bytes());
        framed.extend_from_slice(chunk);
        framed.extend_from_slice(b"\r\n");
    }
    framed.extend_from_slice(b"0\r\n\r\n");
    let parsed: serde_json::Value = serde_json::from_slice(&decode_chunked(&framed)).unwrap();
    assert_eq!(parsed["label"], "Google · 中文");
}
