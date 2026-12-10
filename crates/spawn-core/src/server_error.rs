//! Redacted server-error capture and the bounded JSONL spool shared by the
//! two long-running HTTP services, `spawn serve` and `spawn-node-gateway`.
//!
//! Every HTTP response with status `>= 500` and every panic caught at a
//! request boundary is turned into a [`ServerErrorRecord`] and appended, as
//! one JSON line, to the spool named by [`ENV_LOG_PATH`]
//! (`SPAWN_SERVER_ERRORS_LOG`). When that variable is unset the spool lives
//! at `$HOME/.local/share/spawn-rsi/server-errors.jsonl` (see
//! [`resolve_spool_path`]).
//!
//! Three rules make the spool safe to ship and safe to tail:
//!
//! - **Byte-bounded before redaction.** The raw summary/route are truncated
//!   at a UTF-8 char boundary to a small byte cap *before* any scrubbing, so
//!   the redactor never sees an unbounded panic payload and a credential can
//!   never be split across the later character bound.
//! - **Redaction before serialization.** The bounded text first passes a
//!   small pre-scrub for the shapes the shared redactor misses in glued
//!   text (`Authorization:Scheme<cred>` with no space after the colon, a
//!   whole `Cookie: a=1; b=2` value, URL query/fragment tails), then through
//!   [`crate::redact::redact`] (DSN passwords, bearer tokens, credential
//!   headers, key material, …). Zero secret bytes reach the file or the
//!   fingerprint input.
//! - **A stable fingerprint.** [`fingerprint`] hashes the status together
//!   with a normalized route and summary in which numeric ids, UUIDs, ISO
//!   timestamps and long hex-with-digits runs become one canonical
//!   placeholder. Errors that differ only by a generated id or timestamp
//!   fold to the same shape; the alerts layer additionally keys episodes by
//!   `server_error:<service>:<fingerprint>:<first_at_ms>` so a recurring
//!   episode after a quiet clear re-fires as a distinct alert.
//!
//! Writes are best effort and never block the serving path:
//! [`capture_http`] builds the redacted record and hands the serialized line
//! to a bounded `sync_channel(256)`; a dedicated flusher thread appends it
//! under an advisory `flock` on the sibling `<spool>.lock`, coordinating
//! rotate+append across the serve and gateway processes. The capture path
//! `try_send`s and counts drops when the queue is full. [`flush_sink`] is a
//! deterministic barrier for tests. The spool rotates once it reaches
//! [`SPOOL_MAX_BYTES`] into `<file>.1`; active and lock files are opened
//! with `O_NOFOLLOW`/`O_NONBLOCK` and `0o600`, rejecting symlinks and
//! FIFOs.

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
use std::time::{SystemTime, UNIX_EPOCH};

use libc;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

use crate::redact::{REDACTED, redact};

/// Environment variable naming the JSONL server-error spool.
///
/// When set to a non-empty path, captures append there. When unset (or
/// blank), [`resolve_spool_path`] falls back to the per-user state directory.
pub const ENV_LOG_PATH: &str = "SPAWN_SERVER_ERRORS_LOG";

/// Environment variable carrying the build SHA. At compile time the leaf
/// binaries (`spawn-cli` and `spawn-node-gateway`) read `option_env!` from the
/// build environment and register it once at startup via
/// [`register_compiled_build_sha`] (keeping `spawn-core` and sibling libraries
/// cache-valid across commits); when set in the running process it is used as
/// a runtime override of the compiled-in value by [`build_sha`].
pub const ENV_BUILD_SHA: &str = "SPAWN_BUILD_SHA";

/// Environment variable carrying the release build version (for example
/// `0.1.1458`). Read only at compile time via `option_env!` in the leaf
/// binaries and registered once at startup via
/// [`register_compiled_build_version`].
pub const ENV_BUILD_VERSION: &str = "SPAWN_BUILD_VERSION";

/// File name of the spool inside the default per-user state directory.
pub const DEFAULT_FILE_NAME: &str = "server-errors.jsonl";

/// A spool file rotates to `<file>.1` once its length reaches this many
/// bytes (1 MiB). The active file plus one generation stay bounded near
/// twice this size plus the in-flight line.
pub const SPOOL_MAX_BYTES: u64 = 1024 * 1024;

/// Maximum number of characters kept in a redacted error summary.
pub const MAX_SUMMARY_CHARS: usize = 500;

/// Maximum number of characters kept in a sanitized route.
pub const MAX_ROUTE_CHARS: usize = 512;

/// Maximum number of characters kept in a build SHA.
pub const MAX_BUILD_SHA_CHARS: usize = 64;

/// Generous safety ceiling on raw summary bytes entering the redaction
/// pipeline. It only guards CPU/memory on pathological input; it is far
/// larger than any real error summary and must never pre-chop a credential
/// shape (a long DSN can place its `@` well past the storage cut). The
/// truncation lands on a UTF-8 char boundary.
pub const MAX_RAW_SUMMARY_SAFETY_BYTES: usize = 64 * 1024;

/// Maximum bytes of the *redacted* summary retained in the spool and alert
/// evidence. Applied only after redaction, so a long DSN/credential is fully
/// masked before the cut can leave a raw prefix behind. Lands on a UTF-8
/// char boundary.
pub const MAX_REDACTED_SUMMARY_BYTES: usize = 1024;

/// Maximum raw route bytes admitted to the scrub/redact pipeline.
pub const MAX_RAW_ROUTE_BYTES: usize = 2048;

/// Capacity of the bounded capture-to-flusher channel. Captures use
/// `try_send`, so a stalled disk can never stall an HTTP response.
pub const SINK_QUEUE_CAPACITY: usize = 256;

/// The service that produced a [`ServerErrorRecord`].
///
/// The serialized form is the stable slug used in spool JSON and in alert
/// episode keys (`server_error:<service>:<fingerprint>:<first_at_ms>`); do
/// not rename the `serde` values without a migration.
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
///
/// Field order is the on-disk JSON contract (the alerts tail and any
/// external reader rely on the shape, not the order, but the order is kept
/// stable for diffs and greps).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerErrorRecord {
    /// The service that saw the error (`serve` or `node-gateway`).
    pub service: Service,
    /// The request path with query/fragment stripped and secrets redacted.
    pub route: String,
    /// The HTTP status (`>= 500` for response captures; always `500` for
    /// caught panics).
    pub status: u16,
    /// Stable 16-hex FNV-1a-64 fingerprint of the normalized
    /// route/status/summary.
    pub fingerprint: String,
    /// The redacted, length-bounded error summary. Never contains a raw
    /// credential shape.
    pub summary: String,
    /// Capture time, Unix milliseconds.
    pub at_ms: i64,
    /// The build SHA the capturing binary was compiled with
    /// (`SPAWN_BUILD_SHA`), when the build supplied one.
    pub build_sha: Option<String>,
}

/// What the panic hook captured on a panicking thread, consumed by the
/// `catch_unwind` boundary that records the panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicNote {
    /// The panic payload's display message (redaction happens at record
    /// time, inside [`build_record`]).
    pub message: String,
    /// `file:line:col` of the panic site, when the hook could name it.
    pub location: Option<String>,
}

/// Current wall clock as Unix milliseconds, saturating at `i64::MAX` on a
/// clock before the epoch or an unrepresentable instant.
#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Resolve the build SHA from the optional runtime environment value and
/// the compile-time value read via `option_env!`. The precedence and
/// trimming/bounding are pure so they are unit-testable without mutating
/// the process environment (`std::env::set_var` is `unsafe` in edition
/// 2024, and `spawn-core` forbids `unsafe_code`).
fn resolve_build_sha(runtime_env: Option<&str>, compiled: Option<&str>) -> Option<String> {
    if let Some(raw) = runtime_env {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(truncate_chars(trimmed, MAX_BUILD_SHA_CHARS));
        }
    }
    compiled
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(|sha| truncate_chars(sha, MAX_BUILD_SHA_CHARS))
}

static COMPILED_BUILD_SHA: OnceLock<&'static str> = OnceLock::new();

fn register_compiled_build_sha_in(cell: &OnceLock<&'static str>, sha: Option<&'static str>) {
    if let Some(value) = sha {
        let _ = cell.set(value);
    }
}

/// Register the leaf binary's compile-time `SPAWN_BUILD_SHA` value once at
/// process startup.
///
/// Keeping `option_env!("SPAWN_BUILD_SHA")` in the leaf binaries (`spawn-cli`
/// and `spawn-node-gateway`) rather than inside `spawn-core` prevents a new
/// release commit's build stamp from invalidating all workspace library crates
/// on warm release builds. Only the first `Some` registration takes effect;
/// [`compiled_build_sha`] returns the raw registered string, while
/// [`build_sha`] trims/bounds it and lets a non-blank runtime
/// `SPAWN_BUILD_SHA` environment variable override it.
pub fn register_compiled_build_sha(sha: Option<&'static str>) {
    register_compiled_build_sha_in(&COMPILED_BUILD_SHA, sha);
}

/// The raw compile-time `SPAWN_BUILD_SHA` registered at startup by the leaf
/// binary, without runtime environment override or trimming.
#[must_use]
pub fn compiled_build_sha() -> Option<&'static str> {
    COMPILED_BUILD_SHA.get().copied()
}

static COMPILED_BUILD_VERSION: OnceLock<&'static str> = OnceLock::new();

fn register_compiled_build_version_in(
    cell: &OnceLock<&'static str>,
    version: Option<&'static str>,
) {
    if let Some(value) = version {
        let _ = cell.set(value);
    }
}

fn compiled_build_version_in(cell: &OnceLock<&'static str>) -> Option<&'static str> {
    cell.get().copied()
}

fn compiled_build_version_or_in<'a>(cell: &OnceLock<&'static str>, fallback: &'a str) -> &'a str {
    compiled_build_version_in(cell)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(fallback)
}

/// Register the leaf binary's compile-time `SPAWN_BUILD_VERSION` once at
/// process startup; only the first `Some` registration takes effect.
pub fn register_compiled_build_version(version: Option<&'static str>) {
    register_compiled_build_version_in(&COMPILED_BUILD_VERSION, version);
}

/// The raw compile-time `SPAWN_BUILD_VERSION` registered at startup.
#[must_use]
pub fn compiled_build_version() -> Option<&'static str> {
    compiled_build_version_in(&COMPILED_BUILD_VERSION)
}

/// The trimmed registered build version, or `fallback` when none was stamped.
#[must_use]
pub fn compiled_build_version_or(fallback: &str) -> &str {
    compiled_build_version_or_in(&COMPILED_BUILD_VERSION, fallback)
}

/// The build SHA attributed to captured errors.
///
/// Precedence: a non-blank runtime `SPAWN_BUILD_SHA` environment variable
/// (an operator override), then the compile-time value registered at startup
/// via [`register_compiled_build_sha`] (stamped by the deploy/release path via
/// `option_env!("SPAWN_BUILD_SHA")` in the leaf binaries), then `None` when
/// the variable was not set at compile time (for example an ordinary developer
/// `cargo build`).
///
/// The former `crates/spawn-core/build.rs` additionally fell back to
/// `git rev-parse --short=12 HEAD` for developer and CI builds. That script
/// was removed to restore the gate's absolute `NoBuildTimeCode` invariant:
/// any workspace member with a build-script target rejects every candidate
/// built on main. The git fallback is the accepted loss — production deploys
/// always supply `SPAWN_BUILD_SHA`, and a runtime value still overrides the
/// compiled one. The result is trimmed and character-bounded.
#[must_use]
// The build SHA is a build-stamp boundary read, not a runtime configuration
// knob; the workspace disallowed-methods policy routes ordinary config reads
// through spawn-cli's config boundary, which spawn-core cannot depend on.
#[allow(clippy::disallowed_methods)]
pub fn build_sha() -> Option<String> {
    let runtime_env = std::env::var(ENV_BUILD_SHA).ok();
    resolve_build_sha(runtime_env.as_deref(), compiled_build_sha())
}

/// Keep at most `max` Unicode characters of `text`.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

/// Return the prefix of `text` that is at most `max_bytes` long and ends on
/// a UTF-8 char boundary. The cut never splits a multibyte character.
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
/// and fragment, require an absolute path (anything else becomes `/`),
/// byte-bound the raw path at a char boundary, run the shared redactor as
/// defense in depth, and bound the character length.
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
///
/// Pipeline (R3 P1#1: redaction runs BEFORE the small storage cut):
/// 1. safety-bound pathological raw input at
///    [`MAX_RAW_SUMMARY_SAFETY_BYTES`] on a char boundary — this only guards
///    CPU/memory and is far larger than any real summary;
/// 2. [`scrub_truncated_authority_tail`] fail-closed masking when that safety
///    cut lands inside an unresolved `scheme://user:PASSWORD…` authority
///    before its `@` (R4 P1#4);
/// 3. [`scrub_inline_secrets`] for the glued header/cookie/query/DSN shapes
///    the broad redactor misses (including all-digit DSN passwords that the
///    shared redactor's port heuristic misclassifies);
/// 4. [`crate::redact::redact`] for the full credential vocabulary;
/// 5. cut the REDACTED text at [`MAX_REDACTED_SUMMARY_BYTES`] on a char
///    boundary, then at [`MAX_SUMMARY_CHARS`] characters.
///
/// Because the 1 KiB cut happens after redaction, a long DSN/credential
/// whose `@` lies beyond 1 KiB is fully masked before any truncation can
/// leave a raw prefix in the spool or the caught-panic journald line.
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

/// Fail-closed mask for an authority tail severed by the 64 KiB safety cut.
///
/// Only acts when the raw input actually exceeded
/// [`MAX_RAW_SUMMARY_SAFETY_BYTES`]. If the truncated text's last `://` is
/// followed by an unresolved authority — no `/` or ASCII whitespace up to
/// EOF — and that tail contains a `:`, the cut most likely split an opening
/// `scheme://user:PASSWORD…` credential before its `@`; the userinfo
/// scanners all require `@` and would otherwise leave the password prefix
/// in the output. The span after the colon to EOF is replaced with
/// [`REDACTED`]. Inputs at or below the cap bypass this entirely, so an
/// ordinary short `http://host:5432` summary is never mangled. Linear in
/// the text length and ASCII-only byte inspection (the `://`/`:` markers
/// are ASCII and the cut is on a char boundary).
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

/// Pre-redaction scrub for credential shapes that appear glued inside
/// bounded server-error text and that the shared redactor's header parser
/// does not reach: `scheme://user:PASSWORD@host` DSN userinfo (including
/// all-digit passwords), glued `Name:Scheme<cred>` headers, whole
/// `Cookie:` values with several semicolon-separated pairs, and URL
/// query/fragment tails. The shared [`redact`] runs afterwards as the broad
/// net.
fn scrub_inline_secrets(text: &str) -> String {
    let text = scrub_dsn_userinfo(text);
    let text = scrub_credential_headers(&text);
    scrub_url_query_fragment(&text)
}

/// Mask the password in strict `scheme://user:PASSWORD@host` DSN/userinfo
/// shapes.
///
/// This focused pre-scrubber exists because [`crate::redact::userinfo`]
/// classifies an all-digit password followed by `/` or end-of-authority as
/// a `host:port` pair (`postgres://app:12345678@db.example/app` ⇒ the
/// `12345678` slice is treated as a port and survives). Here the authority
/// head is bounded at the first `/`, `?`, `#`, whitespace or quote
/// delimiter — so a `:` before the separating `@` with no `/` between
/// `://` and it is unambiguously a userinfo password, digits included. The
/// user name and the host are preserved; only the password span becomes
/// [`REDACTED`]. Scanning is linear in the input length and never splits a
/// UTF-8 boundary.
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

/// ASCII token byte used in header names and word boundaries.
fn is_header_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

/// Whether a header name (any case) carries a credential value. This mirrors
/// [`crate::redact::redact`]'s header vocabulary but is applied before it.
fn is_credential_header_name(name: &[u8]) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_slice(),
        b"authorization" | b"proxy-authorization" | b"cookie"
    ) || [&b"-token"[..], b"-key", b"-secret", b"-password"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// Replace the credential value of every credential header in `text` with
/// [`REDACTED`], including the glued-colon form (`Authorization:Basic …`),
/// tab/whitespace indentation before the header name, a JSON object quoting
/// the header name (`{"Authorization": …}`), quoted and backslash-escaped
/// credential spans (`Basic "token"`, `Basic \"token\"`), a scheme directly
/// glued to its opening quote (`Basic"token"`), glued suffixes after
/// empty/closed quotes (`X-Api-Key:""suffix`), ` | `-joined multi-header
/// echoes (each header bounded at the pipe so later headers are still
/// planned), and the full semicolon-separated `Cookie:` value. The header
/// name and an authorization scheme word (`Basic`, `Bearer`, …) are
/// preserved. For JSON string fields the outer JSON quotes are always
/// preserved (the replacement stays inside them), so the document remains
/// valid JSON and sibling fields are never consumed. Backslash escapes never
/// swallow CR/LF or split UTF-8.
///
/// Scanning is byte-oriented over ASCII markers and never splits a UTF-8
/// boundary; the walk is linear in the input length.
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

/// One masked span inside a matched credential header: the verbatim prefix
/// `bytes[name_at..secret_start]` is copied, `bytes[secret_start..secret_end]`
/// is replaced by [`REDACTED`], and the outer byte walk resumes at
/// `secret_end`.
struct HeaderRewrite {
    secret_start: usize,
    secret_end: usize,
}

/// Locate the secret span for a credential header whose name occupies
/// `[name_at, name_end)`. Returns `None` when the name is not followed by a
/// header separator or the value is already fully redacted.
///
/// A header name immediately preceded by a quote is a JSON object key
/// (`{"Authorization": …}`); when the separator is `:` and the value opens
/// with a string quote the field is handled by [`plan_json_string_field`],
/// which always preserves the outer JSON quotes so the document stays valid
/// and sibling fields such as `,"status":500` are never consumed.
fn plan_header_rewrite(bytes: &[u8], name_at: usize, name_end: usize) -> Option<HeaderRewrite> {
    let key_open = if name_at > 0 {
        bytes.get(name_at - 1).copied()
    } else {
        None
    };
    let json_key = matches!(key_open, Some(b'"' | b'\''));
    let mut p = skip_ascii_hspace(bytes, name_end);
    // A JSON/structured object quotes the header name
    // (`{"Authorization": …}`); consume that closing quote before the colon.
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

/// Mask the inner content of a JSON string field whose opening quote is at
/// `val_open`. The outer quotes are never part of the replacement span: the
/// close is the matching unescaped quote index, or the scan cuts fail-closed
/// at CR/LF/EOF for an unterminated string. A leading authorization scheme
/// (`Basic `, `Bearer `, …) is preserved and only the remainder is masked.
/// An inner payload that is already exactly [`REDACTED`] is a fixed point.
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

/// Scan a quoted string body starting just after its opening quote, returning
/// the index of the matching unescaped closing quote. An unterminated string
/// returns the CR/LF index (fail-closed line cutoff) or `bytes.len()`.
///
/// A backslash skips the following byte only when that byte exists, is not
/// CR/LF and is an ASCII byte; this prevents an escape from swallowing a line
/// break or splitting a multibyte UTF-8 sequence.
fn scan_quoted_string_close(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' | b'\n' => return i,
            b'\\' => {
                if i + 1 < bytes.len()
                    && bytes[i + 1] != b'\r'
                    && bytes[i + 1] != b'\n'
                    && bytes[i + 1] < 0x80
                {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            q if q == quote => return i,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Trim ASCII horizontal whitespace and line breaks from a byte slice.
fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .map_or(start, |i| i + 1);
    bytes.get(start..end).unwrap_or(&[])
}

/// If `value` begins with an alphabetic scheme word followed by ASCII
/// horizontal whitespace, return the offset of the first payload byte after
/// that whitespace (the scheme word and its separator are preserved).
fn leading_scheme_payload_offset(value: &[u8]) -> Option<usize> {
    let word_len = value
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if word_len == 0 {
        return None;
    }
    let after_word = word_len;
    if matches!(value.get(after_word), Some(&b' ' | &b'\t')) {
        let mut p = after_word + 1;
        while matches!(value.get(p), Some(&b' ' | &b'\t')) {
            p += 1;
        }
        Some(p)
    } else {
        None
    }
}

/// Skip ASCII horizontal whitespace (spaces and tabs).
fn skip_ascii_hspace(bytes: &[u8], mut p: usize) -> usize {
    while matches!(bytes.get(p), Some(&b' ' | &b'\t')) {
        p += 1;
    }
    p
}

/// Mask the whole `Cookie:` value with quote-aware scanning: quoted pair
/// values and backslash escapes inside them do not terminate the scan, while
/// CR/LF and a wrapping closing delimiter do. Semicolons are ordinary pair
/// separators and stay inside the masked span, preserving the historical
/// whole-cookie masking contract. A span that is already exactly
/// [`REDACTED`] is left untouched (fixed point); a span that merely *contains*
/// the placeholder (for example `note="[redacted]"; session=…`) is still
/// masked in full so a trailing credential cannot survive.
fn plan_cookie_rewrite(bytes: &[u8], value_start: usize) -> Option<HeaderRewrite> {
    // A re-scan of an already masked cookie is a fixed point. The prefix
    // check matters because the value scan treats the placeholder's own
    // closing `]` as a wrapping delimiter.
    if bytes
        .get(value_start..)
        .is_some_and(|rest| rest.starts_with(REDACTED.as_bytes()))
    {
        return None;
    }
    let mut end = value_start;
    let mut quoted: Option<u8> = None;
    while end < bytes.len() {
        let byte = bytes[end];
        if let Some(quote) = quoted {
            if byte == b'\\' {
                // Never let an escape swallow CR/LF or split a multibyte UTF-8
                // lead byte; only a safe ASCII escaped byte is skipped as a
                // pair, otherwise the backslash is ordinary content.
                if end + 1 < bytes.len()
                    && bytes[end + 1] != b'\r'
                    && bytes[end + 1] != b'\n'
                    && bytes[end + 1] < 0x80
                {
                    end += 2;
                } else {
                    end += 1;
                }
                continue;
            }
            if byte == quote {
                quoted = None;
            } else if byte == b'\n' || byte == b'\r' {
                break;
            }
        } else if byte == b'\n' || byte == b'\r' {
            break;
        } else if matches!(byte, b'"' | b'\'') {
            quoted = Some(byte);
        } else if matches!(byte, b')' | b']' | b'}' | b'>') {
            break;
        }
        end += 1;
    }
    if end <= value_start {
        return None;
    }
    // Exact whole-span fixed-point check — deliberately NOT a substring
    // `contains(REDACTED)` test, which would skip masking a cookie value
    // that embeds the placeholder in one pair and carries a live secret in
    // a later pair.
    if trim_ascii_whitespace(bytes.get(value_start..end).unwrap_or(&[])) == REDACTED.as_bytes() {
        return None;
    }
    Some(HeaderRewrite {
        secret_start: value_start,
        secret_end: end,
    })
}

/// Locate the credential token span for a non-JSON credential header
/// (`Authorization`, `Proxy-Authorization`, `X-Api-Key`, …). The optional
/// scheme word is preserved (including a scheme directly glued to the
/// opening quote, `Basic"token"`); the unified scanner
/// [`scan_credential_token_span`] bounds the secret at true top-level
/// delimiters while consuming quoted segments and their glued suffixes.
/// JSON string fields are routed by [`plan_header_rewrite`] to
/// [`plan_json_string_field`], which preserves their outer quotes.
fn plan_scheme_then_token(bytes: &[u8], start: usize) -> Option<HeaderRewrite> {
    let value = bytes.get(start..).unwrap_or(&[]);
    // Fixed point for an already-redacted value. The common form has the
    // token itself starting with the placeholder (`Basic [redacted]` once
    // the scheme and its HSPACE are stripped below). The scheme-glue family
    // (`Basic"secret"` masks to `Basic[redacted]`) leaves the scheme word
    // directly adjacent to the placeholder with no separator; without this
    // guard the scheme parser keeps the word as the token and the unquoted
    // scan splits the placeholder at its closing `]`, producing
    // `[redacted]]` on the second pass.
    if value.starts_with(REDACTED.as_bytes()) {
        return None;
    }
    let glued_scheme_len = value
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if glued_scheme_len > 0
        && value
            .get(glued_scheme_len..)
            .is_some_and(|rest| rest.starts_with(REDACTED.as_bytes()))
    {
        return None;
    }
    let token = start + header_scheme_token_offset(value);
    if token >= bytes.len() {
        return None;
    }
    // The token is already the redaction placeholder; a re-scan must not
    // split the placeholder's own closing `]` and re-mask it.
    if bytes[token..].starts_with(REDACTED.as_bytes()) {
        return None;
    }
    let end = scan_credential_token_span(bytes, token);
    if end <= token {
        return None;
    }
    // Exact whole-span fixed-point check — a span that merely *contains*
    // the placeholder (for example `"secret [redacted]"`) is still masked
    // in full so the embedded live marker cannot survive the skip.
    if trim_ascii_whitespace(bytes.get(token..end).unwrap_or(&[])) == REDACTED.as_bytes() {
        return None;
    }
    Some(HeaderRewrite {
        secret_start: token,
        secret_end: end,
    })
}

/// Offset of the credential token after an optional leading authorization
/// scheme in a non-JSON header value.
///
/// A scheme is an ASCII-alphabetic word. It is followed by horizontal
/// whitespace (the common `Basic token` form; that whitespace stays in the
/// preserved prefix) OR directly glued to a quote opening the token
/// (`Basic"token"`, `Basic\"token\"` — Seed QA R5 R-A/C1), in which case
/// the offset points at the quote/backslash so the scheme word itself is
/// preserved and only the token span is replaced. No recognizable scheme
/// returns offset `0` (the whole value is the token).
fn header_scheme_token_offset(value: &[u8]) -> usize {
    let word_len = value
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if word_len == 0 {
        return 0;
    }
    match value.get(word_len) {
        Some(&b' ' | &b'\t') => {
            let mut p = word_len + 1;
            while matches!(value.get(p), Some(&b' ' | &b'\t')) {
                p += 1;
            }
            p
        }
        Some(&b'"' | &b'\'') => word_len,
        Some(&b'\\') if matches!(value.get(word_len + 1), Some(&b'"' | &b'\'')) => word_len,
        _ => 0,
    }
}

/// Scan one unified non-JSON credential token from `start` to its
/// exclusive end.
///
/// A true top-level delimiter — ASCII space/tab, CR/LF, `,`, `;`, `|` or
/// a wrapping `) ] } >` — ends the span immediately. In particular `|`
/// bounds a ` | `-joined multi-header echo (`Authorization: … |
/// X-Api-Key: …`) so the scan can never swallow a later header's name and
/// leave that header's value unplanned (Seed QA R5 R-B). Quotes are not
/// top-level delimiters: a plain `"…"`/`'…'` segment or an escaped
/// `\"…\"`/`\'…\'` segment is consumed by [`quoted_segment_end`], after
/// which the outer loop keeps scanning over immediately glued suffixes and
/// adjacent segments (`""secret`, `"a"opaque`, `"a""b"`). Unquoted bytes
/// are consumed until a delimiter; an embedded quote therefore starts a
/// segment instead of truncating the span early. The scan is byte-oriented
/// and never splits a UTF-8 boundary.
fn scan_credential_token_span(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b'|' | b')' | b']' | b'}' | b'>' => {
                return i;
            }
            b'"' | b'\'' | b'\\' => {
                let lone_backslash =
                    bytes[i] == b'\\' && !matches!(bytes.get(i + 1), Some(&b'"' | &b'\''));
                if lone_backslash {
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

/// Exclusive end of a quoted segment starting at `start`: a plain quote
/// (`"…"`, `'…'`) or a backslash-escaped opening pair (`\"…\"`,
/// `\'…\'`).
///
/// A plain-open segment closes at its matching unescaped quote; an
/// escaped-open segment closes at a matching escaped quote pair OR a
/// matching plain quote. A backslash skips the following byte only when
/// that byte exists, is not CR/LF and is ASCII (`< 0x80`): a backslash
/// immediately before CR/LF leaves the line break to terminate the segment
/// fail-closed, and a backslash before a multibyte UTF-8 lead byte is
/// treated as ordinary content so no sequence is split. An unterminated
/// segment returns the CR/LF cutoff index or `bytes.len()`.
fn quoted_segment_end(bytes: &[u8], start: usize) -> Option<usize> {
    let (quote, mut i, escaped_open) = match bytes.get(start) {
        Some(&b'"' | &b'\'') => (bytes[start], start + 1, false),
        Some(&b'\\') => match bytes.get(start + 1) {
            Some(&b'"' | &b'\'') => (bytes[start + 1], start + 2, true),
            _ => return None,
        },
        _ => return None,
    };
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'\r' || byte == b'\n' {
            return Some(i);
        }
        if byte == b'\\' {
            if escaped_open && bytes.get(i + 1) == Some(&quote) {
                return Some(i + 2);
            }
            if i + 1 < bytes.len()
                && bytes[i + 1] != b'\r'
                && bytes[i + 1] != b'\n'
                && bytes[i + 1] < 0x80
            {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if byte == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    Some(bytes.len())
}

/// Bytes that end a URL/path token when scanning backwards for its start.
fn is_url_token_boundary(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | b'\'' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'<' | b'>' | b'`' | b','
        )
}

/// Bytes that end a URL/path token when scanning forwards over its
/// query/fragment tail.
fn is_url_token_end(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | b'\'' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'<' | b'>' | b'`'
        )
}

/// Remove the `?query` and `#fragment` tails of URL/path-like tokens in
/// `text`. A separator is treated as a URL part only when the token before
/// it contains `/` or `://` (or starts with `/`), so prose questions and
/// bare `#` colors/markers are left intact.
fn scrub_url_query_fragment(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'?' || bytes[i] == b'#' {
            let mut token_start = i;
            while token_start > 0 && !is_url_token_boundary(bytes[token_start - 1]) {
                token_start -= 1;
            }
            let token = &bytes[token_start..i];
            let looks_like_url = token.contains(&b'/')
                || token.windows(3).any(|window| window == b"://")
                || token.starts_with(b"/");
            if looks_like_url {
                let mut end = i + 1;
                while end < bytes.len() && !is_url_token_end(bytes[end]) {
                    end += 1;
                }
                // Drop the separator and the whole query/fragment tail.
                i = end;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The canonical placeholder every dynamic token collapses to.
const DYN_PLACEHOLDER: &str = ":dyn:";

/// Replace dynamic, per-request or per-deployment tokens in `text` with one
/// canonical placeholder, then collapse whitespace and lowercase.
///
/// Collapsed shapes, in priority order: ISO-8601 date/timestamps and UUIDs
/// (structured patterns matched first), then maximal hex runs classified as
/// one token: a **pure ASCII digit run of any length** (numeric ids, epoch
/// millis, ports — so `/jobs/12` and `/jobs/13` fold) or a mixed
/// letter/digit hex run of at least eight characters containing a digit
/// (hashes and generated ids). Short all-letter hex words such as
/// `deadbeef` or `feedface` are ordinary prose and survive. The status code
/// is deliberately *not* normalized here: it is hashed raw by
/// [`fingerprint`] so `500` and `503` stay distinct.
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
            // Pure numeric segments fold at any length; mixed hex folds only
            // when long enough and digit-bearing (a hash/id, not a hex word).
            let fold = all_digits || (len >= 8 && contains_digit);
            if fold {
                out.push_str(DYN_PLACEHOLDER);
            } else {
                out.push_str(&text[i..end]);
            }
            i = end;
            continue;
        }
        // Every matched pattern above cuts at an ASCII boundary; copying one
        // Unicode scalar keeps non-ASCII error text intact.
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

/// Consume exactly `n` ASCII hex digits starting at `i`.
fn hex_n(bytes: &[u8], i: usize, n: usize) -> Option<usize> {
    let end = i.checked_add(n)?;
    bytes
        .get(i..end)
        .filter(|slice| slice.iter().all(|b| is_hex_byte(*b)))?;
    Some(end)
}

/// Consume exactly two ASCII digits.
fn two_digits(bytes: &[u8], i: usize) -> Option<usize> {
    let end = i + 2;
    bytes
        .get(i..end)
        .filter(|slice| slice.iter().all(u8::is_ascii_digit))?;
    Some(end)
}

/// Match `YYYY-MM-DD`, optionally followed by `T`/space and `HH:MM:SS`,
/// an optional fractional second and an optional `Z` or `±HH:MM` offset.
/// Returns the byte index just past the match. A date whose time suffix is
/// malformed matches as a date only.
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

/// Match a canonical 8-4-4-4-12 hex UUID, requiring the surrounding token
/// not to continue with hex or a dash.
fn match_uuid(bytes: &[u8], i: usize) -> Option<usize> {
    let mut p = hex_n(bytes, i, 8)?;
    if bytes.get(p) != Some(&b'-') {
        return None;
    }
    p += 1;
    p = hex_n(bytes, p, 4)?;
    if bytes.get(p) != Some(&b'-') {
        return None;
    }
    p += 1;
    p = hex_n(bytes, p, 4)?;
    if bytes.get(p) != Some(&b'-') {
        return None;
    }
    p += 1;
    p = hex_n(bytes, p, 4)?;
    if bytes.get(p) != Some(&b'-') {
        return None;
    }
    p += 1;
    p = hex_n(bytes, p, 12)?;
    // A longer hex/dash token is not a bare UUID.
    if bytes.get(p).is_some_and(|b| is_hex_byte(*b) || *b == b'-') {
        return None;
    }
    Some(p)
}

fn is_hex_byte(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

/// FNV-1a 64-bit hash of `text`. The basis and prime are the standard
/// FNV-1a parameters; the value is rendered as 16 lowercase hex chars.
#[must_use]
pub fn fnv1a64(text: &str) -> u64 {
    const BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = BASIS;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Stable fingerprint for one error shape: the raw status plus the
/// normalized route and (already redacted) summary.
///
/// `summary` must be passed through [`redact_summary`] (or
/// [`crate::redact::redact`] and bounded) before calling; [`build_record`]
/// does this wiring.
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
/// summary, compute the fingerprint, and stamp time/build.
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
/// not a valid record (a partial write, a future schema) return `None`.
pub fn parse_record_line(line: &str) -> Option<ServerErrorRecord> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// Read every parseable record from a spool file. A missing file is an
/// I/O error to the caller; unparseable lines are skipped.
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
    /// [`SPOOL_MAX_BYTES`] rotation threshold.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            max_bytes: SPOOL_MAX_BYTES,
        }
    }

    /// Construct a spool with an explicit rotation threshold (used by
    /// tests; the threshold is at least one byte).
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
    ///
    /// Rotation renames a full active file to `<path>.1` (replacing any
    /// previous generation) before the new line is written. Parent
    /// directories are created. No fsync is performed: a server-error
    /// spool is best-effort diagnostics, not a durability log.
    pub fn append(&self, record: &ServerErrorRecord) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(record)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        line.push(b'\n');
        self.append_line_bytes(&line)
    }

    /// Append an already-serialized JSON line (including its trailing
    /// newline). This is the primitive the background flusher uses.
    ///
    /// The whole rotate+open+write sequence runs while holding an exclusive
    /// `flock` on the sibling `<path>.lock`, so concurrent writers in the
    /// serve and gateway processes (and tests) never interleave lines or
    /// race a rotation.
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
        // The lock (and the file descriptor) release when `lock`/`file`
        // drop at the end of this call; `file` drops first.
        drop(file);
        drop(lock);
        Ok(())
    }

    /// Read every parseable record currently in this spool.
    pub fn read_records(&self) -> std::io::Result<Vec<ServerErrorRecord>> {
        read_records(&self.path)
    }

    /// Rename the active file to `<path>.1` when it is a regular file at or
    /// above the rotation threshold. Symlinks and non-regular paths are
    /// left alone (the open step rejects them).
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

/// The rotation backup path for `path`: `path` with `.1` appended to its
/// file name (for example `server-errors.jsonl.1`). The alerts tail reader
/// uses the same helper so its rotation drain always names the generation
/// the writer renamed.
#[must_use]
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| OsString::from(DEFAULT_FILE_NAME), OsString::from);
    name.push(".1");
    path.with_file_name(name)
}

/// The advisory lock path for `path`: `path` with `.lock` appended to its
/// file name (for example `server-errors.jsonl.lock`). The lock file is a
/// sibling of both the active spool and its `.1` generation.
#[must_use]
pub fn lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| OsString::from(DEFAULT_FILE_NAME), OsString::from);
    name.push(".lock");
    path.with_file_name(name)
}

/// Open (creating with owner-only mode) the sibling lock file. `O_NOFOLLOW`
/// refuses a symlink at the lock path; `O_CLOEXEC` keeps the descriptor out
/// of spawned children.
fn open_lock_file(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// Acquire an exclusive advisory lock on the sibling lock file. The
/// returned [`fs::File`] must be kept alive for the duration of the
/// rotate+append critical section; dropping it releases the lock.
fn acquire_spool_lock(path: &Path) -> std::io::Result<fs::File> {
    let lock = open_lock_file(path)?;
    flock(&lock, FlockOperation::LockExclusive)?;
    Ok(lock)
}

/// Map `ELOOP` (a symlink encountered where a regular file was expected) to
/// a clear `InvalidInput` error.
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

/// Open the active spool for append, rejecting symlinks and non-regular
/// files both before and after open, and forcing `0o600` permissions.
/// `O_NONBLOCK` makes a FIFO fail immediately rather than block the writer.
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
        // `append(true)` already enables write access and O_APPEND; naming
        // `.write(true)` too is the redundant open option clippy flags.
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

/// Messages sent from capture threads to the single background flusher.
enum WriterMsg {
    /// One serialized JSON line (with trailing newline) to append.
    Line(Vec<u8>),
    /// Barrier: reply once every preceding line has been appended.
    Flush(mpsc::SyncSender<()>),
}

/// Handle to the process-wide background spool flusher.
///
/// Captures call [`SpoolWriter::try_write_record`], which only does a bounded
/// `try_send`; the dedicated writer thread performs the blocking flock and
/// file I/O. A full queue increments [`SpoolWriter::dropped_count`] and the
/// record is discarded (best-effort diagnostics must never back-pressure a
/// request).
pub struct SpoolWriter {
    tx: SyncSender<WriterMsg>,
    dropped: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
}

impl SpoolWriter {
    /// Start the flusher thread owning `spool` and return a shared handle.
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

    /// Serialize `record` and enqueue its line without blocking. On a full
    /// or disconnected channel the record is counted as dropped.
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
    /// the flusher was gone).
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Number of line appends that failed on the writer thread.
    #[must_use]
    pub fn write_error_count(&self) -> u64 {
        self.write_errors.load(Ordering::Relaxed)
    }

    /// Block until all lines enqueued before this barrier have been appended.
    fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel::<()>(1);
        if self.tx.send(WriterMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

/// Dedicated flusher loop: append lines in order under the spool lock and
/// answer flush barriers. The spawned closure owns the spool, receiver and
/// error counter and borrows them here for the loop's lifetime; when every
/// sender (the [`SpoolWriter`] handle) is dropped, the channel disconnects
/// after queued messages drain and the thread exits.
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

/// Process-wide sink slot. `None` means capture is disabled (the default,
/// and the state every test starts from unless it installs a temp spool).
static SINK: OnceLock<Mutex<Option<Arc<SpoolWriter>>>> = OnceLock::new();

fn sink_slot() -> &'static Mutex<Option<Arc<SpoolWriter>>> {
    SINK.get_or_init(|| Mutex::new(None))
}

/// Install `spool` as the process-wide capture sink, starting its background
/// flusher and replacing any previous sink. The serving binaries call
/// [`install_default`]; tests call this with a unique temporary [`Spool`].
pub fn install(spool: Spool) {
    let writer = SpoolWriter::start(spool);
    let mut slot = sink_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(writer);
}

/// Remove the process-wide sink. Subsequent captures are no-ops until
/// [`install`] or [`install_default`] is called again. The previous
/// flusher's sender drops and its thread drains queued lines before exiting.
/// Primarily for tests.
pub fn uninstall() {
    let mut slot = sink_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = None;
}

/// Wait for the background flusher to append every record captured before
/// this call. Deterministic synchronization for tests and for shutdown
/// paths; the request capture path never calls it.
pub fn flush_sink() {
    let writer = {
        let slot = sink_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref().map(Arc::clone)
    };
    if let Some(writer) = writer {
        writer.flush();
    }
}

/// Number of records dropped by the installed sink's bounded queue (0 when
/// no sink is installed). Exposed for diagnostics and tests.
#[must_use]
pub fn sink_dropped_count() -> u64 {
    let slot = sink_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slot.as_ref().map_or(0, |writer| writer.dropped_count())
}

/// Resolve the spool path from the environment: [`ENV_LOG_PATH`] when set
/// to a non-blank value (whitespace trimmed), otherwise
/// `$HOME/.local/share/spawn-rsi/` [`DEFAULT_FILE_NAME`]. Returns `None`
/// only when neither the variable nor `HOME` is available.
///
/// This is the single resolver shared by the writer bootstrap
/// ([`install_default`]) and the alerts tail settings, so both always point
/// at the same file.
#[must_use]
#[allow(clippy::disallowed_methods)]
pub fn resolve_spool_path() -> Option<PathBuf> {
    resolve_spool_path_with(
        |name| std::env::var(name).ok(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Injectable path resolution so the env/HOME rules are testable without
/// mutating process environment.
fn resolve_spool_path_with(
    lookup: impl Fn(&str) -> Option<String>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(value) = lookup(ENV_LOG_PATH)
        && !value.trim().is_empty()
    {
        return Some(PathBuf::from(value.trim()));
    }
    home.map(|home| {
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("spawn-rsi")
            .join(DEFAULT_FILE_NAME)
    })
}

thread_local! {
    /// The route of the request currently handled on this thread, used to
    /// attribute panics caught inside deep handler calls.
    static CURRENT_ROUTE: RefCell<Option<String>> = const { RefCell::new(None) };

    /// The panic note the chained hook stored for the current thread.
    static LAST_PANIC: RefCell<Option<PanicNote>> = const { RefCell::new(None) };

    /// True while a request boundary scope is active on this thread. The
    /// chained panic hook uses it to suppress the raw payload's default
    /// stderr forwarding: the boundary logs only the redacted summary.
    static IN_CAPTURED_REQUEST: Cell<bool> = const { Cell::new(false) };
}

/// Set the route attributed to panics on the current thread. Pass `None`
/// to clear. Request boundaries prefer [`enter_request_scope`], which also
/// manages the capture flag and clears the route on drop.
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
///
/// Entering sets [`IN_CAPTURED_REQUEST`] and attributes `route` to panics;
/// dropping (on normal return *or* during unwinding) clears the flag and
/// the route, so a reused worker thread can never attribute one request's
/// route or hook behavior to the next. The handler may refine the route to
/// its canonical form with [`set_current_route`] while the scope is alive.
pub struct RequestScope {
    /// Private field prevents construction outside [`enter_request_scope`].
    _private: (),
}

/// Enter a request boundary scope attributing `route` (raw request target;
/// record building sanitizes query/fragment) to panics on this thread.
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
/// and site into the current thread's [`LAST_PANIC`] slot.
///
/// Outside a request scope the hook then chains to the previous hook (the
/// standard stderr printer), preserving normal fatal-panic output. Inside a
/// [`RequestScope`] the raw payload is *not* forwarded: the catching
/// boundary records a redacted summary and logs only that, so a secret in a
/// panic message never reaches journald via the raw hook line. Idempotent:
/// only the first call installs.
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
/// [`install_panic_hook`].
pub fn take_last_panic() -> Option<PanicNote> {
    LAST_PANIC.with(|cell| cell.borrow_mut().take())
}

/// Extract a display message from a panic payload.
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
/// resolves) and the panic hook. The serving binaries call this once at
/// startup, before they accept requests.
pub fn install_default() {
    install_panic_hook();
    if let Some(path) = resolve_spool_path() {
        install(Spool::new(path));
    }
}

/// Capture a handled HTTP error response. Values below `500` are ignored.
/// Builds the redacted record and hands it to the installed async sink; any
/// sink/I/O failure is swallowed. This function never panics and never blocks
/// on spool I/O.
pub fn capture_http(service: Service, route: &str, status: u16, summary: &str) {
    if status < 500 {
        return;
    }
    let record = build_record(service, route, status, summary, now_ms(), build_sha());
    append_to_sink(&record);
}

/// Capture a panic caught at a request boundary.
///
/// `payload` is the `Box<dyn Any + Send>` error from
/// [`std::panic::catch_unwind`] (dereferenced with `&*payload`). The note
/// stored by the panic hook on this thread is preferred because it carries
/// the panic site; the payload alone is used when no hook note is present.
/// The record is written with status `500` and a `panic:` summary that is
/// redacted by [`build_record`].
///
/// Returns the final redacted summary string so the catching boundary can
/// log *only* that (plus the sanitized route) instead of the raw payload.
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
    let writer = {
        let slot = sink_slot()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref().map(Arc::clone)
    };
    if let Some(writer) = writer {
        writer.try_write_record(record);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::redact::REDACTED;

    /// Serializes every test that touches the process-global sink or the
    /// global panic hook's TLS observations.
    static GLOBAL_LOCK: Mutex<()> = Mutex::new(());

    /// A unique spool path under the process temp directory, removed along
    /// with its rotation backup and advisory lock when the guard drops.
    struct TempSpool {
        path: PathBuf,
    }

    impl TempSpool {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "server-error-test-{tag}-{}-{nanos}.jsonl",
                std::process::id()
            ));
            Self { path }
        }

        fn spool(&self) -> Spool {
            Spool::new(self.path.clone())
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempSpool {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_file(backup_path(&self.path));
            let _ = fs::remove_file(lock_path(&self.path));
        }
    }

    fn sample_record(at_ms: i64, summary: &str) -> ServerErrorRecord {
        ServerErrorRecord {
            service: Service::SpawnServe,
            route: "/jobs/12".to_owned(),
            status: 500,
            fingerprint: "0123456789abcdef".to_owned(),
            summary: summary.to_owned(),
            at_ms,
            build_sha: None,
        }
    }

    #[test]
    fn fnv1a64_matches_known_vectors() {
        assert_eq!(fnv1a64(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(format!("{:016x}", fnv1a64("")), "cbf29ce484222325");
    }

    #[test]
    fn service_slug_round_trips() {
        for service in [Service::SpawnServe, Service::SpawnNodeGateway] {
            assert_eq!(Service::from_slug(service.slug()), Some(service));
        }
        assert_eq!(Service::from_slug("other"), None);
        assert_eq!(
            serde_json::to_string(&Service::SpawnNodeGateway).unwrap(),
            r#""node-gateway""#
        );
    }

    #[test]
    fn normalize_collapses_dynamic_shapes_and_keeps_prose() {
        let a = normalize_dynamic(
            "GET /sessions/11111111-2222-3333-4444-555555555555 at 2026-12-02T10:20:30.123Z \
             id 1733150000123 hash deadbeefcafe0123",
        );
        let b = normalize_dynamic(
            "GET /sessions/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee at 2026-12-03T11:21:31.456+02:00 \
             id 1733150000999 hash 0123456789abcdef",
        );
        assert_eq!(a, b);
        assert!(a.contains(DYN_PLACEHOLDER));
        assert!(!a.contains("2026"));
        assert!(!a.contains("173315"));
        // Whitespace and case fold.
        assert_eq!(
            normalize_dynamic("Boom   Here"),
            normalize_dynamic("boom here")
        );
        // Ordinary prose and short words survive.
        assert_eq!(
            normalize_dynamic("database connection refused"),
            "database connection refused"
        );
    }

    #[test]
    fn normalize_numeric_segments_fold_before_hex_classification() {
        // P2#4: pure numeric ids fold at any length.
        assert_eq!(normalize_dynamic("/jobs/12"), normalize_dynamic("/jobs/13"));
        assert_eq!(normalize_dynamic("/jobs/12"), "/jobs/:dyn:");
        assert_eq!(
            normalize_dynamic("port 8080 and 5432"),
            "port :dyn: and :dyn:"
        );

        // Short all-letter hex words are ordinary prose and survive.
        assert_eq!(normalize_dynamic("deadbeef"), "deadbeef");
        assert_eq!(normalize_dynamic("feedface"), "feedface");
        assert_ne!(normalize_dynamic("deadbeef"), normalize_dynamic("feedface"));

        // Long hex runs fold only when >= 8 chars AND contain a digit.
        assert_eq!(
            normalize_dynamic("hash deadbeefcafe"),
            "hash deadbeefcafe",
            "12 all-letter hex chars stay literal"
        );
        assert_eq!(
            normalize_dynamic("deadbeef1"),
            DYN_PLACEHOLDER,
            "9-char hex with a digit folds"
        );
        assert_eq!(
            normalize_dynamic("abcdef12"),
            DYN_PLACEHOLDER,
            "8-char hex with a digit folds"
        );
        assert_eq!(normalize_dynamic("0123456789abcdef"), DYN_PLACEHOLDER,);
    }

    #[test]
    fn fingerprint_is_stable_across_ids_and_secrets_but_distinct_for_status() {
        let fp1 = fingerprint(
            "/api/sessions/11111111-2222-3333-4444-555555555555",
            500,
            "query failed at 2026-12-02T10:20:30Z id 1733150000123",
        );
        let fp2 = fingerprint(
            "/api/sessions/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            500,
            "query failed at 2026-12-03T11:21:31Z id 1733150000999",
        );
        assert_eq!(fp1, fp2);
        assert_eq!(fp1.len(), 16);
        let fp503 = fingerprint(
            "/api/sessions/11111111-2222-3333-4444-555555555555",
            503,
            "query failed at 2026-12-02T10:20:30Z id 1733150000123",
        );
        assert_ne!(fp1, fp503);

        // Different DSN passwords redact to the same summary and fingerprint.
        let r1 = build_record(
            Service::SpawnServe,
            "/x",
            500,
            "connect postgres://spawn:password-one@db:5432/spawn failed",
            1,
            None,
        );
        let r2 = build_record(
            Service::SpawnServe,
            "/x",
            500,
            "connect postgres://spawn:password-two@db:5432/spawn failed",
            1,
            None,
        );
        assert_eq!(r1.fingerprint, r2.fingerprint);
        assert!(r1.summary.contains(REDACTED));
        assert!(!r1.summary.contains("password-one"));
        assert!(!r2.summary.contains("password-two"));
    }

    #[test]
    fn sanitize_route_strips_query_fragment_and_normalizes_root() {
        assert_eq!(
            sanitize_route("/api/alerts?since=1&x=2#frag"),
            "/api/alerts"
        );
        assert_eq!(sanitize_route("/"), "/");
        assert_eq!(sanitize_route("not-a-path?x=1"), "/");
        assert_eq!(sanitize_route(""), "/");
        assert_eq!(sanitize_route("/a/b?token=abc"), "/a/b");
    }

    #[test]
    fn redact_summary_cuts_after_redaction_at_char_boundary() {
        // A multibyte character sits exactly across the 1024-byte POST-redaction
        // cut; the cut must stay on a char boundary and never panic.
        let mut raw = "x".repeat(1000);
        raw.push('é'); // 2 bytes: total 1002
        raw.push_str(&"y".repeat(1000));
        let redacted = redact_summary(&raw);
        assert!(redacted.chars().count() <= MAX_SUMMARY_CHARS);
        assert!(redacted.len() <= MAX_REDACTED_SUMMARY_BYTES);
        assert!(redacted.is_char_boundary(redacted.len()));

        // A non-credential secret tail beyond the post-redaction byte cap is
        // discarded by the cap itself and can never reach the spool.
        let secret_tail = format!("{}LEAKSECRETTAIL", "a".repeat(MAX_REDACTED_SUMMARY_BYTES));
        let record = build_record(Service::SpawnServe, "/x", 500, &secret_tail, 1, None);
        assert!(!record.summary.contains("LEAKSECRETTAIL"));

        // The safety ceiling itself lands on a char boundary and is generous
        // enough for any realistic DSN.
        let safety = truncate_bytes_at_char_boundary(&raw, MAX_RAW_SUMMARY_SAFETY_BYTES);
        assert!(safety.len() <= MAX_RAW_SUMMARY_SAFETY_BYTES);
        assert!(safety.is_char_boundary(safety.len()));
    }

    #[test]
    fn dsn_all_digit_password_is_masked_despite_port_heuristic() {
        // P1#1B: redact.rs::userinfo reads the all-digit password slice as
        // `host:port` (`is_port("12345678") == true`) and leaves it raw. The
        // focused DSN pre-scrubber has no digit exception.
        let raw = "connect postgres://app:12345678@db.example/app failed";
        let out = redact_summary(raw);
        assert!(
            !out.contains("12345678"),
            "all-digit DSN password leaked: {out}"
        );
        assert!(!out.contains("app:12345678"));
        assert!(
            out.contains("postgres://app:"),
            "user/scheme preserved: {out}"
        );
        assert!(out.contains(REDACTED));
        assert!(out.contains("db.example/app"), "host/path preserved: {out}");

        // Direct scanner contract.
        assert_eq!(
            scrub_dsn_userinfo("postgres://app:12345678@db.example/app"),
            format!("postgres://app:{REDACTED}@db.example/app")
        );
        // Non-digit passwords and already-redacted spans stay stable.
        assert_eq!(
            scrub_dsn_userinfo("mysql://root:s3cr3t@db:3306/x"),
            format!("mysql://root:{REDACTED}@db:3306/x")
        );
        assert_eq!(
            scrub_dsn_userinfo(&format!("postgres://app:{REDACTED}@db/x")),
            format!("postgres://app:{REDACTED}@db/x")
        );
        // A bare host:port with no userinfo `@` is untouched.
        assert_eq!(
            scrub_dsn_userinfo("dial db.example:5432 now"),
            "dial db.example:5432 now"
        );
    }

    #[test]
    fn long_dsn_password_straddling_old_cut_is_redacted_before_truncation() {
        // P1#1A: a >1 KiB DSN whose long all-digit password crosses the OLD
        // 1024-byte PRE-redaction cut. The old order chopped the raw text
        // inside the password with no `@` in the bounded prefix, so the
        // digit prefix survived both scrubbers and the 500-char cap. The new
        // order scrubs the full 64 KiB safety window first and masks the
        // entire password before any storage cut.
        let password = "7".repeat(1100);
        let dsn = format!("postgres://app:{password}@db.example/app");
        // The DSN is longer than the 1024-byte storage cut (the same value
        // the old pre-redaction cut used) yet well inside the 64 KiB safety
        // window the new pipeline redacts in full.
        assert!(dsn.len() > MAX_REDACTED_SUMMARY_BYTES);
        let raw = format!("connection failed: {dsn}");
        assert!(raw.len() > MAX_REDACTED_SUMMARY_BYTES);
        assert!(raw.len() <= MAX_RAW_SUMMARY_SAFETY_BYTES);

        let out = redact_summary(&raw);
        assert!(
            !out.contains(&password),
            "long DSN password survived: {out}"
        );
        assert!(
            !out.chars().any(|ch| ch.is_ascii_digit()),
            "no raw digit run may remain in the redacted summary: {out}"
        );
        assert!(out.contains("postgres://app:"));
        assert!(out.contains(REDACTED));
        assert!(out.chars().count() <= MAX_SUMMARY_CHARS);
        assert!(out.len() <= MAX_REDACTED_SUMMARY_BYTES);

        // The same guarantee holds through a built spool record.
        let record = build_record(Service::SpawnServe, "/db", 500, &raw, 1, None);
        assert!(!record.summary.contains(&password));
        assert!(!record.summary.chars().any(|ch| ch.is_ascii_digit()));
    }

    #[test]
    fn inline_scrubber_kills_glued_headers_cookie_pairs_and_url_parts() {
        // P1#2: the exact gap shapes from the Codex review.
        let glued = redact_summary("request failed Authorization:Basic dXNlcjpwYXNz at edge");
        assert!(
            !glued.contains("dXNlcjpwYXNz"),
            "glued auth cred leaked: {glued}"
        );
        assert!(glued.contains("Basic"), "scheme word preserved: {glued}");
        assert!(glued.contains(REDACTED));

        let spaced = redact_summary("Authorization: Bearer abcdef0123456789ABCDEF");
        assert!(!spaced.contains("abcdef0123456789ABCDEF"));

        let cookie = redact_summary("Cookie: a=1; b=2; c=session-secret-value");
        assert!(!cookie.contains("a=1"), "cookie pair a leaked: {cookie}");
        assert!(!cookie.contains("b=2"), "cookie pair b leaked: {cookie}");
        assert!(
            !cookie.contains("session-secret-value"),
            "cookie c leaked: {cookie}"
        );
        assert!(cookie.contains("Cookie:"));

        let query = redact_summary("GET /jobs/12?sig=deadbeef&token=abc#section");
        assert!(!query.contains("sig=deadbeef"));
        assert!(!query.contains("token=abc"));
        assert!(!query.contains("section"));
        assert!(query.contains("/jobs/"));

        let authority = redact_summary("dial https://alice:s3cr3t-pass@db.example:5432/app failed");
        assert!(!authority.contains("s3cr3t-pass"));
        assert!(authority.contains(REDACTED));

        // Prose questions and bare hash markers survive the URL scrub.
        assert_eq!(
            scrub_url_query_fragment("what is this? really"),
            "what is this? really"
        );
        assert_eq!(
            scrub_url_query_fragment("color #aabbcc ok"),
            "color #aabbcc ok"
        );
    }

    #[test]
    fn spool_round_trips_records_and_skips_bad_lines() {
        let tmp = TempSpool::new("roundtrip");
        let spool = tmp.spool();
        let record = ServerErrorRecord {
            service: Service::SpawnNodeGateway,
            route: "/v1/jobs".to_owned(),
            status: 500,
            fingerprint: "0123456789abcdef".to_owned(),
            summary: "boom".to_owned(),
            at_ms: 42,
            build_sha: Some("deadbeef".to_owned()),
        };
        spool.append(&record).unwrap();
        let records = spool.read_records().unwrap();
        assert_eq!(records, vec![record.clone()]);
        assert_eq!(parse_record_line(""), None);
        assert_eq!(parse_record_line("   "), None);
        assert!(parse_record_line("not json").is_none());
        // The on-disk line uses the declared field order and the slug.
        let raw = fs::read_to_string(tmp.path()).unwrap();
        assert!(
            raw.lines().next().unwrap().starts_with(
                r#"{"service":"node-gateway","route":"/v1/jobs","status":500,"fingerprint":"0123456789abcdef","summary":"boom","at_ms":42,"build_sha":"deadbeef"}"#
            ),
            "unexpected line: {raw}"
        );
    }

    #[test]
    fn spool_rotates_to_one_backup_at_threshold() {
        let tmp = TempSpool::new("rotate");
        let spool = Spool::with_max_bytes(tmp.path(), 64);
        let record = ServerErrorRecord {
            service: Service::SpawnServe,
            route: "/rotating".to_owned(),
            status: 500,
            fingerprint: "aaaaaaaaaaaaaaaa".to_owned(),
            summary: "a reasonably long error summary to make the line exceed the tiny threshold"
                .to_owned(),
            at_ms: 1,
            build_sha: None,
        };
        for _ in 0..6 {
            spool.append(&record).unwrap();
        }
        let backup = backup_path(tmp.path());
        assert!(
            backup.exists(),
            "rotation backup should exist at {}",
            backup.display()
        );
        let active = spool.read_records().unwrap();
        let archived = read_records(&backup).unwrap();
        assert!(!active.is_empty());
        assert!(!archived.is_empty());
        // Every backup line is a parseable record.
        let backup_raw = fs::read_to_string(&backup).unwrap();
        assert_eq!(archived.len(), backup_raw.lines().count());
        // The lock file exists and is a regular 0o600 file.
        let lock = lock_path(tmp.path());
        let meta = fs::symlink_metadata(&lock).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn spool_rejects_symlink_and_fifo_paths() {
        let tmp = TempSpool::new("unsafe-open");
        let target = std::env::temp_dir().join(format!(
            "server-error-test-unsafe-target-{}-{}.txt",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::write(&target, b"not a spool").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, tmp.path()).unwrap();
        let error = tmp.spool().append(&sample_record(1, "x")).unwrap_err();
        assert!(
            matches!(error.kind(), std::io::ErrorKind::InvalidInput),
            "symlink spool must be rejected, got {error:?}"
        );
        let _ = fs::remove_file(&target);

        // A FIFO at the spool path is rejected (O_NONBLOCK + is_file check).
        let fifo_tmp = TempSpool::new("fifo");
        let status = Command::new("mkfifo").arg(fifo_tmp.path()).status();
        if let Ok(status) = status
            && status.success()
        {
            let error = fifo_tmp.spool().append(&sample_record(1, "x")).unwrap_err();
            assert!(
                matches!(error.kind(), std::io::ErrorKind::InvalidInput),
                "FIFO spool must be rejected, got {error:?}"
            );
        }
    }

    #[test]
    fn spool_lock_is_exclusive_across_open_file_descriptions() {
        let tmp = TempSpool::new("flock");
        let lock = lock_path(tmp.path());
        let first = open_lock_file(&lock).unwrap();
        flock(&first, FlockOperation::LockExclusive).unwrap();
        let second = open_lock_file(&lock).unwrap();
        let error = flock(&second, FlockOperation::NonBlockingLockExclusive).unwrap_err();
        assert_eq!(error, rustix::io::Errno::WOULDBLOCK);
        // Releasing the first lock lets a blocking acquire on another
        // description succeed.
        drop(first);
        flock(&second, FlockOperation::LockExclusive).unwrap();
    }

    #[test]
    fn resolve_spool_path_prefers_env_then_home_default() {
        let path = resolve_spool_path_with(
            |_| Some("/custom/spool.jsonl".to_owned()),
            Some(Path::new("/home/alice").as_os_str()),
        );
        assert_eq!(path, Some(PathBuf::from("/custom/spool.jsonl")));

        let trimmed = resolve_spool_path_with(
            |_| Some("  /custom/trimmed.jsonl\t".to_owned()),
            Some(Path::new("/home/alice").as_os_str()),
        );
        assert_eq!(trimmed, Some(PathBuf::from("/custom/trimmed.jsonl")));

        let blank = resolve_spool_path_with(
            |_| Some("   ".to_owned()),
            Some(Path::new("/home/alice").as_os_str()),
        );
        assert_eq!(
            blank,
            Some(PathBuf::from(
                "/home/alice/.local/share/spawn-rsi/server-errors.jsonl"
            ))
        );

        let no_home = resolve_spool_path_with(|_| None, None);
        assert_eq!(no_home, None);
    }

    #[test]
    fn build_sha_precedence_trims_and_bounds() {
        assert_eq!(
            resolve_build_sha(Some("  runtime-sha-123  "), Some("compiled-sha")),
            Some("runtime-sha-123".to_owned())
        );
        // Blank runtime value falls through to the compiled value.
        assert_eq!(
            resolve_build_sha(Some("   "), Some("  compiled-sha  ")),
            Some("compiled-sha".to_owned())
        );
        assert_eq!(
            resolve_build_sha(None, Some("  abc123  ")),
            Some("abc123".to_owned())
        );
        assert_eq!(resolve_build_sha(Some(""), None), None);
        assert_eq!(resolve_build_sha(None, Some("   ")), None);
        let long = "x".repeat(MAX_BUILD_SHA_CHARS * 2);
        let resolved = resolve_build_sha(Some(&long), None).expect("a value resolves");
        assert_eq!(resolved.chars().count(), MAX_BUILD_SHA_CHARS);
    }

    #[test]
    fn register_compiled_build_version_trims_or_falls_back() {
        let cell = OnceLock::new();
        register_compiled_build_version_in(&cell, None);
        assert_eq!(compiled_build_version_in(&cell), None);
        assert_eq!(compiled_build_version_or_in(&cell, "0.1.0"), "0.1.0");
        let blank = OnceLock::new();
        register_compiled_build_version_in(&blank, Some("   "));
        assert_eq!(compiled_build_version_or_in(&blank, "0.1.0"), "0.1.0");
        register_compiled_build_version_in(&cell, Some("  0.1.1458  "));
        register_compiled_build_version_in(&cell, Some("0.1.9999"));
        assert_eq!(compiled_build_version_in(&cell), Some("  0.1.1458  "));
        assert_eq!(compiled_build_version_or_in(&cell, "0.1.0"), "0.1.1458");
    }

    #[test]
    fn register_compiled_build_sha_keeps_first_raw_value_and_resolve_trims_it() {
        let cell = OnceLock::new();
        register_compiled_build_sha_in(&cell, None);
        assert_eq!(cell.get().copied(), None);
        register_compiled_build_sha_in(&cell, Some("  deadbeef1234  "));
        assert_eq!(cell.get().copied(), Some("  deadbeef1234  "));
        register_compiled_build_sha_in(&cell, Some("cafebabe5678"));
        assert_eq!(cell.get().copied(), Some("  deadbeef1234  "));
        assert_eq!(
            resolve_build_sha(None, cell.get().copied()),
            Some("deadbeef1234".to_owned())
        );
        assert_eq!(
            resolve_build_sha(Some("runtime999999"), cell.get().copied()),
            Some("runtime999999".to_owned())
        );
        let blank_cell = OnceLock::new();
        register_compiled_build_sha_in(&blank_cell, Some("   "));
        assert_eq!(resolve_build_sha(None, blank_cell.get().copied()), None);
    }

    #[test]
    fn capture_http_writes_through_async_sink_and_ignores_below_500() {
        let _guard = GLOBAL_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = TempSpool::new("capture");
        install(tmp.spool());
        capture_http(
            Service::SpawnNodeGateway,
            "/v1/jobs/0192ab-cd?token=zzz",
            503,
            "db connect postgres://u:pw123secret@h:5432/db failed",
        );
        capture_http(
            Service::SpawnServe,
            "/api/things/7",
            500,
            "internal failure",
        );
        capture_http(Service::SpawnServe, "/ok", 200, "fine");
        flush_sink();
        uninstall();

        let records = tmp.spool().read_records().unwrap();
        assert_eq!(records.len(), 2, "only >=500 captures are recorded");
        assert_eq!(records[0].service, Service::SpawnNodeGateway);
        assert_eq!(records[0].route, "/v1/jobs/0192ab-cd");
        assert_eq!(records[0].status, 503);
        assert!(records[0].summary.contains(REDACTED));
        assert!(!records[0].summary.contains("pw123secret"));
        assert_ne!(records[0].fingerprint, records[1].fingerprint);
        assert!(records[0].at_ms > 0);
        // Nothing leaks to disk beyond the redacted summary.
        let raw = fs::read_to_string(tmp.path()).unwrap();
        assert!(!raw.contains("pw123secret"));
        assert!(raw.contains(REDACTED));

        // After uninstall the sink is disabled again.
        capture_http(Service::SpawnServe, "/x", 500, "after uninstall");
        assert_eq!(tmp.spool().read_records().unwrap().len(), 2);
    }

    #[test]
    fn async_sink_flush_barrier_delivers_every_record() {
        let _guard = GLOBAL_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = TempSpool::new("async-queue");
        install(tmp.spool());
        for index in 0..64 {
            capture_http(
                Service::SpawnServe,
                "/async",
                500,
                &format!("async failure {index} with token abcdefgh12345678"),
            );
        }
        flush_sink();
        assert_eq!(sink_dropped_count(), 0);
        uninstall();
        let records = tmp.spool().read_records().unwrap();
        assert_eq!(records.len(), 64);
    }

    #[test]
    fn writer_queue_accounts_full_and_disconnected() {
        // Deterministic accounting without a live flusher thread.
        let (tx, rx) = mpsc::sync_channel::<WriterMsg>(1);
        let writer = SpoolWriter {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
            write_errors: Arc::new(AtomicU64::new(0)),
        };
        writer.try_write_record(&sample_record(1, "first"));
        writer.try_write_record(&sample_record(2, "second"));
        assert_eq!(writer.dropped_count(), 1, "second line hits the cap");
        drop(rx);
        writer.try_write_record(&sample_record(3, "third"));
        assert_eq!(writer.dropped_count(), 2, "disconnected sender counts too");
    }

    #[test]
    fn caught_panic_is_recorded_with_site_and_redaction() {
        let _guard = GLOBAL_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        install_panic_hook();
        let tmp = TempSpool::new("panic");
        install(tmp.spool());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("boom connecting postgres://spawn:hunter2secret@db:5432/spawn");
        }));
        let payload = result.expect_err("the closure panics");
        let redacted = capture_panic(Service::SpawnServe, "/api/panic-route", &*payload);
        flush_sink();
        uninstall();

        let records = tmp.spool().read_records().unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.status, 500);
        assert_eq!(record.route, "/api/panic-route");
        assert!(record.summary.starts_with("panic: boom"));
        assert!(
            record.summary.contains("server_error.rs:"),
            "panic site should name this module: {}",
            record.summary
        );
        assert!(!record.summary.contains("hunter2secret"));
        assert!(record.summary.contains(REDACTED));
        // The boundary-facing return value is itself the redacted summary.
        assert_eq!(redacted, record.summary);
        assert!(!redacted.contains("hunter2secret"));
        let raw = fs::read_to_string(tmp.path()).unwrap();
        assert!(!raw.contains("hunter2secret"));
    }

    #[test]
    fn request_scope_sets_and_clears_capture_flag_and_route() {
        assert!(!in_captured_request());
        assert_eq!(current_route(), None);
        {
            let _scope = enter_request_scope("/api/things/7?token=secret");
            assert!(in_captured_request());
            assert_eq!(
                current_route().as_deref(),
                Some("/api/things/7?token=secret")
            );
            // A handler refines the canonical route while the scope lives.
            set_current_route(Some("/api/things/7"));
            assert_eq!(current_route().as_deref(), Some("/api/things/7"));
        }
        assert!(!in_captured_request());
        assert_eq!(current_route(), None);

        // The guard also clears during unwinding (Drop runs).
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _scope = enter_request_scope("/boom");
            assert!(in_captured_request());
            panic!("scope unwind");
        }));
        assert!(caught.is_err());
        assert!(!in_captured_request());
        assert_eq!(current_route(), None);
    }

    #[test]
    fn panic_inside_scope_stores_note_but_hook_suppresses_forwarding() {
        let _guard = GLOBAL_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        install_panic_hook();
        let scope = enter_request_scope("/api/scope-panic");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("scoped panic with secret token ZZZSCOPESECRETZZZ");
        }));
        assert!(result.is_err());
        // The chained hook still stored the note for the boundary to consume.
        let note = take_last_panic().expect("hook stored the panic note");
        assert!(note.message.contains("ZZZSCOPESECRETZZZ"));
        // The suppression flag was active when the hook ran; the scope drop
        // clears it for the next request.
        assert!(in_captured_request());
        drop(scope);
        assert!(!in_captured_request());
    }

    #[test]
    fn current_route_thread_local_defaults_to_none_and_round_trips() {
        set_current_route(Some("/api/x"));
        assert_eq!(current_route().as_deref(), Some("/api/x"));
        set_current_route(None);
        assert_eq!(current_route(), None);
    }

    /// R4 P1#4: a raw summary that crosses the 64 KiB safety cap can be cut
    /// INSIDE an opening `scheme://user:PASSWORD…` authority before its `@`
    /// is reached. Every userinfo scanner keys off `@`, so without the
    /// fail-closed tail guard the severed password prefix (here 70 000
    /// digits) would survive into the redacted/1 KiB-capped summary. The
    /// guard masks from the authority colon to EOF before the other
    /// scrubbers and the shared redactor run.
    #[test]
    fn r4_truncated_authority_tail_masks_severed_dsn_password() {
        let password = "7".repeat(70_000);
        let raw = format!("postgres://app:{password}@db.example/app");
        assert!(
            raw.len() > MAX_RAW_SUMMARY_SAFETY_BYTES,
            "fixture must actually cross the safety cap: {}",
            raw.len()
        );
        let redacted = redact_summary(&raw);
        assert!(
            redacted.contains(REDACTED),
            "the unresolved authority tail must be masked: {:?}",
            redacted.chars().take(160).collect::<String>()
        );
        assert!(
            !redacted.bytes().any(|byte| byte.is_ascii_digit()),
            "no digit from the severed 70k-char password may survive: {:?}",
            redacted.chars().take(200).collect::<String>()
        );
        assert!(
            redacted.len() <= MAX_REDACTED_SUMMARY_BYTES,
            "post-redaction byte cap holds: {}",
            redacted.len()
        );
        assert!(
            redacted.starts_with("postgres://app:"),
            "the scheme/user prefix before the colon is retained: {:?}",
            redacted.chars().take(80).collect::<String>()
        );
    }

    /// R4 P1#4 scope guard: inputs at or below the 64 KiB safety cap bypass
    /// the truncated-tail guard entirely. An ordinary short URL carrying a
    /// numeric port (`http://host:5432`) must pass through the normal
    /// pipeline unchanged and never be mistaken for a severed credential.
    #[test]
    fn r4_short_authority_with_port_is_not_tail_masked() {
        let raw = "dial tcp http://host:5432 now";
        let redacted = redact_summary(raw);
        assert!(
            redacted.contains("host:5432"),
            "port authority preserved: {redacted}"
        );
        assert!(
            !redacted.contains(REDACTED),
            "no masking expected: {redacted}"
        );
    }

    /// R5 Seed QA regression: every quoted / escaped-quoted credential shape
    /// from the QA matrix must lose its canary through the focused header
    /// scrubber, the full [`redact_summary`] pipeline, and a built
    /// [`build_record`] JSONL line. Redaction must be idempotent, and the
    /// JSON-wrapped shape must keep its outer JSON string quotes and parse
    /// as valid JSON.
    #[test]
    #[allow(clippy::too_many_lines)] // ten-fixture QA matrix with six assertions each
    fn r5_quoted_credential_headers_mask_all_seed_qa_canary_shapes() {
        // (label, raw summary, canary that must never survive) — the full
        // Seed QA R4 shape matrix (10 inputs / 9 distinct canaries).
        let shapes: &[(&str, &str, &str)] = &[
            (
                "double-quoted Basic",
                "Authorization: Basic \"R4CANARY1\"",
                "R4CANARY1",
            ),
            (
                "single-quoted Basic",
                "Authorization: Basic 'R4CANARY2'",
                "R4CANARY2",
            ),
            (
                "single-quoted Bearer",
                "Authorization: Bearer 'R4CANARY3'",
                "R4CANARY3",
            ),
            (
                "double-quoted Bearer",
                "Authorization: Bearer \"R4CANARY4\"",
                "R4CANARY4",
            ),
            (
                "literal backslash-escaped Basic quotes",
                "Authorization: Basic \\\"R4CANARY5\\\"",
                "R4CANARY5",
            ),
            (
                "glued colon with double-quoted Basic",
                "Authorization:Basic \"R4CANARY6\"",
                "R4CANARY6",
            ),
            (
                "quoted Cookie pair followed by another pair",
                "Cookie: session=\"R4CANARY7\"; token=abc",
                "R4CANARY7",
            ),
            (
                "quoted Basic user:pass",
                "Authorization: Basic \"user:R4CANARY8\"",
                "R4CANARY8",
            ),
            (
                "tab-indented double-quoted Basic",
                "\tAuthorization: Basic \"R4CANARY9\"",
                "R4CANARY9",
            ),
            (
                "JSON wrapper with escaped inner Basic quotes",
                "{\"Authorization\":\"Basic \\\"R4CANARY5\\\"\"}",
                "R4CANARY5",
            ),
        ];

        for (label, raw, canary) in shapes {
            // The focused pre-redaction scrubber removes the whole quoted
            // secret span and always leaves the placeholder.
            let scrubbed = scrub_credential_headers(raw);
            assert!(
                !scrubbed.contains(canary),
                "scrubber leak [{label}]: {scrubbed}"
            );
            assert!(
                scrubbed.contains(REDACTED),
                "scrubber must mask [{label}]: {scrubbed}"
            );

            // Full summary pipeline (DSN/header/URL scrubbers + shared redactor
            // + length caps).
            let summary = redact_summary(raw);
            assert!(
                !summary.contains(canary),
                "redact_summary leak [{label}]: {summary}"
            );
            assert!(
                summary.contains(REDACTED),
                "summary must carry the placeholder [{label}]: {summary}"
            );

            // Idempotence: a second full pass is a fixed point and stays clean.
            let again = redact_summary(&summary);
            assert_eq!(
                again, summary,
                "non-idempotent redaction [{label}]: {summary:?} -> {again:?}"
            );
            assert!(
                !again.contains(canary),
                "second pass leaked [{label}]: {again}"
            );

            // The same guarantee holds through a built record and its JSONL
            // serialization plus parse-back.
            let record = build_record(
                Service::SpawnServe,
                "/api/r5-headers",
                500,
                raw,
                1_760_000_000_000,
                Some("r5test".to_owned()),
            );
            assert!(
                !record.summary.contains(canary),
                "record summary leak [{label}]: {}",
                record.summary
            );
            let json_line = serde_json::to_string(&record).expect("record serializes to JSONL");
            assert!(
                !json_line.contains(canary),
                "JSONL line leak [{label}]: {json_line}"
            );
            let parsed = parse_record_line(&json_line).expect("JSONL line parses back");
            assert!(
                !parsed.summary.contains(canary),
                "parsed JSONL leak [{label}]: {}",
                parsed.summary
            );
        }

        // The JSON-wrapped shape is the outer-quote contract: at the scrubber
        // layer only the inner escaped span is replaced and the outer JSON
        // string quotes survive verbatim.
        let json_raw = "{\"Authorization\":\"Basic \\\"R4CANARY5\\\"\"}";
        let expected_json_scrubbed = format!("{{\"Authorization\":\"Basic {REDACTED}\"}}");
        assert_eq!(
            scrub_credential_headers(json_raw),
            expected_json_scrubbed,
            "outer JSON wrapper quotes must survive the header scrub"
        );

        // Through the full pipeline the JSON document still parses and the
        // Authorization string value is redacted (the shared json_keys pass
        // may collapse the preserved `Basic ` prefix into the placeholder).
        let summary_json = redact_summary(json_raw);
        let value: serde_json::Value =
            serde_json::from_str(&summary_json).unwrap_or_else(|error| {
                panic!("redacted JSON wrapper must stay valid JSON ({error}): {summary_json}")
            });
        let auth = value
            .get("Authorization")
            .and_then(serde_json::Value::as_str)
            .expect("Authorization string value survives");
        assert!(
            !auth.contains("R4CANARY5"),
            "JSON auth value leaked: {auth}"
        );
        assert!(
            auth.contains(REDACTED),
            "JSON auth value must be redacted: {auth}"
        );
        assert!(
            !summary_json.contains("R4CANARY5"),
            "JSON summary leaked canary: {summary_json}"
        );
    }

    /// R6 Codex High CR R5 delta (`e3afab5ba`): the four genuine P1
    /// regressions — JSON outer-quote preservation for every JSON string
    /// header/Cookie field, exact (not substring) redaction fixed points,
    /// glued suffixes after empty/closed quoted spans, and backslash
    /// escapes that never swallow CR/LF or split multibyte UTF-8.
    #[test]
    #[allow(clippy::too_many_lines)] // four P1 families with the full pipeline matrix
    fn r6_codex_r5_p1_json_fixedpoint_glue_escape() {
        // (label, raw summary, secret that must never survive any layer)
        let leak_shapes: &[(&str, &str, &str)] = &[
            (
                "json Authorization plain scheme keeps outer quotes",
                "{\"Authorization\":\"Basic abc123\",\"status\":500}",
                "abc123",
            ),
            (
                "json Cookie field keeps sibling field",
                "{\"Cookie\":\"session=abc\",\"status\":500}",
                "session=abc",
            ),
            (
                "cookie embedding placeholder still masks whole value",
                "Cookie: note=\"[redacted]\"; session=opaque-session-value",
                "opaque-session-value",
            ),
            (
                "empty quoted key with glued api key",
                "X-Api-Key:\"\"opaque-api-key",
                "opaque-api-key",
            ),
            (
                "empty quoted Basic with glued secret",
                "Authorization: Basic \"\"secret-glued-r6",
                "secret-glued-r6",
            ),
            (
                "closed quoted key with glued suffix",
                "X-Api-Key:\"a\"opaque-api-key",
                "opaque-api-key",
            ),
            (
                "backslash before LF must not eat the next header",
                "Authorization:Basic \"abc\\\nX-Api-Key: \"opaque-api-key\"",
                "opaque-api-key",
            ),
            (
                "backslash before multibyte UTF-8 stays in quoted span",
                "Authorization: Basic \"R6MB\\éR6CANARY10\"",
                "R6CANARY10",
            ),
        ];

        for (label, raw, secret) in leak_shapes {
            let scrubbed = scrub_credential_headers(raw);
            assert!(
                !scrubbed.contains(secret),
                "R6 scrubber leak [{label}]: {scrubbed}"
            );
            assert!(
                scrubbed.contains(REDACTED),
                "R6 scrubber missing placeholder [{label}]: {scrubbed}"
            );
            let scrubbed_again = scrub_credential_headers(&scrubbed);
            assert_eq!(
                scrubbed_again, scrubbed,
                "R6 scrubber non-idempotent [{label}]: {scrubbed:?} -> {scrubbed_again:?}"
            );

            let summary = redact_summary(raw);
            assert!(
                !summary.contains(secret),
                "R6 summary leak [{label}]: {summary}"
            );
            let again = redact_summary(&summary);
            assert_eq!(
                again, summary,
                "R6 summary non-idempotent [{label}]: {summary:?} -> {again:?}"
            );
            assert!(
                !again.contains(secret),
                "R6 second-pass leak [{label}]: {again}"
            );

            let record = build_record(
                Service::SpawnServe,
                "/api/r6-p1",
                500,
                raw,
                1_760_000_000_001,
                Some("r6test".to_owned()),
            );
            assert!(
                !record.summary.contains(secret),
                "R6 record summary leak [{label}]: {}",
                record.summary
            );
            let json_line = serde_json::to_string(&record).expect("record serializes to JSONL");
            assert!(
                !json_line.contains(secret),
                "R6 JSONL line leak [{label}]: {json_line}"
            );
            let parsed = parse_record_line(&json_line).expect("JSONL line parses back");
            assert!(
                !parsed.summary.contains(secret),
                "R6 parsed JSONL leak [{label}]: {}",
                parsed.summary
            );
        }

        // P1#1 exact JSON contracts: outer quotes and sibling fields survive
        // the focused scrubber, and the full summary parses as valid JSON.
        let json_auth = "{\"Authorization\":\"Basic abc123\",\"status\":500}";
        assert_eq!(
            scrub_credential_headers(json_auth),
            format!("{{\"Authorization\":\"Basic {REDACTED}\",\"status\":500}}"),
            "JSON Authorization scrubber contract"
        );
        let auth_summary = redact_summary(json_auth);
        let auth_value: serde_json::Value =
            serde_json::from_str(&auth_summary).unwrap_or_else(|error| {
                panic!("JSON Authorization must stay valid ({error}): {auth_summary}")
            });
        assert_eq!(
            auth_value.get("status").and_then(serde_json::Value::as_i64),
            Some(500),
            "sibling status field must survive: {auth_summary}"
        );
        let auth_field = auth_value
            .get("Authorization")
            .and_then(serde_json::Value::as_str)
            .expect("Authorization string value survives");
        assert!(
            auth_field.contains(REDACTED) && !auth_field.contains("abc123"),
            "Authorization field wrong: {auth_field}"
        );

        let json_cookie = "{\"Cookie\":\"session=abc\",\"status\":500}";
        assert_eq!(
            scrub_credential_headers(json_cookie),
            format!("{{\"Cookie\":\"{REDACTED}\",\"status\":500}}"),
            "JSON Cookie scrubber contract"
        );
        let cookie_summary = redact_summary(json_cookie);
        let cookie_value: serde_json::Value =
            serde_json::from_str(&cookie_summary).unwrap_or_else(|error| {
                panic!("JSON Cookie must stay valid ({error}): {cookie_summary}")
            });
        assert_eq!(
            cookie_value
                .get("status")
                .and_then(serde_json::Value::as_i64),
            Some(500),
            "sibling status field must survive: {cookie_summary}"
        );
        let cookie_field = cookie_value
            .get("Cookie")
            .and_then(serde_json::Value::as_str)
            .expect("Cookie string value survives");
        assert!(
            cookie_field.contains(REDACTED) && !cookie_field.contains("session=abc"),
            "Cookie field wrong: {cookie_field}"
        );

        // P1#2: an embedded placeholder must not suppress whole-cookie
        // masking, and the collapsed cookie is a clean fixed point.
        let p12 = "Cookie: note=\"[redacted]\"; session=opaque-session-value";
        let p12_scrubbed = scrub_credential_headers(p12);
        assert_eq!(
            p12_scrubbed,
            format!("Cookie: {REDACTED}"),
            "P1#2 scrub: {p12_scrubbed:?}"
        );
        assert_eq!(
            scrub_credential_headers(&p12_scrubbed),
            p12_scrubbed,
            "P1#2 scrubber idempotence"
        );
        let p12_summary = redact_summary(p12);
        assert!(
            !p12_summary.contains("opaque-session-value"),
            "P1#2 summary leak: {p12_summary}"
        );
        assert_eq!(
            redact_summary(&p12_summary),
            p12_summary,
            "P1#2 summary idempotence"
        );

        // P1#3: empty/closed quoted spans with glued suffixes collapse to a
        // single placeholder.
        assert_eq!(
            scrub_credential_headers("X-Api-Key:\"\"opaque-api-key"),
            format!("X-Api-Key:{REDACTED}"),
            "P1#3 empty-quote glue"
        );
        assert_eq!(
            scrub_credential_headers("X-Api-Key:\"a\"opaque-api-key"),
            format!("X-Api-Key:{REDACTED}"),
            "P1#3 closed-quote glue"
        );
        assert_eq!(
            scrub_credential_headers("Authorization: Basic \"\"secret"),
            format!("Authorization: Basic {REDACTED}"),
            "P1#3 Basic empty-quote glue"
        );

        // P1#4: a backslash immediately before a real LF must terminate the
        // first header's span at the line break; the next header is still
        // parsed and masked, with both secrets gone.
        let p14 = "Authorization:Basic \"abc\\\nX-Api-Key: \"opaque-api-key\"";
        let p14_scrubbed = scrub_credential_headers(p14);
        assert!(
            p14_scrubbed.contains("Authorization:Basic [redacted]"),
            "P1#4 first line: {p14_scrubbed:?}"
        );
        assert!(
            p14_scrubbed.contains("X-Api-Key: [redacted]"),
            "P1#4 second line: {p14_scrubbed:?}"
        );
        assert!(
            !p14_scrubbed.contains("opaque-api-key"),
            "P1#4 scrubber leak: {p14_scrubbed:?}"
        );
        let p14_summary = redact_summary(p14);
        assert!(
            !p14_summary.contains("opaque-api-key"),
            "P1#4 summary leak: {p14_summary}"
        );
        assert_eq!(
            redact_summary(&p14_summary),
            p14_summary,
            "P1#4 idempotence"
        );
    }

    /// Assert every marker is absent at every redaction layer (focused
    /// scrubber, `redact_summary` twice, `build_record` -> JSONL ->
    /// `parse_record_line`) and that `redact_summary` is a fixed point.
    fn assert_r6_pipeline_clean(raw: &str, secrets: &[&str]) {
        let scrubbed = scrub_credential_headers(raw);
        for secret in secrets {
            assert!(
                !scrubbed.contains(secret),
                "R6 seed-QA scrubber leak [{secret}]: {scrubbed}"
            );
            let summary = redact_summary(raw);
            assert!(
                !summary.contains(secret),
                "R6 seed-QA summary leak [{secret}]: {summary}"
            );
            let again = redact_summary(&summary);
            assert_eq!(
                again, summary,
                "R6 seed-QA summary not idempotent for {raw:?}"
            );
            assert!(
                !again.contains(secret),
                "R6 seed-QA second-pass leak [{secret}]: {again}"
            );
            let record = build_record(
                Service::SpawnServe,
                "/api/r6-seed-qa-r5",
                500,
                raw,
                1_760_000_000_002,
                Some("r6seedqa".to_owned()),
            );
            assert!(
                !record.summary.contains(secret),
                "R6 seed-QA record leak [{secret}]: {}",
                record.summary
            );
            let json_line = serde_json::to_string(&record).expect("record serializes to JSONL");
            assert!(
                !json_line.contains(secret),
                "R6 seed-QA JSONL leak [{secret}]: {json_line}"
            );
            let parsed = parse_record_line(&json_line).expect("JSONL line parses back");
            assert!(
                !parsed.summary.contains(secret),
                "R6 seed-QA parsed JSONL leak [{secret}]: {}",
                parsed.summary
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // Seed QA R5 three residual families + full pipeline matrix
    fn r6_seed_qa_r5_residual_families() {
        // R-A / C1 (Independent Seed QA R5 verdict, ordinal 1285): the
        // scheme word is directly glued to the opening quote with zero
        // HSPACE. `Basic` must be preserved and the glued quoted token
        // masked as one span -> `Authorization: Basic[redacted]`.
        let ra = "Authorization: Basic\"R5EC1NOSP6301\"";
        let ra_scrubbed = scrub_credential_headers(ra);
        assert_eq!(
            ra_scrubbed,
            format!("Authorization: Basic{REDACTED}"),
            "R-A scheme-quote glue contract: {ra_scrubbed:?}"
        );
        assert_eq!(
            scrub_credential_headers(&ra_scrubbed),
            ra_scrubbed,
            "R-A scrubber idempotence"
        );
        let ra_summary = redact_summary(ra);
        assert!(
            !ra_summary.contains("R5EC1NOSP6301"),
            "R-A summary leak: {ra_summary}"
        );
        assert_eq!(
            redact_summary(&ra_summary),
            ra_summary,
            "R-A summary idempotence"
        );
        // The exact R-A sentence from the QA evidence r6trace probe.
        assert_r6_pipeline_clean(
            "upstream 500 echo Authorization: Basic\"R6C1NOSP7001\" while handling",
            &["R6C1NOSP7001"],
        );

        // R-C / C16: a quoted span that literally contains the placeholder
        // must be masked in full (fail-closed) instead of skipped; the
        // collapsed output is a clean fixed point.
        let c16_raw = "Authorization: Basic \"R5EC16META6318 [redacted]\"";
        let c16_scrubbed = scrub_credential_headers(c16_raw);
        assert_eq!(
            c16_scrubbed,
            format!("Authorization: Basic {REDACTED}"),
            "R-C placeholder-span contract: {c16_scrubbed:?}"
        );
        assert_eq!(
            scrub_credential_headers(&c16_scrubbed),
            c16_scrubbed,
            "R-C scrubber idempotence"
        );
        let c16_summary = redact_summary(c16_raw);
        assert!(
            !c16_summary.contains("R5EC16META6318"),
            "R-C summary leak: {c16_summary}"
        );
        assert_eq!(
            redact_summary(&c16_summary),
            c16_summary,
            "R-C summary idempotence"
        );
        // The exact R-C sentence from the QA evidence r6trace probe.
        assert_r6_pipeline_clean(
            "upstream 500 echo Authorization: Basic \"R6META7318 [redacted]\" while handling",
            &["R6META7318"],
        );

        // R-B: ` | `-joined multi-header echoes. Each token is bounded at
        // the pipe and every later header is planned; plain quotes, escaped
        // quotes, glued colons and tab indentation all stay masked.
        let rb_plain = "Authorization: Basic \"R5BPLAIN7007\" | X-Api-Key: \"R5BKEY8008\"";
        assert_eq!(
            scrub_credential_headers(rb_plain),
            format!("Authorization: Basic {REDACTED} | X-Api-Key: {REDACTED}"),
            "R-B plain-quote pipe contract"
        );
        assert_r6_pipeline_clean(rb_plain, &["R5BPLAIN7007", "R5BKEY8008"]);

        let rb_glue = "Authorization:Basic\"R5BGLUE7007\"|X-Api-Key:\"R5BGLUE8008\"";
        assert_eq!(
            scrub_credential_headers(rb_glue),
            format!("Authorization:Basic{REDACTED}|X-Api-Key:{REDACTED}"),
            "R-B glued pipe contract"
        );
        assert_r6_pipeline_clean(rb_glue, &["R5BGLUE7007", "R5BGLUE8008"]);

        let rb_escaped = "Authorization: Basic \\\"R5BESC7009\\\" | X-Api-Key: \\\"R5BESC8010\\\"";
        assert_eq!(
            scrub_credential_headers(rb_escaped),
            format!("Authorization: Basic {REDACTED} | X-Api-Key: {REDACTED}"),
            "R-B escaped-quote pipe contract"
        );
        assert_r6_pipeline_clean(rb_escaped, &["R5BESC7009", "R5BESC8010"]);

        let rb_tab = "Authorization:\tBasic TABSECRET7001 tail | X-Api-Key: \"R5BTAB8011\"";
        let rb_tab_scrubbed = scrub_credential_headers(rb_tab);
        assert!(
            rb_tab_scrubbed.contains("Authorization:\tBasic [redacted]"),
            "R-B tab first header: {rb_tab_scrubbed:?}"
        );
        assert!(
            rb_tab_scrubbed.contains("X-Api-Key: [redacted]"),
            "R-B tab second header: {rb_tab_scrubbed:?}"
        );
        assert_r6_pipeline_clean(rb_tab, &["TABSECRET7001", "R5BTAB8011"]);

        let rb_chain = "Authorization: Basic \"a\"R5BCHAIN7014\"\"R5BCHAIN7015";
        assert_eq!(
            scrub_credential_headers(rb_chain),
            format!("Authorization: Basic {REDACTED}"),
            "R-B chained glued quotes contract"
        );
        assert_r6_pipeline_clean(rb_chain, &["R5BCHAIN7014", "R5BCHAIN7015"]);

        // The exact gateway C-R2 bundle reproduced by the QA r6trace probe
        // (verbatim runtime string; Rust line continuation strips the source
        // newline + indentation exactly as in the QA evidence probe).
        let rb_bundle = "upstream 500 echo: Authorization:\tBasic TABR6202 tail | \
                         Authorization:BASIC UPPERR6303 | \
                         Cookie: session=COOKR6505; token=COOKTR6506 | \
                         Authorization: Basic \"R6QUOTED7007\" | \
                         X-Api-Key:DIRECTR6808 | \
                         escaped Authorization: Basic \\\"R6ESCAPED7009\\\"";
        let bundle_markers = [
            "TABR6202",
            "UPPERR6303",
            "COOKR6505",
            "COOKTR6506",
            "R6QUOTED7007",
            "DIRECTR6808",
            "R6ESCAPED7009",
        ];
        let bundle_scrubbed = scrub_credential_headers(rb_bundle);
        assert!(
            bundle_scrubbed.contains("Authorization:\tBasic [redacted]"),
            "R-B bundle first header: {bundle_scrubbed:?}"
        );
        assert!(
            bundle_scrubbed.contains("Authorization:BASIC [redacted]"),
            "R-B bundle second header: {bundle_scrubbed:?}"
        );
        assert!(
            bundle_scrubbed.contains("Cookie: [redacted]"),
            "R-B bundle cookie: {bundle_scrubbed:?}"
        );
        assert_eq!(
            scrub_credential_headers(&bundle_scrubbed),
            bundle_scrubbed,
            "R-B bundle scrubber idempotence"
        );
        assert_r6_pipeline_clean(rb_bundle, &bundle_markers);
    }
}
