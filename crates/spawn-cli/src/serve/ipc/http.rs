//! Strict HTTP/1.1 framing, limits, and header validation for `spawn-ipc-v1`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::os::unix::net::UnixStream;

use serde_json::{Value, json};

pub(super) const MAX_IPC_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 256;

type ParsedHeaders = (BTreeMap<String, String>, bool, Option<usize>);

pub(super) struct IpcRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) idempotency_key: Option<String>,
    pub(super) body: Vec<u8>,
    pub(super) close: bool,
}

impl IpcRequest {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .or_else(|| {
                self.headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value)
            })
            .map(String::as_str)
    }
}

pub(super) struct IpcResponse {
    pub(super) status: u16,
    pub(super) content_type: &'static str,
    pub(super) body: Vec<u8>,
    pub(super) headers: Vec<(&'static str, String)>,
    pub(super) close: bool,
}

impl IpcResponse {
    pub(super) fn text(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            body,
            headers: Vec::new(),
            close: false,
        }
    }

    pub(super) fn json(status: u16, value: &Value) -> Self {
        Self::text(
            status,
            "application/json; charset=utf-8",
            value.to_string().into_bytes(),
        )
    }

    pub(super) fn empty(status: u16) -> Self {
        Self::text(status, "application/json; charset=utf-8", Vec::new())
    }

    pub(super) fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub(super) fn with_close(mut self, close: bool) -> Self {
        self.close = close;
        self
    }
}

pub(super) enum ReadOutcome {
    Request(IpcRequest),
    Eof,
    Error {
        status: u16,
        code: &'static str,
        message: String,
        close: bool,
    },
}

fn read_error(status: u16, code: &'static str, msg: impl Into<String>, close: bool) -> ReadOutcome {
    ReadOutcome::Error {
        status,
        code,
        message: msg.into(),
        close,
    }
}

fn bad_request(msg: impl Into<String>, close: bool) -> ReadOutcome {
    read_error(400, "bad_request", msg, close)
}

pub(super) fn write_response(
    stream: &mut UnixStream,
    response: &IpcResponse,
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\n",
        response.status,
        reason_phrase(response.status),
        response.body.len()
    );
    if !response.body.is_empty() || response.status != 304 {
        let _ = write!(head, "Content-Type: {}\r\n", response.content_type);
    }
    for (name, value) in &response.headers {
        if value.bytes().any(|b| b == b'\r' || b == b'\n') {
            let safe = value.replace(['\r', '\n'], "");
            let _ = write!(head, "{name}: {safe}\r\n");
        } else {
            let _ = write!(head, "{name}: {value}\r\n");
        }
    }
    head.push_str(if response.close {
        "Connection: close\r\n\r\n"
    } else {
        "Connection: keep-alive\r\n\r\n"
    });
    stream.write_all(head.as_bytes())?;
    if !response.body.is_empty() {
        stream.write_all(&response.body)?;
    }
    stream.flush()
}

pub(super) fn write_json_error(
    stream: &mut UnixStream,
    status: u16,
    code: &str,
    message: &str,
    close: bool,
) -> std::io::Result<()> {
    write_response(
        stream,
        &IpcResponse::json(status, &json!({ "error": message, "code": code })).with_close(close),
    )
}

pub(in crate::serve) fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn invalid_data(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

fn read_crlf_line(
    reader: &mut BufReader<UnixStream>,
    max_len: usize,
) -> std::io::Result<Option<String>> {
    let mut raw = Vec::new();
    let cap = u64::try_from(max_len.saturating_add(1)).unwrap_or(u64::MAX);
    if (&mut *reader).take(cap).read_until(b'\n', &mut raw)? == 0 {
        return Ok(None);
    }
    if raw.len() > max_len {
        return Err(invalid_data("line exceeds limit"));
    }
    if !raw.ends_with(b"\r\n") {
        return Err(invalid_data("missing CRLF line ending"));
    }
    raw.truncate(raw.len() - 2);
    if raw.contains(&b'\r') || raw.contains(&b'\n') || raw.contains(&0) {
        return Err(invalid_data("control byte in HTTP head"));
    }
    let text = String::from_utf8(raw).map_err(|_| invalid_data("non-utf8 HTTP head"))?;
    Ok(Some(text))
}

pub(super) fn validate_idempotency_key(value: &str) -> Result<String, String> {
    if value.is_empty() || value.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(format!(
            "Idempotency-Key must be 1..={MAX_IDEMPOTENCY_KEY_LEN} bytes"
        ));
    }
    if value.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        return Err("Idempotency-Key contains control characters".to_string());
    }
    Ok(value.to_string())
}

fn max_body_bytes_for_path(path: &str) -> usize {
    if matches!(path, "/ipc/v1/node/agent-events" | "/ipc/v1/node/usage") {
        spawn_core::node_proto::Limit::AgentEvents.bytes()
    } else {
        MAX_IPC_BODY_BYTES
    }
}

fn resolve_idempotency_key(
    method: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Result<Option<String>, String> {
    if matches!(method, "GET" | "HEAD") {
        return Ok(None);
    }
    let raw_key = headers
        .get("idempotency-key")
        .ok_or_else(|| "Idempotency-Key header is mandatory on non-GET requests".to_string())?;
    let key = validate_idempotency_key(raw_key)?;
    let may_carry_key = !body.is_empty()
        && body.iter().copied().find(|b| !b.is_ascii_whitespace()) == Some(b'{')
        && (body.windows(5).any(|window| window == b"\"key\"")
            || body.windows(2).any(|window| window == b"\\u"));
    if may_carry_key
        && let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(body)
        && let Some(Value::String(body_key)) = obj.get("key")
        && body_key != &key
    {
        return Err("Idempotency-Key header differs from JSON body key".to_string());
    }
    Ok(Some(key))
}

pub(super) fn read_request(reader: &mut BufReader<UnixStream>) -> ReadOutcome {
    let first = match read_crlf_line(reader, MAX_REQUEST_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return ReadOutcome::Eof,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            return ReadOutcome::Eof;
        }
        Err(err) => return bad_request(format!("malformed request line: {err}"), true),
    };
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return bad_request("malformed HTTP/1.1 request line", true);
    };
    if version != "HTTP/1.1" || !target.starts_with('/') {
        return bad_request(
            "only HTTP/1.1 requests with origin-form targets are accepted",
            true,
        );
    }
    let (raw_headers, has_te, content_length) = match read_headers(reader) {
        Ok(parsed) => parsed,
        Err(msg) => return bad_request(msg, true),
    };
    if has_te {
        return read_error(
            411,
            "length_required",
            "Transfer-Encoding is forbidden on spawn-ipc-v1; send Content-Length",
            true,
        );
    }
    if !matches!(method, "GET" | "HEAD") && content_length.is_none() {
        return read_error(
            411,
            "length_required",
            "Content-Length is mandatory on non-GET IPC requests",
            true,
        );
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let body_len = content_length.unwrap_or(0);
    let max_body = max_body_bytes_for_path(path);
    if body_len > max_body {
        return read_error(
            413,
            "payload_too_large",
            format!("request body {body_len} exceeds limit ({max_body})"),
            true,
        );
    }
    let mut body = vec![0_u8; body_len];
    if body_len > 0
        && let Err(err) = reader.read_exact(&mut body)
    {
        return bad_request(format!("incomplete request body: {err}"), true);
    }
    let idempotency_key = match resolve_idempotency_key(method, &raw_headers, &body) {
        Ok(key) => key,
        Err(why) => return bad_request(why, false),
    };
    let close = raw_headers.get("connection").is_some_and(|v| {
        v.split(',')
            .any(|tok| tok.trim().eq_ignore_ascii_case("close"))
    });
    ReadOutcome::Request(IpcRequest {
        method: method.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        headers: raw_headers,
        idempotency_key,
        body,
        close,
    })
}

fn read_headers(reader: &mut BufReader<UnixStream>) -> Result<ParsedHeaders, String> {
    let mut headers = BTreeMap::new();
    let mut has_te = false;
    let mut content_length = None;
    for _ in 0..MAX_HEADERS {
        let line = read_crlf_line(reader, MAX_HEADER_LINE_BYTES)
            .map_err(|err| format!("malformed header: {err}"))?
            .ok_or_else(|| "unexpected EOF in headers".to_string())?;
        if line.is_empty() {
            return Ok((headers, has_te, content_length));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err("header missing colon".to_string());
        };
        let lower = name.trim_end().to_ascii_lowercase();
        if lower.is_empty() || lower.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
            return Err("invalid header name".to_string());
        }
        let val = value.trim().to_string();
        if lower == "transfer-encoding" {
            has_te = true;
        } else if lower == "content-length" {
            if content_length.is_some()
                || val.is_empty()
                || !val.bytes().all(|b| b.is_ascii_digit())
            {
                return Err("invalid or duplicate Content-Length".to_string());
            }
            content_length = Some(
                val.parse::<usize>()
                    .map_err(|_| "Content-Length overflow".to_string())?,
            );
        }
        headers
            .entry(lower)
            .and_modify(|existing: &mut String| {
                existing.push_str(", ");
                existing.push_str(&val);
            })
            .or_insert(val);
    }
    Err("too many headers".to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{BufReader, Read, Write as _};
    use std::os::unix::net::UnixStream;

    use super::*;

    fn request_with(headers: &[(&str, &str)]) -> IpcRequest {
        IpcRequest {
            method: "POST".to_string(),
            path: "/api/x".to_string(),
            query: String::new(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect::<BTreeMap<_, _>>(),
            idempotency_key: None,
            body: Vec::new(),
            close: false,
        }
    }

    #[test]
    fn header_lookup_is_case_insensitive_without_rewriting_names() {
        let req = request_with(&[("x-spawn-role", "viewer"), ("content-length", "3")]);
        assert_eq!(req.header("x-spawn-role"), Some("viewer"));
        assert_eq!(req.header("X-Spawn-Role"), Some("viewer"));
        assert_eq!(req.header("Content-Length"), Some("3"));
        assert_eq!(req.header("missing"), None);
    }

    #[test]
    fn idempotency_body_key_check_handles_plain_and_unicode_escaped_keys() {
        let headers: BTreeMap<String, String> =
            [("idempotency-key".to_string(), "hdr-key".to_string())].into();
        assert_eq!(
            resolve_idempotency_key("POST", &headers, br#"{"key":"hdr-key","v":1}"#),
            Ok(Some("hdr-key".to_string()))
        );
        assert!(
            resolve_idempotency_key("POST", &headers, br#"{"key":"other"}"#)
                .unwrap_err()
                .contains("differs")
        );
        assert!(
            resolve_idempotency_key("POST", &headers, br#"{"\u006bey":"other"}"#)
                .unwrap_err()
                .contains("differs")
        );
        assert_eq!(
            resolve_idempotency_key("POST", &headers, br#"{"other":1}"#),
            Ok(Some("hdr-key".to_string()))
        );
        assert_eq!(
            resolve_idempotency_key("POST", &headers, b"not json at all"),
            Ok(Some("hdr-key".to_string()))
        );
        assert_eq!(resolve_idempotency_key("GET", &headers, b"{}"), Ok(None));
    }

    #[test]
    fn crlf_line_caps_controls_and_encoding() {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(b"GET / HTTP/1.1\r\n").unwrap();
        let mut reader = BufReader::new(server);
        assert_eq!(
            read_crlf_line(&mut reader, 64).unwrap(),
            Some("GET / HTTP/1.1".to_string())
        );

        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(b"GET /a\rb HTTP/1.1\r\n").unwrap();
        let mut reader = BufReader::new(server);
        assert!(read_crlf_line(&mut reader, 64).is_err());

        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(&[0xff, 0xfe, b'\r', b'\n']).unwrap();
        let mut reader = BufReader::new(server);
        assert!(read_crlf_line(&mut reader, 64).is_err());

        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(b"too-long\r\n").unwrap();
        let mut reader = BufReader::new(server);
        assert!(read_crlf_line(&mut reader, 4).is_err());
    }

    #[test]
    fn write_response_strips_crlf_from_header_values_only() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut writer = server;
        let response = IpcResponse::text(200, "text/plain", b"ok".to_vec())
            .with_header("X-Clean", "plain")
            .with_header("X-Dirty", "a\r\nb");
        write_response(&mut writer, &response).unwrap();
        drop(writer);
        let mut raw = String::new();
        client.read_to_string(&mut raw).unwrap();
        assert!(raw.contains("X-Clean: plain\r\n"));
        assert!(raw.contains("X-Dirty: ab\r\n"));
        assert!(!raw.contains("X-Dirty: a\r\nb"));
    }
}
