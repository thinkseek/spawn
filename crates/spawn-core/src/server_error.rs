//! Redacted server-error capture and the bounded JSONL spool shared by the
//! two long-running HTTP services, `spawn serve` and `spawn-node-gateway`.
//!
//! Every HTTP response with status `>= 500` and every panic caught at a
//! request boundary is turned into a [`ServerErrorRecord`] and appended, as
//! one JSON line, to the spool named by [`ENV_LOG_PATH`]
//! (`SPAWN_SERVER_ERRORS_LOG`). When that variable is unset the spool lives
//! at `$HOME/.local/share/spawn-rsi/server-errors.jsonl` (see
//! [`resolve_log_path`]).
//!
//! Two rules make the spool safe to ship and safe to tail:
//!
//! - **Redaction before serialization.** The free-text summary always passes
//!   through [`crate::redact::redact`] (and the route through it as well,
//!   after its query/fragment are stripped), so a DSN password, bearer
//!   token, credential header or key material can never reach the file in
//!   plaintext.
//! - **A stable fingerprint.** [`fingerprint`] hashes the status together
//!   with a normalized route and summary in which UUIDs, ISO timestamps,
//!   long hex runs and digit runs all become one canonical placeholder.
//!   Errors that differ only by a generated id or timestamp fold to the
//!   same `server_error:<service>:<fingerprint>` alert key.
//!
//! Writes are best effort: [`Spool::append`] returns an I/O error that the
//! capture entry points ignore, so spool or disk trouble can never change an
//! HTTP response or panic the serving path. The file rotates once it reaches
//! [`SPOOL_MAX_BYTES`] into `<file>.1`, keeping the spool bounded.
//!
//! The process-wide sink is opt-in via [`install`] (the serving binaries
//! call [`install_default`] at startup). With no sink installed every
//! [`capture_http`] / [`capture_panic`] call is a no-op, which keeps unit
//! and integration test runs — and the `rsi/scenarios/check-tests.sh`
//! scratch sweep — free of stray spool files unless a test installs its own
//! unique temporary [`Spool`].

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::redact::redact;

/// Environment variable naming the JSONL server-error spool.
///
/// When set to a non-empty path, captures append there. When unset (or
/// blank), [`resolve_log_path`] falls back to the per-user state directory.
pub const ENV_LOG_PATH: &str = "SPAWN_SERVER_ERRORS_LOG";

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

/// The service that produced a [`ServerErrorRecord`].
///
/// The serialized form is the stable slug used in spool JSON and in alert
/// keys (`server_error:<service>:<fingerprint>`); do not rename the
/// `serde` values without a migration.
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
    /// time, inside [`capture_http`]).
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

/// The compile-time build SHA from `SPAWN_BUILD_SHA`, trimmed and
/// character-bounded; `None` for builds that did not supply it (for example
/// ordinary `cargo test` builds).
#[must_use]
pub fn build_sha() -> Option<String> {
    option_env!("SPAWN_BUILD_SHA")
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(|sha| truncate_chars(sha, MAX_BUILD_SHA_CHARS))
}

/// Keep at most `max` Unicode characters of `text`.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

/// Normalize a raw request target into a safe route: drop the query string
/// and fragment, require an absolute path (anything else becomes `/`), run
/// the shared redactor as defense in depth, and bound the length.
#[must_use]
pub fn sanitize_route(raw_url: &str) -> String {
    let path = raw_url.split(['?', '#']).next().unwrap_or("/").trim();
    let path = if path.is_empty() || !path.starts_with('/') {
        "/"
    } else {
        path
    };
    truncate_chars(&redact(path), MAX_ROUTE_CHARS)
}

/// Redact a free-text error summary and bound its length. Redaction runs on
/// the full text before truncation so a credential shape is never cut into
/// a surviving fragment.
#[must_use]
pub fn redact_summary(raw: &str) -> String {
    truncate_chars(&redact(raw), MAX_SUMMARY_CHARS)
}

/// The canonical placeholder every dynamic token collapses to.
const DYN_PLACEHOLDER: &str = ":dyn:";

/// Replace dynamic, per-request or per-deployment tokens in `text` with one
/// canonical placeholder, then collapse whitespace and lowercase.
///
/// Collapsed shapes: ISO-8601 date/timestamps (with optional fractional
/// seconds and `Z`/offset), UUIDs, hex runs of at least seven characters
/// (hashes and generated ids), and ASCII digit runs (numeric ids, epoch
/// millis, ports). The status code is deliberately *not* normalized here:
/// it is hashed raw by [`fingerprint`] so `500` and `503` stay distinct.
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
            if end - i >= 7 {
                out.push_str(DYN_PLACEHOLDER);
            } else {
                out.push_str(&text[i..end]);
            }
            i = end;
            continue;
        }
        if bytes[i].is_ascii_digit() {
            let mut end = i + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            out.push_str(DYN_PLACEHOLDER);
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

    /// Append `record` as one JSON line.
    ///
    /// Rotation renames a full active file to `<path>.1` (replacing any
    /// previous generation) before the new line is written. Parent
    /// directories are created. No fsync is performed: a server-error
    /// spool is best-effort diagnostics, not a durability log.
    pub fn append(&self, record: &ServerErrorRecord) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(record)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        line.push(b'\n');
        self.rotate_if_full()?;
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(&line)
    }

    /// Read every parseable record currently in this spool.
    pub fn read_records(&self) -> std::io::Result<Vec<ServerErrorRecord>> {
        read_records(&self.path)
    }

    fn rotate_if_full(&self) -> std::io::Result<()> {
        let Ok(metadata) = fs::metadata(&self.path) else {
            return Ok(());
        };
        if metadata.len() < self.max_bytes {
            return Ok(());
        }
        fs::rename(&self.path, backup_path(&self.path))
    }
}

/// The rotation backup path for `path`: `path` with `.1` appended to its
/// file name (for example `server-errors.jsonl.1`).
fn backup_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| OsString::from(DEFAULT_FILE_NAME), OsString::from);
    name.push(".1");
    path.with_file_name(name)
}

/// Process-wide sink slot. `None` means capture is disabled (the default,
/// and the state every test starts from unless it installs a temp spool).
static SINK: OnceLock<Mutex<Option<Spool>>> = OnceLock::new();

fn sink_slot() -> &'static Mutex<Option<Spool>> {
    SINK.get_or_init(|| Mutex::new(None))
}

/// Install `spool` as the process-wide capture sink, replacing any previous
/// sink. The serving binaries call [`install_default`]; tests call this
/// with a unique temporary [`Spool`].
pub fn install(spool: Spool) {
    let mut slot = sink_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(spool);
}

/// Remove the process-wide sink. Subsequent captures are no-ops until
/// [`install`] or [`install_default`] is called again. Primarily for tests.
pub fn uninstall() {
    let mut slot = sink_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = None;
}

/// Resolve the spool path from the environment: [`ENV_LOG_PATH`] when set
/// to a non-blank value, otherwise `$HOME/.local/share/spawn-rsi/`
/// [`DEFAULT_FILE_NAME`]. Returns `None` only when neither the variable nor
/// `HOME` is available.
///
/// This is the spool's own process-bootstrap boundary: both serving binaries
/// call [`install_default`] from the first line of `main`, before their
/// typed config layers run; the alerts condition reads the same variable at
/// the CLI settings boundary via `crate::config::env_value`.
#[must_use]
#[allow(clippy::disallowed_methods)]
pub fn resolve_log_path() -> Option<PathBuf> {
    resolve_log_path_with(
        |name| std::env::var(name).ok(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Injectable path resolution so the env/HOME rules are testable without
/// mutating process environment.
fn resolve_log_path_with(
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
}

/// Set the route attributed to panics on the current thread. Pass `None`
/// to clear. Serve sets this at each request boundary.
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

static PANIC_HOOK_INSTALLED: Once = Once::new();

/// Install the process-wide panic hook that records each panic's message
/// and site into the current thread's [`LAST_PANIC`] slot before chaining
/// to the previous hook (the standard stderr printer). Idempotent: only
/// the first call installs.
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
            previous(info);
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

/// Install the default sink (from [`resolve_log_path`], if a path resolves)
/// and the panic hook. The serving binaries call this once at startup,
/// before they accept requests.
pub fn install_default() {
    install_panic_hook();
    if let Some(path) = resolve_log_path() {
        install(Spool::new(path));
    }
}

/// Capture a handled HTTP error response. Values below `500` are ignored.
/// Builds the redacted record and appends it to the installed sink; any
/// sink/I/O failure is swallowed. This function never panics.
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
pub fn capture_panic(service: Service, route: &str, payload: &(dyn std::any::Any + Send)) {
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
    capture_http(service, route, 500, &summary);
}

fn append_to_sink(record: &ServerErrorRecord) {
    let slot = sink_slot();
    let guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(spool) = guard.as_ref() {
        let _ = spool.append(record);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::redact::REDACTED;

    /// Serializes every test that touches the process-global sink or the
    /// global panic hook's TLS observations.
    static GLOBAL_LOCK: Mutex<()> = Mutex::new(());

    /// A unique spool path under the process temp directory, removed along
    /// with its rotation backup when the guard drops.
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
    }

    #[test]
    fn resolve_log_path_prefers_env_then_home_default() {
        let path = resolve_log_path_with(
            |_| Some("/custom/spool.jsonl".to_owned()),
            Some(Path::new("/home/alice").as_os_str()),
        );
        assert_eq!(path, Some(PathBuf::from("/custom/spool.jsonl")));

        let blank = resolve_log_path_with(
            |_| Some("   ".to_owned()),
            Some(Path::new("/home/alice").as_os_str()),
        );
        assert_eq!(
            blank,
            Some(PathBuf::from(
                "/home/alice/.local/share/spawn-rsi/server-errors.jsonl"
            ))
        );

        let no_home = resolve_log_path_with(|_| None, None);
        assert_eq!(no_home, None);
    }

    #[test]
    fn capture_http_writes_only_installed_sink_and_ignores_below_500() {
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
        capture_panic(Service::SpawnServe, "/api/panic-route", &*payload);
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
        let raw = fs::read_to_string(tmp.path()).unwrap();
        assert!(!raw.contains("hunter2secret"));
    }

    #[test]
    fn current_route_thread_local_defaults_to_none_and_round_trips() {
        set_current_route(Some("/api/x"));
        assert_eq!(current_route().as_deref(), Some("/api/x"));
        set_current_route(None);
        assert_eq!(current_route(), None);
    }
}
