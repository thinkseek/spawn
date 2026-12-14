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
