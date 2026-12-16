//! Redacted server-error capture and the bounded JSONL spool shared by the

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread;

use libc;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

use crate::redact::{REDACTED, redact};
use crate::time::{Clock, SystemClock};

/// Environment variable naming the JSONL server-error spool.
pub const ENV_LOG_PATH: &str = "SPAWN_SERVER_ERRORS_LOG";

/// Environment variable carrying the build SHA. At compile time the leaf
pub const ENV_BUILD_SHA: &str = "SPAWN_BUILD_SHA";

/// Environment variable carrying the release build version (for example
pub const ENV_BUILD_VERSION: &str = "SPAWN_BUILD_VERSION";

/// File name of the spool inside the default per-user state directory.
pub const DEFAULT_FILE_NAME: &str = "server-errors.jsonl";

/// A spool file rotates to `<file>.1` once its length reaches this many
pub const SPOOL_MAX_BYTES: u64 = 1024 * 1024;

/// Maximum number of characters kept in a redacted error summary.
pub const MAX_SUMMARY_CHARS: usize = 500;

/// Maximum number of characters kept in a sanitized route.
pub const MAX_ROUTE_CHARS: usize = 512;

/// Maximum number of characters kept in a build SHA.
pub const MAX_BUILD_SHA_CHARS: usize = 64;

/// Generous safety ceiling on raw summary bytes entering the redaction
pub const MAX_RAW_SUMMARY_SAFETY_BYTES: usize = 64 * 1024;

/// Maximum bytes of the *redacted* summary retained in the spool and alert
pub const MAX_REDACTED_SUMMARY_BYTES: usize = 1024;

/// Maximum raw route bytes admitted to the scrub/redact pipeline.
pub const MAX_RAW_ROUTE_BYTES: usize = 2048;

/// Capacity of the bounded capture-to-flusher channel. Captures use
pub const SINK_QUEUE_CAPACITY: usize = 256;

/// The service that produced a [`ServerErrorRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Service {
    /// `spawn serve`: the observer/API HTTP server (tiny_http).
    #[serde(rename = "serve")]
    SpawnServe,
    /// `spawn-node-gateway`: the node ledger HTTP front (custom HTTP).
    #[serde(rename = "node-gateway")]
    SpawnNodeGateway,
}

impl Service {
    /// The stable one-word slug for this service.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::SpawnServe => "serve",
            Self::SpawnNodeGateway => "node-gateway",
        }
    }

    /// Parse a slug produced by [`Service::slug`].
    pub fn from_slug(text: &str) -> Option<Self> {
        match text {
            "serve" => Some(Self::SpawnServe),
            "node-gateway" => Some(Self::SpawnNodeGateway),
            _ => None,
        }
    }
}

/// One captured server error, serialized as one JSON line of the spool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerErrorRecord {
    /// The service that saw the error (`serve` or `node-gateway`).
    pub service: Service,
    /// The request path with query/fragment stripped and secrets redacted.
    pub route: String,
    /// The HTTP status (`>= 500` for response captures; always `500` for
    pub status: u16,
    /// Stable 16-hex FNV-1a-64 fingerprint of the normalized
    pub fingerprint: String,
    /// The redacted, length-bounded error summary. Never contains a raw
    pub summary: String,
    /// Capture time, Unix milliseconds.
    pub at_ms: i64,
    /// The build SHA the capturing binary was compiled with
    pub build_sha: Option<String>,
}

/// What the panic hook captured on a panicking thread, consumed by the
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicNote {
    /// The panic payload's display message (redaction happens at record
    pub message: String,
    /// `file:line:col` of the panic site, when the hook could name it.
    pub location: Option<String>,
}

/// Current wall clock as Unix milliseconds, saturating at `i64::MAX`.
#[must_use]
pub fn now_ms() -> i64 {
    SystemClock.now().0
}

static COMPILED_BUILD_SHA: OnceLock<&'static str> = OnceLock::new();
static COMPILED_BUILD_VERSION: OnceLock<&'static str> = OnceLock::new();

fn set_once(cell: &OnceLock<&'static str>, value: Option<&'static str>) {
    if let Some(v) = value {
        let _ = cell.set(v);
    }
}

/// Register the leaf binary's compile-time `SPAWN_BUILD_SHA` value once at startup.
pub fn register_compiled_build_sha(sha: Option<&'static str>) {
    set_once(&COMPILED_BUILD_SHA, sha);
}

/// The raw compile-time `SPAWN_BUILD_SHA` registered at startup by the leaf binary.
#[must_use]
pub fn compiled_build_sha() -> Option<&'static str> {
    COMPILED_BUILD_SHA.get().copied()
}

/// Register the leaf binary's compile-time `SPAWN_BUILD_VERSION` once at startup.
pub fn register_compiled_build_version(version: Option<&'static str>) {
    set_once(&COMPILED_BUILD_VERSION, version);
}

/// The raw compile-time `SPAWN_BUILD_VERSION` registered at startup.
#[must_use]
pub fn compiled_build_version() -> Option<&'static str> {
    COMPILED_BUILD_VERSION.get().copied()
}

/// The trimmed registered build version, or `fallback` when none was stamped.
#[must_use]
pub fn compiled_build_version_or(fallback: &str) -> &str {
    compiled_build_version()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(fallback)
}

/// The build SHA attributed to captured errors.
#[must_use]
#[allow(clippy::disallowed_methods)]
pub fn build_sha() -> Option<String> {
    let runtime_env = std::env::var(ENV_BUILD_SHA).ok();
    [runtime_env.as_deref(), compiled_build_sha()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_BUILD_SHA_CHARS))
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

fn truncate_bytes_at_char_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Normalize a raw request target into a safe route: drop the query string
#[must_use]
pub fn sanitize_route(raw_url: &str) -> String {
    let path = raw_url.split(['?', '#']).next().unwrap_or("/").trim();
    let path = if path.is_empty() || !path.starts_with('/') {
        "/"
    } else {
        path
    };
    let bounded = truncate_bytes_at_char_boundary(path, MAX_RAW_ROUTE_BYTES);
    truncate_chars(&redact(bounded), MAX_ROUTE_CHARS)
}

/// Redact a free-text error summary and bound its length.
#[must_use]
pub fn redact_summary(raw: &str) -> String {
    let safety_capped = raw.len() > MAX_RAW_SUMMARY_SAFETY_BYTES;
    let safety = truncate_bytes_at_char_boundary(raw, MAX_RAW_SUMMARY_SAFETY_BYTES);
    let safety = scrub_truncated_authority_tail(safety, safety_capped);
    let scrubbed = scrub_inline_secrets(&safety);
    let redacted = redact(&scrubbed);
    let byte_bounded = truncate_bytes_at_char_boundary(&redacted, MAX_REDACTED_SUMMARY_BYTES);
    truncate_chars(byte_bounded, MAX_SUMMARY_CHARS)
}

fn scrub_truncated_authority_tail(text: &str, capped_by_safety: bool) -> String {
    if !capped_by_safety {
        return text.to_owned();
    }
    let Some(marker) = text.rfind("://") else {
        return text.to_owned();
    };
    let authority_start = marker + 3;
    let tail = &text[authority_start..];
    let unresolved = tail
        .bytes()
        .all(|byte| !byte.is_ascii_whitespace() && byte != b'/');
    if !unresolved {
        return text.to_owned();
    }
    let Some(colon) = tail.find(':') else {
        return text.to_owned();
    };
    let mut out = String::with_capacity(authority_start + colon + 1 + REDACTED.len());
    out.push_str(&text[..=(authority_start + colon)]);
    out.push_str(REDACTED);
    out
}

fn scrub_inline_secrets(text: &str) -> String {
    let text = scrub_dsn_userinfo(text);
    let text = scrub_credential_headers(&text);
    scrub_url_query_fragment(&text)
}

fn scrub_dsn_userinfo(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"://") {
            let start = at + 3;
            let end = start
                + bytes[start..]
                    .iter()
                    .take_while(|byte| {
                        !byte.is_ascii_whitespace()
                            && !matches!(
                                byte,
                                b'/' | b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b'`'
                            )
                    })
                    .count();
            let head = &bytes[start..end];
            if let Some(last_at) = head.iter().rposition(|byte| *byte == b'@')
                && let Some(colon) = head[..last_at].iter().position(|byte| *byte == b':')
                && !head[..colon].contains(&b'/')
                && colon + 1 < last_at
                && &head[colon + 1..last_at] != REDACTED.as_bytes()
            {
                out.extend_from_slice(&bytes[at..=start + colon]);
                out.extend_from_slice(REDACTED.as_bytes());
                out.push(b'@');
                at = start + last_at + 1;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_header_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

fn is_credential_header_name(name: &[u8]) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_slice(),
        b"authorization" | b"proxy-authorization" | b"cookie"
    ) || [&b"-token"[..], b"-key", b"-secret", b"-password"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

fn scrub_credential_headers(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let boundary = at == 0 || !is_header_word_byte(bytes[at - 1]);
        let name_len = bytes[at..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-')
            .count();
        if boundary
            && name_len > 0
            && is_credential_header_name(&bytes[at..at + name_len])
            && let Some(rewrite) = plan_header_rewrite(bytes, at, at + name_len)
        {
            out.extend_from_slice(&bytes[at..rewrite.secret_start]);
            out.extend_from_slice(REDACTED.as_bytes());
            at = rewrite.secret_end;
            continue;
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct HeaderRewrite {
    secret_start: usize,
    secret_end: usize,
}

fn plan_header_rewrite(bytes: &[u8], name_at: usize, name_end: usize) -> Option<HeaderRewrite> {
    let key_open = if name_at > 0 {
        bytes.get(name_at - 1).copied()
    } else {
        None
    };
    let json_key = matches!(key_open, Some(b'"' | b'\''));
    let mut p = skip_ascii_hspace(bytes, name_end);
    if matches!(bytes.get(p), Some(&b'"' | &b'\'')) {
        p += 1;
        p = skip_ascii_hspace(bytes, p);
    }
    let separator = *bytes.get(p)?;
    if separator != b':' && separator != b'=' {
        return None;
    }
    p = skip_ascii_hspace(bytes, p + 1);
    if json_key && separator == b':' && matches!(bytes.get(p), Some(&b'"' | &b'\'')) {
        return plan_json_string_field(bytes, p);
    }
    if bytes[name_at..name_end].eq_ignore_ascii_case(b"cookie") {
        plan_cookie_rewrite(bytes, p)
    } else {
        plan_scheme_then_token(bytes, p)
    }
}

fn plan_json_string_field(bytes: &[u8], val_open: usize) -> Option<HeaderRewrite> {
    let quote = *bytes.get(val_open)?;
    let inner_start = val_open + 1;
    let close = scan_quoted_string_close(bytes, inner_start, quote);
    let inner = bytes.get(inner_start..close).unwrap_or(&[]);
    if trim_ascii_whitespace(inner) == REDACTED.as_bytes() {
        return None;
    }
    if let Some(payload_offset) = leading_scheme_payload_offset(inner) {
        let payload_start = inner_start + payload_offset;
        let payload = bytes.get(payload_start..close).unwrap_or(&[]);
        if payload.is_empty() || trim_ascii_whitespace(payload) == REDACTED.as_bytes() {
            return None;
        }
        return Some(HeaderRewrite {
            secret_start: payload_start,
            secret_end: close,
        });
    }
    Some(HeaderRewrite {
        secret_start: inner_start,
        secret_end: close,
    })
}

fn escape_step(bytes: &[u8], i: usize) -> usize {
    if bytes
        .get(i + 1)
        .is_some_and(|&b| b != b'\r' && b != b'\n' && b < 0x80)
    {
        2
    } else {
        1
    }
}

fn scan_quoted_string_close(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' | b'\n' => return i,
            b'\\' => i += escape_step(bytes, i),
            q if q == quote => return i,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let is_ws = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
    let start = bytes.iter().position(|b| !is_ws(b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_ws(b))
        .map_or(start, |i| i + 1);
    bytes.get(start..end).unwrap_or(&[])
}

fn leading_scheme_payload_offset(value: &[u8]) -> Option<usize> {
    let w = value.iter().take_while(|b| b.is_ascii_alphabetic()).count();
    (w > 0 && matches!(value.get(w), Some(&b' ' | &b'\t'))).then(|| skip_ascii_hspace(value, w + 1))
}

fn skip_ascii_hspace(bytes: &[u8], mut p: usize) -> usize {
    while matches!(bytes.get(p), Some(&b' ' | &b'\t')) {
        p += 1;
    }
    p
}

fn plan_cookie_rewrite(bytes: &[u8], value_start: usize) -> Option<HeaderRewrite> {
    if bytes
        .get(value_start..)
        .is_some_and(|r| r.starts_with(REDACTED.as_bytes()))
    {
        return None;
    }
    let mut end = value_start;
    let mut quoted: Option<u8> = None;
    while end < bytes.len() {
        let byte = bytes[end];
        if let Some(quote) = quoted {
            if byte == b'\\' {
                end += escape_step(bytes, end);
                continue;
            }
            if byte == quote {
                quoted = None;
            } else if matches!(byte, b'\n' | b'\r') {
                break;
            }
        } else if matches!(byte, b'\n' | b'\r' | b')' | b']' | b'}' | b'>') {
            break;
        } else if matches!(byte, b'"' | b'\'') {
            quoted = Some(byte);
        }
        end += 1;
    }
    (end > value_start
        && trim_ascii_whitespace(bytes.get(value_start..end).unwrap_or(&[])) != REDACTED.as_bytes())
    .then_some(HeaderRewrite {
        secret_start: value_start,
        secret_end: end,
    })
}

fn plan_scheme_then_token(bytes: &[u8], start: usize) -> Option<HeaderRewrite> {
    let value = bytes.get(start..).unwrap_or(&[]);
    let glued = value.iter().take_while(|b| b.is_ascii_alphabetic()).count();
    if value.starts_with(REDACTED.as_bytes())
        || (glued > 0
            && value
                .get(glued..)
                .is_some_and(|r| r.starts_with(REDACTED.as_bytes())))
    {
        return None;
    }
    let token = start + header_scheme_token_offset(value);
    if token >= bytes.len() || bytes[token..].starts_with(REDACTED.as_bytes()) {
        return None;
    }
    let end = scan_credential_token_span(bytes, token);
    (end > token
        && trim_ascii_whitespace(bytes.get(token..end).unwrap_or(&[])) != REDACTED.as_bytes())
    .then_some(HeaderRewrite {
        secret_start: token,
        secret_end: end,
    })
}

fn header_scheme_token_offset(value: &[u8]) -> usize {
    if let Some(p) = leading_scheme_payload_offset(value) {
        return p;
    }
    let w = value.iter().take_while(|b| b.is_ascii_alphabetic()).count();
    if w > 0
        && (matches!(value.get(w), Some(&b'"' | &b'\''))
            || (value.get(w) == Some(&b'\\') && matches!(value.get(w + 1), Some(&b'"' | &b'\''))))
    {
        w
    } else {
        0
    }
}

fn scan_credential_token_span(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b'|' | b')' | b']' | b'}' | b'>' => {
                return i;
            }
            b'"' | b'\'' | b'\\' => {
                if bytes[i] == b'\\' && !matches!(bytes.get(i + 1), Some(&b'"' | &b'\'')) {
                    i += 1;
                    continue;
                }
                match quoted_segment_end(bytes, i) {
                    Some(end) if end > i => i = end,
                    _ => return i,
                }
            }
            _ => i += 1,
        }
    }
    i
}

fn quoted_segment_end(bytes: &[u8], start: usize) -> Option<usize> {
    let (quote, mut i, escaped_open) = match (bytes.get(start), bytes.get(start + 1)) {
        (Some(&q @ (b'"' | b'\'')), _) => (q, start + 1, false),
        (Some(&b'\\'), Some(&q @ (b'"' | b'\''))) => (q, start + 2, true),
        _ => return None,
    };
    while i < bytes.len() {
        match bytes[i] {
            b'\r' | b'\n' => return Some(i),
            b'\\' if escaped_open && bytes.get(i + 1) == Some(&quote) => return Some(i + 2),
            b'\\' => i += escape_step(bytes, i),
            b if b == quote => return Some(i + 1),
            _ => i += 1,
        }
    }
    Some(bytes.len())
}

fn is_url_token_end(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | b'\'' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'<' | b'>' | b'`'
        )
}

fn scrub_url_query_fragment(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'?' | b'#') {
            let mut token_start = i;
            while token_start > 0
                && !is_url_token_end(bytes[token_start - 1])
                && bytes[token_start - 1] != b','
            {
                token_start -= 1;
            }
            if bytes[token_start..i].contains(&b'/') {
                let mut end = i + 1;
                while end < bytes.len() && !is_url_token_end(bytes[end]) {
                    end += 1;
                }
                i = end;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const DYN_PLACEHOLDER: &str = ":dyn:";

/// Replace dynamic, per-request or per-deployment tokens in `text` with one
#[must_use]
pub fn normalize_dynamic(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if let Some(end) = match_iso_datetime(bytes, i) {
            out.push_str(DYN_PLACEHOLDER);
            i = end;
            continue;
        }
        if let Some(end) = match_uuid(bytes, i) {
            out.push_str(DYN_PLACEHOLDER);
            i = end;
            continue;
        }
        if is_hex_byte(bytes[i]) {
            let mut end = i + 1;
            while end < bytes.len() && is_hex_byte(bytes[end]) {
                end += 1;
            }
            let run = &bytes[i..end];
            let len = run.len();
            let all_digits = run.iter().all(u8::is_ascii_digit);
            let contains_digit = run.iter().any(u8::is_ascii_digit);
            let fold = all_digits || (len >= 8 && contains_digit);
            if fold {
                out.push_str(DYN_PLACEHOLDER);
            } else {
                out.push_str(&text[i..end]);
            }
            i = end;
            continue;
        }
        let ch = text[i..]
            .chars()
            .next()
            .expect("byte index is a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn hex_n(bytes: &[u8], i: usize, n: usize) -> Option<usize> {
    let end = i.checked_add(n)?;
    bytes
        .get(i..end)
        .filter(|slice| slice.iter().all(|b| is_hex_byte(*b)))?;
    Some(end)
}

fn two_digits(bytes: &[u8], i: usize) -> Option<usize> {
    let end = i + 2;
    bytes
        .get(i..end)
        .filter(|slice| slice.iter().all(u8::is_ascii_digit))?;
    Some(end)
}

fn match_iso_datetime(bytes: &[u8], i: usize) -> Option<usize> {
    let year_end = hex_n(bytes, i, 4)?;
    if bytes.get(year_end) != Some(&b'-') {
        return None;
    }
    let month_end = two_digits(bytes, year_end + 1)?;
    if bytes.get(month_end) != Some(&b'-') {
        return None;
    }
    let day_start = month_end + 1;
    let date_end = two_digits(bytes, day_start)?;
    let Some(&separator) = bytes.get(date_end) else {
        return Some(date_end);
    };
    if separator != b'T' && separator != b' ' {
        return Some(date_end);
    }
    let time_start = date_end + 1;
    let Some(hour_end) = two_digits(bytes, time_start) else {
        return Some(date_end);
    };
    if bytes.get(hour_end) != Some(&b':') {
        return Some(date_end);
    }
    let minute_start = hour_end + 1;
    let Some(minute_end) = two_digits(bytes, minute_start) else {
        return Some(date_end);
    };
    if bytes.get(minute_end) != Some(&b':') {
        return Some(date_end);
    }
    let second_start = minute_end + 1;
    let mut j = two_digits(bytes, second_start).unwrap_or(date_end);
    if j == date_end {
        return Some(date_end);
    }
    if j < bytes.len() && bytes[j] == b'.' {
        let fraction_start = j + 1;
        let mut fraction_end = fraction_start;
        while fraction_end < bytes.len() && bytes[fraction_end].is_ascii_digit() {
            fraction_end += 1;
        }
        if fraction_end > fraction_start {
            j = fraction_end;
        }
    }
    if j < bytes.len() && bytes[j] == b'Z' {
        j += 1;
    } else if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
        let Some(offset_hour_end) = two_digits(bytes, j + 1) else {
            return Some(j);
        };
        let offset_minute_start = if bytes.get(offset_hour_end) == Some(&b':') {
            offset_hour_end + 1
        } else {
            offset_hour_end
        };
        j = two_digits(bytes, offset_minute_start).unwrap_or(j);
    }
    Some(j)
}

fn match_uuid(bytes: &[u8], i: usize) -> Option<usize> {
    let mut p = i;
    for (idx, len) in [8, 4, 4, 4, 12].into_iter().enumerate() {
        if idx > 0 {
            if bytes.get(p) != Some(&b'-') {
                return None;
            }
            p += 1;
        }
        p = hex_n(bytes, p, len)?;
    }
    (!bytes
        .get(p)
        .is_some_and(|b| b.is_ascii_hexdigit() || *b == b'-'))
    .then_some(p)
}

fn is_hex_byte(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

/// FNV-1a 64-bit hash of `text`. The basis and prime are the standard
#[must_use]
pub fn fnv1a64(text: &str) -> u64 {
    fnv1a64_from(FNV1A64_BASIS, text.as_bytes())
}

/// FNV-1a 64-bit offset basis.
pub(crate) const FNV1A64_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// Fold `bytes` into the FNV-1a 64-bit state `hash`.
pub(crate) fn fnv1a64_from(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Stable fingerprint for one error shape: the raw status plus the
#[must_use]
pub fn fingerprint(route: &str, status: u16, summary_redacted: &str) -> String {
    let normalized = format!(
        "{}\n{status}\n{}",
        normalize_dynamic(route),
        normalize_dynamic(summary_redacted)
    );
    format!("{:016x}", fnv1a64(&normalized))
}

/// Build a fully wired record: sanitize the route, redact and bound the
#[must_use]
pub fn build_record(
    service: Service,
    route_raw: &str,
    status: u16,
    summary_raw: &str,
    at_ms: i64,
    build_sha: Option<String>,
) -> ServerErrorRecord {
    let route = sanitize_route(route_raw);
    let summary = redact_summary(summary_raw);
    let fingerprint = fingerprint(&route, status, &summary);
    ServerErrorRecord {
        service,
        route,
        status,
        fingerprint,
        summary,
        at_ms,
        build_sha,
    }
}

/// Parse one JSON spool line into a record. Blank lines and lines that are
pub fn parse_record_line(line: &str) -> Option<ServerErrorRecord> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// Read every parseable record from a spool file. A missing file is an
pub fn read_records(path: &Path) -> std::io::Result<Vec<ServerErrorRecord>> {
    let text = fs::read_to_string(path)?;
    Ok(text.lines().filter_map(parse_record_line).collect())
}

/// A bounded, rotating JSONL append-only spool of [`ServerErrorRecord`]s.
#[derive(Debug, Clone)]
pub struct Spool {
    path: PathBuf,
    max_bytes: u64,
}

impl Spool {
    /// Open (lazily) the spool at `path` with the default
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            max_bytes: SPOOL_MAX_BYTES,
        }
    }

    /// Construct a spool with an explicit rotation threshold (used by
    pub fn with_max_bytes(path: impl Into<PathBuf>, max_bytes: u64) -> Self {
        Self {
            path: path.into(),
            max_bytes: max_bytes.max(1),
        }
    }

    /// The spool file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append `record` as one JSON line under the cross-process lock.
    pub fn append(&self, record: &ServerErrorRecord) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(record)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        line.push(b'\n');
        self.append_line_bytes(&line)
    }

    /// Append an already-serialized JSON line (including its trailing
    pub fn append_line_bytes(&self, line: &[u8]) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let lock = acquire_spool_lock(&lock_path(&self.path))?;
        self.rotate_if_full()?;
        let mut file = open_active_spool(&self.path)?;
        file.write_all(line)?;
        drop(file);
        drop(lock);
        Ok(())
    }

    /// Read every parseable record currently in this spool.
    pub fn read_records(&self) -> std::io::Result<Vec<ServerErrorRecord>> {
        read_records(&self.path)
    }

    fn rotate_if_full(&self) -> std::io::Result<()> {
        let Ok(metadata) = fs::symlink_metadata(&self.path) else {
            return Ok(());
        };
        if !metadata.is_file() || metadata.len() < self.max_bytes {
            return Ok(());
        }
        fs::rename(&self.path, backup_path(&self.path))?;
        Ok(())
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| OsString::from(DEFAULT_FILE_NAME), OsString::from);
    name.push(suffix);
    path.with_file_name(name)
}

/// The rotation backup path for `path`: `path` with `.1` appended.
#[must_use]
pub fn backup_path(path: &Path) -> PathBuf {
    with_suffix(path, ".1")
}

/// The advisory lock path for `path`: `path` with `.lock` appended.
#[must_use]
pub fn lock_path(path: &Path) -> PathBuf {
    with_suffix(path, ".lock")
}

fn open_lock_file(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn acquire_spool_lock(path: &Path) -> std::io::Result<fs::File> {
    let lock = open_lock_file(path)?;
    flock(&lock, FlockOperation::LockExclusive)?;
    Ok(lock)
}

fn map_open_error(error: std::io::Error) -> std::io::Error {
    if error.raw_os_error() == Some(libc::ELOOP) {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "server-error spool path is a symlink",
        )
    } else {
        error
    }
}

fn open_active_spool(path: &Path) -> std::io::Result<fs::File> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "server-error spool path exists but is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(map_open_error)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "server-error spool path is not a regular file after open",
        ));
    }
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    Ok(file)
}

enum WriterMsg {
    /// One serialized JSON line (with trailing newline) to append.
    Line(Vec<u8>),
    /// Barrier: reply once every preceding line has been appended.
    Flush(mpsc::SyncSender<()>),
}

/// Handle to the process-wide background spool flusher.
pub struct SpoolWriter {
    tx: SyncSender<WriterMsg>,
    dropped: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
}

impl SpoolWriter {
    fn start(spool: Spool) -> Arc<Self> {
        let (tx, rx) = mpsc::sync_channel::<WriterMsg>(SINK_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let write_errors = Arc::new(AtomicU64::new(0));
        let _ = thread::Builder::new()
            .name("spawn-server-error-spool".to_owned())
            .spawn({
                let write_errors = Arc::clone(&write_errors);
                move || writer_loop(&spool, &rx, &write_errors)
            });
        Arc::new(Self {
            tx,
            dropped,
            write_errors,
        })
    }

    fn try_write_record(&self, record: &ServerErrorRecord) {
        let Ok(mut line) = serde_json::to_vec(record) else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        line.push(b'\n');
        match self.tx.try_send(WriterMsg::Line(line)) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Number of records discarded because the bounded queue was full (or
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Number of line appends that failed on the writer thread.
    #[must_use]
    pub fn write_error_count(&self) -> u64 {
        self.write_errors.load(Ordering::Relaxed)
    }

    fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
        if self.tx.send(WriterMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

fn writer_loop(spool: &Spool, rx: &mpsc::Receiver<WriterMsg>, write_errors: &AtomicU64) {
    while let Ok(message) = rx.recv() {
        match message {
            WriterMsg::Line(line) => {
                if spool.append_line_bytes(&line).is_err() {
                    write_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
            WriterMsg::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
}

static SINK: OnceLock<Mutex<Option<Arc<SpoolWriter>>>> = OnceLock::new();

fn lock_sink() -> std::sync::MutexGuard<'static, Option<Arc<SpoolWriter>>> {
    SINK.get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Install `spool` as the process-wide capture sink, starting its background flusher.
pub fn install(spool: Spool) {
    *lock_sink() = Some(SpoolWriter::start(spool));
}

/// Remove the process-wide sink. Subsequent captures are no-ops until reinstalled.
pub fn uninstall() {
    *lock_sink() = None;
}

/// Wait for the background flusher to append every record captured before this call.
pub fn flush_sink() {
    let writer = lock_sink().as_ref().map(Arc::clone);
    if let Some(writer) = writer {
        writer.flush();
    }
}

/// Number of records dropped by the installed sink's bounded queue.
#[must_use]
pub fn sink_dropped_count() -> u64 {
    lock_sink().as_ref().map_or(0, |w| w.dropped_count())
}

/// Resolve the spool path from the environment.
#[must_use]
#[allow(clippy::disallowed_methods)]
pub fn resolve_spool_path() -> Option<PathBuf> {
    if let Ok(value) = std::env::var(ENV_LOG_PATH)
        && !value.trim().is_empty()
    {
        return Some(PathBuf::from(value.trim()));
    }
    std::env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".local/share/spawn-rsi")
            .join(DEFAULT_FILE_NAME)
    })
}

thread_local! {
    static CURRENT_ROUTE: RefCell<Option<String>> = const { RefCell::new(None) };

    static LAST_PANIC: RefCell<Option<PanicNote>> = const { RefCell::new(None) };

    static IN_CAPTURED_REQUEST: Cell<bool> = const { Cell::new(false) };
}

/// Set the route attributed to panics on the current thread. Pass `None`
pub fn set_current_route(route: Option<&str>) {
    CURRENT_ROUTE.with(|cell| {
        *cell.borrow_mut() = route.map(str::to_owned);
    });
}

/// The route currently attributed on this thread, if any.
#[must_use]
pub fn current_route() -> Option<String> {
    CURRENT_ROUTE.with(|cell| cell.borrow().clone())
}

/// RAII guard for one request-handling boundary on the current thread.
pub struct RequestScope {
    /// Private field prevents construction outside [`enter_request_scope`].
    _private: (),
}

/// Enter a request boundary scope attributing `route` (raw request target;
#[must_use]
pub fn enter_request_scope(route: &str) -> RequestScope {
    IN_CAPTURED_REQUEST.with(|flag| flag.set(true));
    CURRENT_ROUTE.with(|cell| {
        *cell.borrow_mut() = Some(route.to_owned());
    });
    RequestScope { _private: () }
}

impl Drop for RequestScope {
    fn drop(&mut self) {
        IN_CAPTURED_REQUEST.with(|flag| flag.set(false));
        CURRENT_ROUTE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

/// Whether the current thread is inside a request boundary scope.
#[must_use]
pub fn in_captured_request() -> bool {
    IN_CAPTURED_REQUEST.with(Cell::get)
}

static PANIC_HOOK_INSTALLED: Once = Once::new();

/// Install the process-wide panic hook that records each panic's message
pub fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info: &PanicHookInfo<'_>| {
            let note = PanicNote {
                message: panic_message(info.payload()),
                location: info.location().map(|location| {
                    format!(
                        "{}:{}:{}",
                        location.file(),
                        location.line(),
                        location.column()
                    )
                }),
            };
            LAST_PANIC.with(|cell| {
                *cell.borrow_mut() = Some(note);
            });
            let captured = IN_CAPTURED_REQUEST.with(Cell::get);
            if !captured {
                previous(info);
            }
        }));
    });
}

/// Take and clear the panic note stored for the current thread by
pub fn take_last_panic() -> Option<PanicNote> {
    LAST_PANIC.with(|cell| cell.borrow_mut().take())
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        return (*message).to_owned();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "<non-string panic payload>".to_owned()
}

/// Install the default sink (from [`resolve_spool_path`], if a path
pub fn install_default() {
    install_panic_hook();
    if let Some(path) = resolve_spool_path() {
        install(Spool::new(path));
    }
}

/// Capture a handled HTTP error response. Values below `500` are ignored.
pub fn capture_http(service: Service, route: &str, status: u16, summary: &str) {
    if status < 500 {
        return;
    }
    let record = build_record(service, route, status, summary, now_ms(), build_sha());
    append_to_sink(&record);
}

/// Capture a panic caught at a request boundary.
pub fn capture_panic(
    service: Service,
    route: &str,
    payload: &(dyn std::any::Any + Send),
) -> String {
    let note = take_last_panic().or_else(|| {
        Some(PanicNote {
            message: panic_message(payload),
            location: None,
        })
    });
    let summary = match note {
        Some(note) => match note.location {
            Some(location) => format!("panic: {} at {location}", note.message),
            None => format!("panic: {}", note.message),
        },
        None => "panic".to_owned(),
    };
    let record = build_record(service, route, 500, &summary, now_ms(), build_sha());
    let redacted = record.summary.clone();
    append_to_sink(&record);
    redacted
}

fn append_to_sink(record: &ServerErrorRecord) {
    let writer = lock_sink().as_ref().map(Arc::clone);
    if let Some(writer) = writer {
        writer.try_write_record(record);
    }
}
