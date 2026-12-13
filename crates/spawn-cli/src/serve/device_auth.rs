//! Persistent per-device authentication (`sd1.<device_id>.<secret>`),
//! long-lived `HttpOnly` browser cookies, CSRF origin enforcement for
//! cookie-backed mutations, and `/api/auth/*` lifecycle endpoints.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(test)]
use spawn_postgres::sanitize_user_agent;
use spawn_postgres::{
    CreateDeviceTokenParams, DeviceTokenError, DeviceTokenRecord, DeviceTokenRole,
};
use tiny_http::{Header, Method, Request, Response};

use super::auth_token::{
    AuthPrincipal, hash_device_token, is_device_token_format, mint_device_token,
};
use super::{
    BAD_REQUEST, Shared, authorize_mutation_request, checkout_human, header, is_json,
    json_response, not_allowed, presented_token, read_body, refuse_readonly_mutation,
};

/// Browser `HttpOnly` cookie holding the active persistent `sd1.` credential.
pub(super) const DEVICE_COOKIE_NAME: &str = "spawn_device_token";

/// Cookie persistence lifetime (10 years in seconds) so iOS/iPadOS/desktop browsers survive reloads.
pub(super) const DEVICE_COOKIE_MAX_AGE_SECS: u64 = 315_360_000;

pub(super) const VERIFY_CACHE_TTL: Duration = Duration::from_secs(5);
const VERIFY_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Clone)]
struct CachedDeviceLookup {
    record: DeviceTokenRecord,
    cached_at: Instant,
}

/// The cache's entries and its generation, under one lock.
struct CacheState {
    entries: HashMap<String, CachedDeviceLookup>,
    generation: u64,
}

/// The cache's generation as a verification read it before it asked the
/// store ([`DeviceAuthCache::generation`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Generation(u64);

/// Short-lived positive verification cache keyed by SHA-256 token hash.
/// Never caches failed/revoked lookups; emptied on any device mutation this
/// process makes. A device revoked by another process (the CLI, a second
/// server) is not, so what must not outlive a revocation asks the store
/// itself ([`DeviceLookup::Authoritative`]).
///
/// A verification that began before the store spoke against a device does
/// not put it back. The cache counts, as its generation, every time
/// something is taken out of it on the store's word: a token the store
/// refused ([`DeviceAuthCache::refuse`]) and every device change
/// ([`DeviceAuthCache::invalidate_all`]). A verification reads the
/// generation before it asks the store and caches its answer only if the
/// generation is still that one ([`DeviceAuthCache::put_if_current`]): an
/// answer read before a revocation and returned after it is used for its
/// own request and kept for no other.
pub(super) struct DeviceAuthCache {
    state: Mutex<CacheState>,
}

impl DeviceAuthCache {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(CacheState {
                entries: HashMap::new(),
                generation: 0,
            }),
        }
    }

    pub(super) fn get(&self, token_hash: &str) -> Option<DeviceTokenRecord> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = guard.entries.get(token_hash)?;
        if entry.cached_at.elapsed() >= VERIFY_CACHE_TTL {
            guard.entries.remove(token_hash);
            return None;
        }
        Some(entry.record.clone())
    }

    /// The generation now: read before the store is asked.
    pub(super) fn generation(&self) -> Generation {
        Generation(
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .generation,
        )
    }

    /// Cache the store's answer for `token_hash`, read by a verification
    /// that began at `started`, unless something was taken out on the
    /// store's word since (struct doc).
    pub(super) fn put_if_current(
        &self,
        token_hash: String,
        record: DeviceTokenRecord,
        started: Generation,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if Generation(guard.generation) != started {
            return;
        }
        let entries = &mut guard.entries;
        if entries.len() >= VERIFY_CACHE_MAX_ENTRIES {
            entries.retain(|_, v| v.cached_at.elapsed() < VERIFY_CACHE_TTL);
            if entries.len() >= VERIFY_CACHE_MAX_ENTRIES
                && let Some(oldest_key) = entries
                    .iter()
                    .min_by_key(|(_, v)| v.cached_at)
                    .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest_key);
            }
        }
        entries.insert(
            token_hash,
            CachedDeviceLookup {
                record,
                cached_at: Instant::now(),
            },
        );
    }

    /// The store refused `token_hash`: its entry goes, and no verification
    /// already under way caches an answer.
    pub(super) fn refuse(&self, token_hash: &str) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.entries.remove(token_hash);
        guard.generation += 1;
    }

    /// A device changed (made, renamed, revoked, seen with a new browser):
    /// every entry goes, and no verification already under way caches an
    /// answer.
    pub(super) fn invalidate_all(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.entries.clear();
        guard.generation += 1;
    }
}

/// Where a device credential's verification comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeviceLookup {
    /// The process's own cache when it holds the token, else the store: an
    /// ordinary request, over once it is answered.
    Cached,
    /// The store itself, whatever the cache holds: a stream, which goes on
    /// receiving events long after the request that opened it.
    Authoritative,
}

/// What a device credential's verification found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeviceVerdict {
    /// An active device holds the token.
    Active(AuthPrincipal),
    /// No active device holds it: never bound, or revoked.
    Rejected,
    /// The store did not answer, so nothing is known about the token.
    Unavailable,
}

/// In-memory test double for persistent device token storage (allows full HTTP
/// integration coverage in `serve.rs` without requiring a live PostgreSQL instance).
#[cfg(test)]
pub(super) struct TestDeviceStore {
    rows: Mutex<Vec<(String, DeviceTokenRecord)>>,
    /// A test's hold on the next verification ([`TestDeviceStore::hold_next_verify`]).
    held: Mutex<Option<Hold>>,
}

/// One verification held between reading its answer and returning it.
#[cfg(test)]
struct Hold {
    read: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl TestDeviceStore {
    pub(super) fn new() -> Self {
        Self {
            rows: Mutex::new(Vec::new()),
            held: Mutex::new(None),
        }
    }

    /// Hold the next verification after it has read its answer: the first
    /// end receives once it has, and it returns that answer only when the
    /// second is sent to (or dropped). As a store's answer on its way back
    /// while something else happens to the device.
    pub(super) fn hold_next_verify(
        &self,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (read, was_read) = std::sync::mpsc::sync_channel(1);
        let (let_go, release) = std::sync::mpsc::sync_channel(1);
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Some(Hold { read, release });
        (was_read, let_go)
    }

    fn now_ms() -> i64 {
        super::auth_token::current_epoch_ms().unwrap_or(1_700_000_000_000)
    }

    fn verify(&self, hash_hex: &str) -> Option<DeviceTokenRecord> {
        let answer = {
            let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
            rows.iter_mut()
                .find(|(h, rec)| h == hash_hex && rec.revoked_at_ms.is_none())
                .map(|(_, rec)| {
                    rec.last_seen_at_ms = Self::now_ms();
                    rec.clone()
                })
        };
        let held = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hold) = held {
            let _ = hold.read.send(());
            let _ = hold.release.recv();
        }
        answer
    }

    fn create(
        &self,
        params: &CreateDeviceTokenParams<'_>,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        spawn_postgres::validate_device_id(params.id).map_err(DeviceTokenError::Invalid)?;
        let label = spawn_postgres::validate_device_label(params.label)
            .map_err(DeviceTokenError::Invalid)?;
        spawn_postgres::validate_token_hash(params.token_hash)
            .map_err(DeviceTokenError::Invalid)?;
        let now = Self::now_ms();
        let rec = DeviceTokenRecord {
            id: params.id.to_string(),
            label,
            role: params.role,
            user_agent: sanitize_user_agent(params.user_agent),
            created_at_ms: now,
            last_seen_at_ms: now,
            revoked_at_ms: None,
        };
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        rows.push((params.token_hash.to_string(), rec.clone()));
        Ok(rec)
    }

    fn list(&self, include_revoked: bool) -> Vec<DeviceTokenRecord> {
        let rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<DeviceTokenRecord> = rows
            .iter()
            .filter(|(_, r)| include_revoked || r.revoked_at_ms.is_none())
            .map(|(_, r)| r.clone())
            .collect();
        out.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        out
    }

    fn touch_ua(&self, id: &str, ua: Option<&str>) -> Result<DeviceTokenRecord, DeviceTokenError> {
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, rec) in rows.iter_mut() {
            if rec.id == id && rec.revoked_at_ms.is_none() {
                if let Some(clean) = sanitize_user_agent(ua) {
                    rec.user_agent = Some(clean);
                }
                rec.last_seen_at_ms = Self::now_ms();
                return Ok(rec.clone());
            }
        }
        Err(DeviceTokenError::NotFound(format!(
            "active device {id:?} not found"
        )))
    }

    fn rename(&self, id: &str, label: &str) -> Result<DeviceTokenRecord, DeviceTokenError> {
        let clean =
            spawn_postgres::validate_device_label(label).map_err(DeviceTokenError::Invalid)?;
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, rec) in rows.iter_mut() {
            if rec.id == id && rec.revoked_at_ms.is_none() {
                rec.label = clean;
                return Ok(rec.clone());
            }
        }
        Err(DeviceTokenError::NotFound(format!(
            "active device {id:?} not found"
        )))
    }

    /// Revoke in the store alone, as another process would: the server's
    /// own revoke ([`store_revoke_device`]) also clears its cache.
    pub(super) fn revoke(&self, id: &str) -> Result<DeviceTokenRecord, DeviceTokenError> {
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, rec) in rows.iter_mut() {
            if rec.id == id {
                rec.revoked_at_ms.get_or_insert_with(Self::now_ms);
                return Ok(rec.clone());
            }
        }
        Err(DeviceTokenError::NotFound(format!(
            "device {id:?} not found"
        )))
    }
}

/// Extracts `spawn_device_token` from all `Cookie` request headers.
pub(super) fn extract_device_cookie(request: &Request) -> Option<&str> {
    for hdr in request.headers() {
        if !hdr.field.equiv("Cookie") {
            continue;
        }
        for pair in hdr.value.as_str().split(';') {
            let trimmed = pair.trim();
            let Some((name, raw_val)) = trimmed.split_once('=') else {
                continue;
            };
            if name.trim() == DEVICE_COOKIE_NAME {
                let val = raw_val.trim();
                let unquoted = val
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(val);
                if !unquoted.is_empty() {
                    return Some(unquoted);
                }
            }
        }
    }
    None
}

/// Whether a request is handled as one that came over HTTPS: its device
/// cookie is `Secure`, and only an `https://` origin is its own page's.
///
/// `spawn serve` speaks plain HTTP, so only a TLS proxy in front of it knows
/// the scheme, and says it in `X-Forwarded-Proto` or `Forwarded` (RFC 7239).
/// A client can send those headers too. The proxy must therefore replace
/// them, or strip the client's before it adds its own (docs/api.md,
/// "Behind a TLS proxy"); and because one that only appends would leave the
/// client's text in front of its own, the headers are read to fail closed:
/// a request is plain HTTP only when nothing in them says otherwise.
///
/// - Neither header: plain HTTP (no proxy says anything).
/// - `X-Forwarded-Proto`, every line and every comma-separated value: each
///   must be exactly `http` (in any case). One that is empty or anything
///   else (`https`, `wss`, a typo) makes the request HTTPS.
/// - `Forwarded`, every line ([`forwarded_is_plain_http`]): each must be
///   well formed in every element and every parameter, whatever its name
///   ([`forwarded_pair`]), no element may name a parameter twice (in any
///   case), every `for`, `by` and `host` must hold a value RFC 7239 allows
///   ([`forwarded_value_is_valid`]), and each `proto` it carries must be
///   exactly `http`. A parameter that is no `name=value` (no `=`, an empty
///   or impossible name or value, an empty element or `;` segment, a
///   quoted-string left open or followed by more), a parameter named twice
///   in one element, a `for`/`by` that is no node or a `host` that is no
///   host, or a `proto` of any other scheme, makes the request HTTPS. A
///   quoted-string left open would otherwise swallow what a proxy appended
///   after it (`for="x` and then `, proto=https`), and a line that is not
///   what RFC 7239 writes is not one to take a scheme from.
pub(super) fn is_https_request(request: &Request) -> bool {
    request.headers().iter().any(|hdr| {
        let value = hdr.value.as_str();
        if hdr.field.equiv("X-Forwarded-Proto") {
            !value
                .split(',')
                .all(|scheme| scheme.trim().eq_ignore_ascii_case("http"))
        } else if hdr.field.equiv("Forwarded") {
            !forwarded_is_plain_http(value)
        } else {
            false
        }
    })
}

/// Whether one `Forwarded` header line (RFC 7239: comma-separated elements,
/// one per proxy, each a semicolon-separated list of `name=value` pairs)
/// says nothing but plain HTTP: every element of it does
/// ([`forwarded_element_is_plain_http`]). A separator inside a
/// quoted-string (`for="[2001:db8::1]:4711"`, or text made to look like a
/// parameter) separates nothing. A well-formed line that names no `proto`
/// at all says nothing about the scheme; an empty line, element or pair is
/// not well formed.
fn forwarded_is_plain_http(value: &str) -> bool {
    split_outside_quotes(value, ',')
        .is_some_and(|elements| elements.into_iter().all(forwarded_element_is_plain_http))
}

/// Whether one `Forwarded` element says nothing but plain HTTP: every pair
/// of it is well formed ([`forwarded_pair`]), whatever its name; no name
/// comes twice, in any case (RFC 7239 §4: which of the two a proxy meant
/// cannot be told); each standardized value is one RFC 7239 allows
/// ([`forwarded_value_is_valid`]); and its `proto`, if any, is `http`. The
/// parameter's name and the scheme are case-insensitive, and the scheme
/// may be a quoted-string.
fn forwarded_element_is_plain_http(element: &str) -> bool {
    let Some(pairs) = split_outside_quotes(element, ';') else {
        return false;
    };
    let mut names: Vec<String> = Vec::with_capacity(pairs.len());
    pairs.into_iter().all(|pair| {
        forwarded_pair(pair).is_some_and(|(name, value)| {
            let name = name.to_ascii_lowercase();
            let plain = !names.contains(&name)
                && forwarded_value_is_valid(&name, &value)
                && (name != "proto" || value.eq_ignore_ascii_case("http"));
            names.push(name);
            plain
        })
    })
}

/// Whether `value` is one RFC 7239 allows for the parameter `name` (in
/// lower case): a node for `for` and `by` (§§5.1, 5.2,
/// [`is_forwarded_node`]), a host for `host` (§5.3,
/// [`is_forwarded_host`]). `proto` is read for its scheme alone, and a
/// parameter RFC 7239 does not standardize takes any value.
fn forwarded_value_is_valid(name: &str, value: &str) -> bool {
    match name {
        "for" | "by" => is_forwarded_node(value),
        "host" => is_forwarded_host(value),
        _ => true,
    }
}

/// `text` cut where its port would begin: after the closing `]` of one
/// that opens with `[`, else at its first `:`. The second part is empty
/// or begins with what follows.
fn split_port(text: &str) -> (&str, &str) {
    let at = match text.find(']') {
        Some(end) if text.starts_with('[') => end + 1,
        _ => text.find(':').unwrap_or(text.len()),
    };
    text.split_at(at)
}

/// For `text` in `[` and `]`, whether what is inside is an IPv6 address;
/// None for any other `text`.
fn bracketed_ipv6(text: &str) -> Option<bool> {
    text.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .map(|inner| inner.parse::<Ipv6Addr>().is_ok())
}

/// RFC 7239 §6 `node = nodename [ ":" node-port ]`: the nodename an IPv4
/// address, an IPv6 address in `[` and `]`, `unknown` or an obfuscated
/// identifier (`_` and then letters, digits, `.`, `_`, `-`); the port a
/// number of at most five digits that fits 16 bits, or an obfuscated one.
fn is_forwarded_node(node: &str) -> bool {
    let (nodename, port) = split_port(node);
    let nodename_ok = bracketed_ipv6(nodename).unwrap_or_else(|| {
        nodename.parse::<Ipv4Addr>().is_ok()
            || nodename.eq_ignore_ascii_case("unknown")
            || is_obfuscated(nodename)
    });
    nodename_ok
        && (port.is_empty()
            || port
                .strip_prefix(':')
                .is_some_and(|port| is_port(port) || is_obfuscated(port)))
}

/// RFC 7239 §5.3, the `Host` syntax (RFC 7230 §5.4): `uri-host [ ":" port ]`,
/// the host an IPv6 address in `[` and `]` or a registered name (RFC 3986:
/// letters, digits, ``-._~!$&'()*+,;=`` and `%` with two hex digits), not
/// empty; the port as [`is_port`] reads it.
fn is_forwarded_host(host: &str) -> bool {
    let (uri_host, port) = split_port(host);
    bracketed_ipv6(uri_host).unwrap_or_else(|| is_reg_name(uri_host))
        && (port.is_empty() || port.strip_prefix(':').is_some_and(is_port))
}

/// `_` and then at least one letter, digit, `.`, `_` or `-` (RFC 7239 §6.3).
fn is_obfuscated(text: &str) -> bool {
    text.strip_prefix('_').is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    })
}

/// One to five digits whose number fits a port (at most 65535).
fn is_port(text: &str) -> bool {
    (1..=5).contains(&text.len())
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && text.parse::<u16>().is_ok()
}

/// A registered name (RFC 3986 `reg-name`), not empty: unreserved
/// characters, sub-delims and percent-encoded octets.
fn is_reg_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' if bytes
                .get(at + 1..at + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)) =>
            {
                at += 3;
            }
            byte if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&byte) => {
                at += 1;
            }
            _ => return false,
        }
    }
    !bytes.is_empty()
}

/// `text` cut at each `separator` that is outside a quoted-string (`"` to
/// `"`, a backslash inside taking the next character as it is). None when
/// a quoted-string is left open at the end, or a backslash inside one takes
/// nothing: what would have followed cannot be told from its contents.
fn split_outside_quotes(text: &str, separator: char) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (at, ch) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if ch == separator && !quoted {
            parts.push(&text[start..at]);
            start = at + separator.len_utf8();
        }
    }
    if quoted || escaped {
        return None;
    }
    parts.push(&text[start..]);
    Some(parts)
}

/// One parameter of a `Forwarded` element as RFC 7239 writes it, its name
/// and its value: `token "=" ( token / quoted-string )`, with nothing
/// before, between or after them but the blanks around the whole pair. The
/// value of a quoted-string is its contents, each quoted-pair the character
/// it takes. None for anything else: no `=`, a name or a value that is
/// empty or holds a character a token cannot (a blank, `:`, `"`), a
/// quoted-string left open or followed by more.
fn forwarded_pair(pair: &str) -> Option<(&str, String)> {
    let (name, value) = pair.trim_matches([' ', '\t']).split_once('=')?;
    let value = match value.strip_prefix('"') {
        Some(opened) => quoted_string_contents(opened)?,
        None => Some(value)
            .filter(|token| is_http_token(token))?
            .to_string(),
    };
    (is_http_token(name) && !value.is_empty()).then_some((name, value))
}

/// Whether `text` is an HTTP token (RFC 7230 `1*tchar`): a letter, a digit
/// or one of ``!#$%&'*+-.^_`|~``, at least one.
fn is_http_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// The contents of a quoted-string (RFC 7230) whose opening quote was
/// taken off `opened`: up to its closing quote, which nothing may follow,
/// each quoted-pair the character it takes. None when it is left open, a
/// backslash takes nothing, something follows the closing quote, or it
/// holds a control character other than a tab.
fn quoted_string_contents(opened: &str) -> Option<String> {
    let text_char = |taken: &char| *taken == '\t' || !taken.is_control();
    let mut contents = String::with_capacity(opened.len());
    let mut chars = opened.chars();
    loop {
        match chars.next()? {
            '\\' => contents.push(chars.next().filter(text_char)?),
            '"' => return chars.next().is_none().then_some(contents),
            plain => contents.push(Some(plain).filter(text_char)?),
        }
    }
}

/// Builds an `HttpOnly; SameSite=Lax; Path=/` cookie header persisting the device token for 10 years.
pub(super) fn build_device_cookie_header(token: &str, secure: bool) -> Option<Header> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic() && b != b';') {
        return None;
    }
    let secure_attr = if secure { "; Secure" } else { "" };
    Header::from_bytes(
        "Set-Cookie",
        format!(
            "{DEVICE_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={DEVICE_COOKIE_MAX_AGE_SECS}{secure_attr}"
        ),
    )
    .ok()
}

/// Builds a clearing `Set-Cookie` header (`Max-Age=0`) for logout, revocation, or rejected cookie cleanup.
pub(super) fn build_clear_device_cookie_header(secure: bool) -> Header {
    let secure_attr = if secure { "; Secure" } else { "" };
    Header::from_bytes(
        "Set-Cookie",
        format!("{DEVICE_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0{secure_attr}"),
    )
    .expect("static clear-cookie header is valid")
}

fn split_host_and_port(authority: &str) -> Option<(&str, Option<u16>)> {
    let trimmed = authority.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\') || b.is_ascii_whitespace())
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &trimmed[..=close + 1];
        let after = &rest[close + 1..];
        if after.is_empty() {
            return Some((host, None));
        }
        let port = after.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    if let Some((host, port_raw)) = trimmed.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = port_raw.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    Some((trimmed, None))
}

/// Whether a cookie-backed request comes from this server's own page: the
/// CSRF check of every write a device cookie authorizes (a cookie is sent by
/// the browser on its own, whichever page asks).
pub(super) fn cookie_request_is_same_origin(request: &Request) -> bool {
    origin_names_host(
        header(request, "Host"),
        header(request, "Origin"),
        is_https_request(request),
    )
}

/// Whether `Origin` is present and names `Host`. A request handled as HTTPS
/// (`https_request`, [`is_https_request`]) is its own page's only from an
/// `https://` origin: an `http://` origin of the same host is a page anyone
/// on the network path can have written. A request with no scheme forwarded
/// at all takes either scheme, so a TLS proxy that forwards none (and a
/// `Host` without `:443`) still serves its own page.
pub(super) fn origin_names_host(
    host: Option<&str>,
    origin: Option<&str>,
    https_request: bool,
) -> bool {
    let (Some(host_raw), Some(origin_raw)) = (host, origin) else {
        return false;
    };
    let Some((host_name, host_port)) = split_host_and_port(host_raw) else {
        return false;
    };
    let origin_trimmed = origin_raw.trim();
    let (default_port, origin_auth) =
        if origin_trimmed.len() >= 8 && origin_trimmed[..8].eq_ignore_ascii_case("https://") {
            (443_u16, &origin_trimmed[8..])
        } else if !https_request
            && origin_trimmed.len() >= 7
            && origin_trimmed[..7].eq_ignore_ascii_case("http://")
        {
            (80_u16, &origin_trimmed[7..])
        } else {
            return false;
        };
    let Some((origin_name, origin_explicit_port)) = split_host_and_port(origin_auth) else {
        return false;
    };
    if !host_name.eq_ignore_ascii_case(origin_name) {
        return false;
    }
    let effective_origin_port = origin_explicit_port.unwrap_or(default_port);
    match host_port {
        Some(port) => port == effective_origin_port,
        None => effective_origin_port == default_port,
    }
}

/// Infers a readable default device label from an HTTP `User-Agent` header.
pub(super) fn infer_device_label(user_agent: Option<&str>) -> String {
    let Some(ua) = user_agent else {
        return "Web Browser".to_string();
    };
    let lower = ua.to_ascii_lowercase();
    let os = if lower.contains("ipad") {
        "iPad"
    } else if lower.contains("iphone") {
        "iPhone"
    } else if lower.contains("android") {
        "Android"
    } else if lower.contains("macintosh") || lower.contains("mac os x") {
        "macOS"
    } else if lower.contains("windows") {
        "Windows"
    } else if lower.contains("linux") {
        "Linux"
    } else {
        "Web"
    };
    let client = if lower.contains("edg/") || lower.contains("edgios/") || lower.contains("edga/") {
        "Edge"
    } else if lower.contains("opr/") || lower.contains("opera") {
        "Opera"
    } else if lower.contains("firefox/") || lower.contains("fxios/") {
        "Firefox"
    } else if lower.contains("chrome/") || lower.contains("crios/") {
        "Chrome"
    } else if lower.contains("safari/") {
        "Safari"
    } else if lower.contains("curl/") {
        "curl"
    } else if lower.contains("okhttp") || lower.contains("dart/") {
        "App"
    } else {
        return if os == "Web" {
            "Web Browser".to_string()
        } else {
            os.to_string()
        };
    };
    format!("{os} · {client}")
}

/// The store's own answer for a token hash: the active device holding it,
/// `Ok(None)` when none does, `Err` when the store did not answer.
fn store_verify_device(
    shared: &Shared,
    token_hash: &str,
) -> Result<Option<DeviceTokenRecord>, StoreUnavailable> {
    #[cfg(test)]
    if let Some(test_store) = &shared.test_devices {
        return Ok(test_store.verify(token_hash));
    }

    let Ok(Some(pools)) = &shared.pools else {
        return Err(StoreUnavailable);
    };
    let slot = pools
        .reader
        .checkout_verified()
        .map_err(|_| StoreUnavailable)?;
    slot.verify_device_token(token_hash).map_err(|err| {
        if matches!(
            err,
            spawn_core::port::StoreError::Backend(_) | spawn_core::port::StoreError::Unreachable(_)
        ) {
            slot.mark_broken();
        }
        StoreUnavailable
    })
}

/// The store gave no answer about a device token.
struct StoreUnavailable;

/// Verifies a `sd1.` device credential, from where `lookup` says. The store's
/// answer replaces whatever the cache held for the token: a device it finds
/// is cached, one it does not find is dropped from the cache, so a token the
/// store has refused once is not served from the cache afterwards, nor put
/// back by a verification that asked the store before the refusal
/// ([`DeviceAuthCache`]).
pub(super) fn verify_device_credential(
    raw_token: &str,
    shared: &Shared,
    via_cookie: bool,
    lookup: DeviceLookup,
) -> DeviceVerdict {
    if !is_device_token_format(raw_token) {
        return DeviceVerdict::Rejected;
    }
    let token_hash = hash_device_token(raw_token);
    let cached = match lookup {
        DeviceLookup::Cached => shared.device_cache.get(&token_hash),
        DeviceLookup::Authoritative => None,
    };
    let record = if let Some(record) = cached {
        record
    } else {
        // Read before the store is asked: an answer the store gave before
        // it refused this token to another request, or before a device
        // changed, is not cached.
        let started = shared.device_cache.generation();
        match store_verify_device(shared, &token_hash) {
            Ok(Some(record)) => {
                shared
                    .device_cache
                    .put_if_current(token_hash, record.clone(), started);
                record
            }
            Ok(None) => {
                shared.device_cache.refuse(&token_hash);
                return DeviceVerdict::Rejected;
            }
            Err(StoreUnavailable) => return DeviceVerdict::Unavailable,
        }
    };
    DeviceVerdict::Active(AuthPrincipal::from_device_record(&record, via_cookie))
}

/// Re-checks a device token's hash at WebSocket ticket redemption (issue #452 2A).
///
/// A ticket minted for a `sd1.` principal stores the credential's sha256 hash;
/// the ticket itself carries no credential, so redemption asks the store whether
/// that device is still active (not revoked). Returns `Ok(true)` when an active
/// device holds the hash, `Ok(false)` when none does, and `Err(())` when the
/// store did not answer: the attach path fails closed on `Err`.
pub(super) fn device_hash_still_active(shared: &Shared, token_hash: &str) -> Result<bool, ()> {
    match store_verify_device(shared, token_hash) {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(StoreUnavailable) => Err(()),
    }
}

fn no_store_json(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let cache = Header::from_bytes("Cache-Control", "no-store").expect("static header is valid");
    json_response(status, body).with_header(cache)
}

fn map_device_error(err: DeviceTokenError) -> (u16, String) {
    match err {
        DeviceTokenError::Invalid(msg) => (400, format!("{BAD_REQUEST}{msg}")),
        DeviceTokenError::NotFound(msg) => (404, msg),
        DeviceTokenError::Conflict(msg) => (409, msg),
        DeviceTokenError::Store(store_err) => (500, store_err.to_string()),
    }
}

fn with_device_human<T>(
    shared: &Shared,
    op: impl FnOnce(&spawn_postgres::PostgresStore) -> Result<T, DeviceTokenError>,
) -> Result<T, (u16, String)> {
    let conn = checkout_human(shared)?;
    match op(&conn) {
        Ok(val) => Ok(val),
        Err(err) => {
            if matches!(
                &err,
                DeviceTokenError::Store(
                    spawn_core::port::StoreError::Backend(_)
                        | spawn_core::port::StoreError::Unreachable(_)
                )
            ) {
                conn.mark_broken();
            }
            Err(map_device_error(err))
        }
    }
}

fn store_create_device(
    shared: &Shared,
    params: &CreateDeviceTokenParams<'_>,
) -> Result<DeviceTokenRecord, (u16, String)> {
    #[cfg(test)]
    if let Some(test_store) = &shared.test_devices {
        let rec = test_store.create(params).map_err(map_device_error)?;
        shared.device_cache.invalidate_all();
        return Ok(rec);
    }
    let rec = with_device_human(shared, |store| store.human_create_device_token(params))?;
    shared.device_cache.invalidate_all();
    Ok(rec)
}

fn store_list_devices(
    shared: &Shared,
    include_revoked: bool,
) -> Result<Vec<DeviceTokenRecord>, (u16, String)> {
    #[cfg(test)]
    if let Some(test_store) = &shared.test_devices {
        return Ok(test_store.list(include_revoked));
    }
    with_device_human(shared, |store| {
        store.human_list_device_tokens(include_revoked)
    })
}

fn store_touch_ua(
    shared: &Shared,
    id: &str,
    ua: Option<&str>,
) -> Result<DeviceTokenRecord, (u16, String)> {
    #[cfg(test)]
    if let Some(test_store) = &shared.test_devices {
        let rec = test_store.touch_ua(id, ua).map_err(map_device_error)?;
        shared.device_cache.invalidate_all();
        return Ok(rec);
    }
    let rec = with_device_human(shared, |store| store.human_touch_device_token_ua(id, ua))?;
    shared.device_cache.invalidate_all();
    Ok(rec)
}

fn store_rename_device(
    shared: &Shared,
    id: &str,
    label: &str,
) -> Result<DeviceTokenRecord, (u16, String)> {
    #[cfg(test)]
    if let Some(test_store) = &shared.test_devices {
        let rec = test_store.rename(id, label).map_err(map_device_error)?;
        shared.device_cache.invalidate_all();
        return Ok(rec);
    }
    let rec = with_device_human(shared, |store| store.human_rename_device_token(id, label))?;
    shared.device_cache.invalidate_all();
    Ok(rec)
}

fn store_revoke_device(shared: &Shared, id: &str) -> Result<DeviceTokenRecord, (u16, String)> {
    #[cfg(test)]
    if let Some(test_store) = &shared.test_devices {
        let rec = test_store.revoke(id).map_err(map_device_error)?;
        shared.device_cache.invalidate_all();
        return Ok(rec);
    }
    let rec = with_device_human(shared, |store| store.human_revoke_device_token(id))?;
    shared.device_cache.invalidate_all();
    Ok(rec)
}

/// Closed out-of-table `/api/auth/*` routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthRoute<'a> {
    Session,
    Bind,
    Logout,
    Devices,
    DeviceItem { id: &'a str },
    DeviceRevoke { id: &'a str },
}

pub(super) fn parse_auth_route(path: &str) -> Option<AuthRoute<'_>> {
    match path {
        "/api/auth/session" => Some(AuthRoute::Session),
        "/api/auth/device/bind" => Some(AuthRoute::Bind),
        "/api/auth/logout" => Some(AuthRoute::Logout),
        "/api/auth/devices" => Some(AuthRoute::Devices),
        _ => {
            let rest = path.strip_prefix("/api/auth/devices/")?;
            if let Some(id) = rest.strip_suffix("/revoke") {
                if !id.is_empty() && !id.contains('/') {
                    return Some(AuthRoute::DeviceRevoke { id });
                }
                return None;
            }
            if !rest.is_empty() && !rest.contains('/') {
                return Some(AuthRoute::DeviceItem { id: rest });
            }
            None
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BindDeviceBody {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    set_cookie: Option<bool>,
    #[serde(default)]
    mint_new: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogoutBody {
    #[serde(default)]
    revoke_current: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameDeviceBody {
    label: String,
}

fn parse_optional_json<T: for<'de> Deserialize<'de> + Default>(
    request: &mut Request,
    what: &str,
) -> Result<T, (u16, String)> {
    let ct = header(request, "Content-Type").map(str::to_string);
    if ct.is_some() && !is_json(ct.as_deref()) {
        return Err((
            415,
            format!("{what} expects Content-Type: application/json"),
        ));
    }
    let body = read_body(request)?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    if !is_json(ct.as_deref()) {
        return Err((
            415,
            format!("{what} expects Content-Type: application/json when sending a body"),
        ));
    }
    serde_json::from_slice(&body)
        .map_err(|err| (400, format!("{BAD_REQUEST}invalid {what} JSON: {err}")))
}

/// Handles `POST /api/auth/logout` cleanly even when unauthenticated/revoked so stale cookies always clear.
pub(super) fn handle_logout(
    mut request: Request,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|e| e.to_string());
    }
    let body: LogoutBody = match parse_optional_json(&mut request, "logout request") {
        Ok(b) => b,
        Err((status, msg)) => {
            return request
                .respond(no_store_json(status, &json!({ "error": msg })))
                .map_err(|e| e.to_string());
        }
    };
    let secure = is_https_request(&request);
    let clear_cookie = build_clear_device_cookie_header(secure);

    let revoke_requested = body.revoke_current.unwrap_or(false);
    let mut revoked = false;
    if revoke_requested
        && let Ok(principal) = super::access(&request, query, shared, DeviceLookup::Cached)
        && let Some(device_id) = principal.device_id()
    {
        if principal.is_cookie_auth() && !cookie_request_is_same_origin(&request) {
            return request
                .respond(no_store_json(
                    403,
                    &json!({ "error": "forbidden: cookie logout revoke requires same-origin" }),
                ))
                .map_err(|e| e.to_string());
        }
        if store_revoke_device(shared, device_id).is_ok() {
            revoked = true;
        }
    }
    let response = no_store_json(200, &json!({ "signed_out": true, "revoked": revoked }))
        .with_header(clear_cookie);
    request.respond(response).map_err(|e| e.to_string())
}

/// Handles `/api/auth/session`, `/api/auth/device/bind`, `/api/auth/devices`,
/// `PATCH /api/auth/devices/<id>`, and `POST /api/auth/devices/<id>/revoke`.
pub(super) fn respond_auth_route(
    request: Request,
    route: AuthRoute<'_>,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    match route {
        AuthRoute::Logout => handle_logout(request, query, shared),
        AuthRoute::Session => {
            if !matches!(request.method(), Method::Get | Method::Head) {
                return request
                    .respond(not_allowed("GET"))
                    .map_err(|e| e.to_string());
            }
            let device = match access {
                AuthPrincipal::DeviceOperator {
                    device_id, label, ..
                }
                | AuthPrincipal::DeviceViewer {
                    device_id, label, ..
                } => Some(json!({
                    "id": device_id,
                    "label": label,
                    "role": access.role_name(),
                })),
                _ => None,
            };
            let body = json!({
                "authenticated": true,
                "principal": access.principal_name(),
                "role": access.role_name(),
                "can_mutate": access.can_mutate(),
                "persistent": access.credential_expires_at_ms().is_none(),
                "expires_at_ms": access.credential_expires_at_ms(),
                "cookie_bound": access.is_cookie_auth(),
                "device": device,
            });
            request
                .respond(no_store_json(200, &body))
                .map_err(|e| e.to_string())
        }
        AuthRoute::Bind => handle_bind_device(request, query, access, shared),
        AuthRoute::Devices => {
            if !matches!(request.method(), Method::Get | Method::Head) {
                return request
                    .respond(not_allowed("GET"))
                    .map_err(|e| e.to_string());
            }
            if !access.can_mutate() {
                return refuse_readonly_mutation(request);
            }
            let include_revoked = match super::parse_agents_all_query(query) {
                Ok(v) => v,
                Err(msg) => {
                    return request
                        .respond(no_store_json(400, &json!({ "error": msg })))
                        .map_err(|e| e.to_string());
                }
            };
            match store_list_devices(shared, include_revoked) {
                Ok(devices) => {
                    let current_id = access.device_id();
                    let list: Vec<Value> = devices
                        .into_iter()
                        .map(|d| {
                            let is_current = current_id == Some(d.id.as_str());
                            let mut val = json!(d);
                            if let Some(obj) = val.as_object_mut() {
                                obj.insert("is_current".to_string(), json!(is_current));
                            }
                            val
                        })
                        .collect();
                    request
                        .respond(no_store_json(200, &json!({ "devices": list })))
                        .map_err(|e| e.to_string())
                }
                Err((status, msg)) => request
                    .respond(no_store_json(status, &json!({ "error": msg })))
                    .map_err(|e| e.to_string()),
            }
        }
        AuthRoute::DeviceItem { id } => handle_rename_device(request, id, access, shared),
        AuthRoute::DeviceRevoke { id } => handle_revoke_device(request, id, access, shared),
    }
}

fn handle_bind_device(
    mut request: Request,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|e| e.to_string());
    }
    if matches!(access, AuthPrincipal::ReadOnlyViewer { .. }) {
        return refuse_readonly_mutation(request);
    }
    if access.is_cookie_auth() && !cookie_request_is_same_origin(&request) {
        return request
            .respond(no_store_json(
                403,
                &json!({ "error": "forbidden: cookie-backed device bind requires same-origin" }),
            ))
            .map_err(|e| e.to_string());
    }
    if matches!(access, AuthPrincipal::LocalOwner)
        && let Err((status, msg)) =
            authorize_mutation_request(&request, access, shared, "device bind")
    {
        return request
            .respond(no_store_json(status, &json!({ "error": msg })))
            .map_err(|e| e.to_string());
    }

    let body: BindDeviceBody = match parse_optional_json(&mut request, "device bind") {
        Ok(b) => b,
        Err((status, msg)) => {
            return request
                .respond(no_store_json(status, &json!({ "error": msg })))
                .map_err(|e| e.to_string());
        }
    };

    // If caller already authenticated with a persistent `sd1.` device token and did NOT request minting a separate one,
    // bind that existing credential into the browser's HttpOnly cookie cleanly (works for both operator and viewer `sd1.` links!).
    if !body.mint_new.unwrap_or(false)
        && let Some(device_id) = access.device_id()
    {
        return bind_existing_device_cookie(request, query, &body, device_id, access, shared);
    }

    if !access.can_mutate() {
        return refuse_readonly_mutation(request);
    }

    mint_new_device_cookie(request, &body, shared)
}

/// The `Set-Cookie` header carrying `raw_token`, when the bind asked for the
/// cookie (`set_cookie` omitted or `true`) and the token fits one.
fn requested_device_cookie(
    request: &Request,
    body: &BindDeviceBody,
    raw_token: &str,
) -> Option<Header> {
    body.set_cookie
        .unwrap_or(true)
        .then(|| build_device_cookie_header(raw_token, is_https_request(request)))
        .flatten()
}

fn bind_existing_device_cookie(
    request: Request,
    query: &str,
    body: &BindDeviceBody,
    device_id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if let Some(requested_role) = body.role.as_deref()
        && DeviceTokenRole::parse(requested_role)
            .map(DeviceTokenRole::as_str)
            .ok()
            != Some(access.role_name())
    {
        return request
            .respond(no_store_json(
                403,
                &json!({ "error": "cannot change role when binding an existing device token" }),
            ))
            .map_err(|e| e.to_string());
    }
    let cookie = presented_token(&request, query)
        .or_else(|| extract_device_cookie(&request))
        .and_then(|raw| requested_device_cookie(&request, body, raw));
    let device = match store_touch_ua(shared, device_id, header(&request, "User-Agent")) {
        Ok(d) => d,
        Err((status, msg)) => {
            return request
                .respond(no_store_json(status, &json!({ "error": msg })))
                .map_err(|e| e.to_string());
        }
    };
    let resp = no_store_json(
        200,
        &json!({
            "device": device,
            "reused": true,
            "cookie_bound": cookie.is_some(),
        }),
    );
    request
        .respond(match cookie {
            Some(header) => resp.with_header(header),
            None => resp,
        })
        .map_err(|e| e.to_string())
}

fn mint_new_device_cookie(
    request: Request,
    body: &BindDeviceBody,
    shared: &Shared,
) -> Result<(), String> {
    let role = match body.role.as_deref() {
        Some(raw) => match DeviceTokenRole::parse(raw) {
            Ok(r) => r,
            Err(msg) => {
                return request
                    .respond(no_store_json(
                        400,
                        &json!({ "error": format!("{BAD_REQUEST}{msg}") }),
                    ))
                    .map_err(|e| e.to_string());
            }
        },
        None => DeviceTokenRole::Operator,
    };
    let ua_header = header(&request, "User-Agent").map(str::to_string);
    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || infer_device_label(ua_header.as_deref()),
            ToString::to_string,
        );

    let (device_id, raw_token, token_hash) = match mint_device_token() {
        Ok(parts) => parts,
        Err(msg) => {
            return request
                .respond(no_store_json(500, &json!({ "error": msg })))
                .map_err(|e| e.to_string());
        }
    };
    let record = match store_create_device(
        shared,
        &CreateDeviceTokenParams {
            id: &device_id,
            label: &label,
            role,
            token_hash: &token_hash,
            user_agent: ua_header.as_deref(),
        },
    ) {
        Ok(rec) => rec,
        Err((status, msg)) => {
            return request
                .respond(no_store_json(status, &json!({ "error": msg })))
                .map_err(|e| e.to_string());
        }
    };
    // The new secret leaves the server in one place only: the `HttpOnly`
    // cookie when one is bound (no script, log or proxy that reads the body
    // sees it), else, once, this body (a portable pairing credential).
    let cookie = requested_device_cookie(&request, body, &raw_token);
    let mut answer = json!({
        "device": record,
        "reused": false,
        "cookie_bound": cookie.is_some(),
    });
    let resp = if let Some(header) = cookie {
        no_store_json(201, &answer).with_header(header)
    } else {
        answer["token"] = json!(&*raw_token);
        no_store_json(201, &answer)
    };
    request.respond(resp).map_err(|e| e.to_string())
}

fn handle_rename_device(
    mut request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Patch {
        return request
            .respond(not_allowed("PATCH"))
            .map_err(|e| e.to_string());
    }
    if let Err((status, msg)) =
        authorize_mutation_request(&request, access, shared, "device rename")
    {
        return request
            .respond(no_store_json(status, &json!({ "error": msg })))
            .map_err(|e| e.to_string());
    }
    if !is_json(header(&request, "Content-Type")) {
        return request
            .respond(no_store_json(
                415,
                &json!({ "error": "device rename expects Content-Type: application/json" }),
            ))
            .map_err(|e| e.to_string());
    }
    let body = match read_body(&mut request) {
        Ok(b) => b,
        Err((status, msg)) => {
            return request
                .respond(no_store_json(status, &json!({ "error": msg })))
                .map_err(|e| e.to_string());
        }
    };
    let parsed: RenameDeviceBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return request
                .respond(no_store_json(
                    400,
                    &json!({ "error": format!("{BAD_REQUEST}invalid rename payload: {err}") }),
                ))
                .map_err(|e| e.to_string());
        }
    };
    match store_rename_device(shared, id, &parsed.label) {
        Ok(device) => request
            .respond(no_store_json(200, &json!({ "device": device })))
            .map_err(|e| e.to_string()),
        Err((status, msg)) => request
            .respond(no_store_json(status, &json!({ "error": msg })))
            .map_err(|e| e.to_string()),
    }
}

fn handle_revoke_device(
    mut request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|e| e.to_string());
    }
    if let Err((status, msg)) =
        authorize_mutation_request(&request, access, shared, "device revoke")
    {
        return request
            .respond(no_store_json(status, &json!({ "error": msg })))
            .map_err(|e| e.to_string());
    }
    let ct = header(&request, "Content-Type").map(str::to_string);
    if ct.is_some() && !is_json(ct.as_deref()) {
        return request
            .respond(no_store_json(
                415,
                &json!({ "error": "device revoke expects no body or Content-Type: application/json" }),
            ))
            .map_err(|e| e.to_string());
    }
    if let Err((status, msg)) = read_body(&mut request) {
        return request
            .respond(no_store_json(status, &json!({ "error": msg })))
            .map_err(|e| e.to_string());
    }
    match store_revoke_device(shared, id) {
        Ok(device) => {
            let mut resp = no_store_json(200, &json!({ "device": device }));
            if access.device_id() == Some(id) && access.is_cookie_auth() {
                resp =
                    resp.with_header(build_clear_device_cookie_header(is_https_request(&request)));
            }
            request.respond(resp).map_err(|e| e.to_string())
        }
        Err((status, msg)) => request
            .respond(no_store_json(status, &json!({ "error": msg })))
            .map_err(|e| e.to_string()),
    }
}

/// CLI entrypoint for `spawn serve device-token [--label <name>] [--role operator|viewer] [--json]`.
pub(super) fn device_token_cli(flags: &crate::Flags) -> Result<i32, String> {
    if let Some(unknown) = flags
        .names()
        .find(|&name| !matches!(name, "label" | "role" | "json"))
    {
        return Err(format!(
            "unknown flag --{unknown} for `spawn serve device-token`"
        ));
    }
    let role = match flags.get("role") {
        Some(raw) => DeviceTokenRole::parse(&raw)?,
        None => DeviceTokenRole::Operator,
    };
    let label = flags
        .get("label")
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| "CLI Device Token".to_string(), ToString::to_string);
    let url = crate::env_value("SPAWN_DATABASE_URL").ok_or_else(|| {
        "SPAWN_DATABASE_URL must be set to mint a persistent device token".to_string()
    })?;
    let store = spawn_postgres::PostgresStore::connect_with_options(
        &url,
        &crate::config::pg_connect_options(None),
    )
    .map_err(|err| format!("connect database for device-token: {err}"))?;
    let (device_id, raw_token, token_hash) = mint_device_token()?;
    let record = store
        .human_create_device_token(&CreateDeviceTokenParams {
            id: &device_id,
            label: &label,
            role,
            token_hash: &token_hash,
            user_agent: None,
        })
        .map_err(|err| format!("create device token: {err}"))?;
    if flags.switch("json") {
        let payload = json!({
            "device": record,
            "token": &*raw_token,
        });
        println!("{payload}");
    } else {
        println!("{}", &*raw_token);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::auth_token::mint_device_token;
    use super::super::transport::PeerTable;
    use super::{
        DEVICE_COOKIE_NAME, DeviceAuthCache, DeviceLookup, DeviceVerdict, Shared, TestDeviceStore,
        build_clear_device_cookie_header, build_device_cookie_header,
        cookie_request_is_same_origin, forwarded_is_plain_http, infer_device_label,
        is_https_request, origin_names_host, parse_auth_route, store_revoke_device,
        verify_device_credential,
    };
    use spawn_postgres::{CreateDeviceTokenParams, DeviceTokenRecord, DeviceTokenRole};
    use tiny_http::{Header, Request};

    #[test]
    fn origin_scheme_matching_handles_http_https_and_rejects_cross_origin() {
        // Not known to be HTTPS (plain HTTP, or a TLS proxy forwarding no scheme).
        assert!(origin_names_host(
            Some("127.0.0.1:8787"),
            Some("http://127.0.0.1:8787"),
            false
        ));
        for https_request in [false, true] {
            assert!(origin_names_host(
                Some("spawn.example.com"),
                Some("https://spawn.example.com"),
                https_request
            ));
            assert!(origin_names_host(
                Some("spawn.example.com:443"),
                Some("https://spawn.example.com"),
                https_request
            ));
            assert!(origin_names_host(
                Some("spawn.example.com"),
                Some("https://spawn.example.com:443"),
                https_request
            ));
            assert!(!origin_names_host(
                Some("spawn.example.com"),
                Some("https://evil.example.com"),
                https_request
            ));
            assert!(!origin_names_host(
                Some("127.0.0.1:8787"),
                Some("https://127.0.0.1:9999"),
                https_request
            ));
            assert!(!origin_names_host(
                Some("127.0.0.1:8787"),
                None,
                https_request
            ));
            assert!(!origin_names_host(
                None,
                Some("https://spawn.example.com"),
                https_request
            ));
        }
    }

    /// S5: over HTTPS only an `https://` origin is the server's own page.
    #[test]
    fn an_https_request_refuses_an_http_origin_of_the_same_host() {
        for (host, origin) in [
            ("spawn.example.com", "http://spawn.example.com"),
            ("spawn.example.com", "HTTP://spawn.example.com"),
            ("spawn.example.com:80", "http://spawn.example.com"),
            ("spawn.example.com:80", "http://spawn.example.com:80"),
            ("spawn.example.com:443", "http://spawn.example.com:443"),
            ("127.0.0.1:8787", "http://127.0.0.1:8787"),
        ] {
            assert!(
                !origin_names_host(Some(host), Some(origin), true),
                "{origin} for {host} over HTTPS"
            );
        }
        // The same pairs, not known to be HTTPS: the two with matching ports pass.
        assert!(origin_names_host(
            Some("spawn.example.com"),
            Some("http://spawn.example.com"),
            false
        ));
        assert!(origin_names_host(
            Some("127.0.0.1:8787"),
            Some("http://127.0.0.1:8787"),
            false
        ));
        // Neither scheme: never.
        for https_request in [false, true] {
            assert!(!origin_names_host(
                Some("spawn.example.com"),
                Some("ftp://spawn.example.com"),
                https_request
            ));
            assert!(!origin_names_host(
                Some("spawn.example.com"),
                Some("null"),
                https_request
            ));
        }
    }

    /// RFC 7239: `Forwarded` is a comma-separated list of elements, one per
    /// proxy, each a semicolon-separated list of `name=value` pairs whose
    /// value is a token or a quoted-string. A line is plain HTTP only when
    /// it is well formed and every `proto` in it is `http`.
    #[test]
    fn forwarded_https_is_read_from_quoted_and_chained_forms() {
        for plain in [
            "for=1.2.3.4",
            "proto=http",
            "Proto=HTTP",
            r#"proto="http""#,
            r#"PROTO="Http""#,
            "proto=http, proto=http",
            "for=1.2.3.4;proto=http;by=203.0.113.43",
            // Blanks around a pair are no part of it.
            " for=1.2.3.4 ; proto=http ",
            "for=192.0.2.43, for=198.51.100.17;by=203.0.113.60;proto=http;host=example.com",
            // Another parameter's name only looks like it.
            "xproto=https",
            "proto-x=https",
            // Text inside a closed quoted-string is no parameter.
            r#"ext="a;proto=https""#,
            r#"ext="a, proto=https""#,
            r#"ext="\";proto=https""#,
            r#"for="[2001:db8:cafe::17]:4711";proto=http"#,
            // A quoted-pair is the character it takes.
            r#"proto="h\ttp""#,
        ] {
            assert!(forwarded_is_plain_http(plain), "{plain:?} is plain HTTP");
        }
        for https in [
            "proto=https",
            "Proto=HTTPS",
            "PROTO=Https",
            "for=1.2.3.4;proto=https",
            r#"for=1.2.3.4;proto="https""#,
            r#"for=1.2.3.4; proto="HTTPS" ;by=203.0.113.43"#,
            // Chained: one element per proxy, HTTPS at any hop.
            r#"proto=http, proto="HTTPS""#,
            "for=1.2.3.4;proto=https, for=10.0.0.1;proto=http",
            "for=1.2.3.4;proto=http,for=10.0.0.1;PROTO=https",
            // A quoted-string before it holds separators and a quote.
            r#"for="[2001:db8:cafe::17]:4711";proto=https"#,
            r#"for="a;b,c";proto=https"#,
            r#"for="a\";b";proto="https""#,
            r#"proto="h\ttps""#,
            // Any scheme that is not `http`, known or not.
            "proto=httpsx",
            "proto=wss",
            "proto=ftp",
            "proto=h2",
            "proto=http;proto=gopher",
            // A `proto` with no value, or a malformed one.
            "proto=",
            "proto",
            "for=1.2.3.4;proto",
            r#"proto="""#,
            r#"proto="http"x"#,
            r#"proto=http"x""#,
            // A quoted-string left open: what follows it cannot be told from
            // its contents, a proxy's `proto=https` included.
            r#"for="unclosed, proto=https"#,
            r#"for="unclosed, proto=http"#,
            r#"for="unclosed"#,
            r#"for="unclosed;proto=http, for=10.0.0.1;proto=https"#,
            r#"proto="https"#,
            r#"proto="http"#,
            r#"proto="https\""#,
            r#"proto=https""#,
            // A backslash at the very end takes nothing.
            r#"for="dangling\"#,
            r#"for="a";by="dangling\"#,
        ] {
            assert!(!forwarded_is_plain_http(https), "{https:?} fails closed");
        }
    }

    /// Round 4: every parameter of every element is read as RFC 7239
    /// writes it, whatever its name, before any scheme is taken from the
    /// line. One that is no `token=token` or `token="quoted-string"` makes
    /// the line unreadable, and so not plain HTTP, even beside a
    /// `proto=http` and with nothing else saying HTTPS.
    #[test]
    fn a_malformed_forwarded_parameter_of_any_name_fails_closed() {
        for malformed in [
            // No `=`.
            "badparam",
            "badparam;proto=http",
            "for;proto=http",
            "proto=http;for",
            "for=1.2.3.4, by;proto=http",
            // An empty name or value.
            "for=;proto=http",
            "=x;proto=http",
            "=;proto=http",
            "=",
            r#"for="";proto=http"#,
            // Something after a quoted-string's closing quote.
            r#"for="a"b;proto=http"#,
            r#"for="a" b;proto=http"#,
            r#"for="a""b";proto=http"#,
            r#"for="a"=b;proto=http"#,
            // An empty element, or an empty `;` segment.
            "",
            " ",
            ";",
            "proto=http;",
            ";proto=http",
            "for=1.2.3.4;;proto=http",
            "for=1.2.3.4; ;proto=http",
            "proto=http,",
            ",proto=http",
            "proto=http,,proto=http",
            "proto=http, ,proto=http",
            // A character no token holds, in a name or in a bare value.
            "fo r=1.2.3.4;proto=http",
            "for=1.2 3.4;proto=http",
            "proto = http",
            "proto =http",
            "proto= http",
            "for=[2001:db8:cafe::17];proto=http",
            "for=192.0.2.43:47011;proto=http",
            "for=a@b;proto=http",
            "for=a/b;proto=http",
            "f(or)=x;proto=http",
            "for=x=y;proto=http",
            "for=a\\b;proto=http",
            "host=ex\u{e4}mple.com;proto=http",
            "for=1.2.3.4\u{7f};proto=http",
            // A control character inside a quoted-string, plain or taken
            // by a backslash.
            "for=\"a\u{1}b\";proto=http",
            "for=\"a\\\u{1}b\";proto=http",
        ] {
            assert!(
                !forwarded_is_plain_http(malformed),
                "{malformed:?} fails closed"
            );
            // A header's value is ASCII: the one case that is not never
            // gets as far as a request.
            assert!(
                !malformed.is_ascii()
                    || is_https_request(&request_with(&[("Forwarded", malformed)])),
                "{malformed:?} alone makes the request HTTPS"
            );
        }
        // Well formed, several parameters, every `proto` plain HTTP.
        for plain in [
            "for=192.0.2.60;proto=http;by=203.0.113.43",
            "for=192.0.2.60;proto=http;by=203.0.113.43;host=example.com",
            r#"for="[2001:db8:cafe::17]:4711";proto=http;by="[2001:db8::1]""#,
            r#"For="[2001:db8:cafe::17]";Proto="http";Host="example.com:8443""#,
            r#"for=192.0.2.43, for="[2001:db8:cafe::17]";proto=http"#,
            "for=_hidden, for=_SEVKISEK;proto=http",
            "for=unknown;proto=http;by=_proxy-1",
            "proto=http ; for=1.2.3.4 , by=10.0.0.1\t;\thost=example.com",
            "ext=\"tab\\\tand \\\"quote\\\"\";proto=http",
            "a!#$%&'*+-.^_`|~9=b!#$%&'*+-.^_`|~9;proto=http",
        ] {
            assert!(forwarded_is_plain_http(plain), "{plain:?} is plain HTTP");
            assert!(
                !is_https_request(&request_with(&[("Forwarded", plain)])),
                "{plain:?} is a plain HTTP request"
            );
        }
        // And the same lines saying HTTPS still say it.
        for https in [
            "for=192.0.2.60;proto=https;by=203.0.113.43",
            r#"for="[2001:db8:cafe::17]:4711";proto=https"#,
            r#"for=192.0.2.43, for="[2001:db8:cafe::17]";Proto="HTTPS""#,
        ] {
            assert!(!forwarded_is_plain_http(https), "{https:?} is HTTPS");
        }
    }

    /// Round 6: one element names each parameter at most once, in any
    /// case (RFC 7239 §4), and `for`, `by` and `host` hold only what RFC
    /// 7239 §§5-6 allows: a node (an IPv4 address, an IPv6 address in
    /// brackets, `unknown` or an obfuscated identifier, with an optional
    /// port or obfuscated port) and a host (`uri-host [":" port]`). A line
    /// that breaks either is not one to take plain HTTP from: the request
    /// is HTTPS.
    #[test]
    fn a_repeated_or_invalid_standard_forwarded_parameter_fails_closed() {
        for invalid in [
            // A parameter named twice in one element, in any case.
            "proto=http;proto=http",
            "proto=http;PROTO=http",
            r#"Proto=http;proto="http""#,
            "for=1.2.3.4;For=5.6.7.8;proto=http",
            "by=10.0.0.1;BY=10.0.0.2;proto=http",
            "host=example.com;Host=example.org;proto=http",
            "ext=a;EXT=b;proto=http",
            "for=1.2.3.4, proto=http;proto=http",
            // A `for` or `by` that is no node.
            r#"for="a b";proto=http"#,
            "for=a;proto=http",
            "for=example.com;proto=http",
            "by=localhost;proto=http",
            "for=_;proto=http",
            "for=_a~b;proto=http",
            "for=unknownx;proto=http",
            "for=256.1.1.1;proto=http",
            "for=1.2.3;proto=http",
            "for=01.2.3.4;proto=http",
            r#"for="[1.2.3.4]";proto=http"#,
            r#"for="[2001:db8::zz]";proto=http"#,
            r#"for="[2001:db8::1";proto=http"#,
            r#"for="2001:db8::1";proto=http"#,
            r#"for="[2001:db8::1]x";proto=http"#,
            // A port that is no port.
            r#"for="1.2.3.4:";proto=http"#,
            r#"for="1.2.3.4:65536";proto=http"#,
            r#"for="1.2.3.4:000080";proto=http"#,
            r#"for="1.2.3.4:8a";proto=http"#,
            r#"for="1.2.3.4:_";proto=http"#,
            r#"for="1.2.3.4:80:81";proto=http"#,
            r#"by="[2001:db8::1]:99999";proto=http"#,
            // A `host` that is no host.
            r#"host="exa mple.com";proto=http"#,
            r#"host="ex@mple.com";proto=http"#,
            r#"host="example.com:";proto=http"#,
            r#"host="example.com:http";proto=http"#,
            r#"host="example.com:70000";proto=http"#,
            r#"host=":80";proto=http"#,
            r#"host="[2001:db8::1";proto=http"#,
            r#"host="%zzexample.com";proto=http"#,
        ] {
            assert!(
                !forwarded_is_plain_http(invalid),
                "{invalid:?} fails closed"
            );
            assert!(
                is_https_request(&request_with(&[("Forwarded", invalid)])),
                "{invalid:?} makes the request HTTPS"
            );
        }
        for plain in [
            "for=192.0.2.43;by=203.0.113.43;host=example.com;proto=http",
            "for=unknown;by=UNKNOWN;proto=http",
            "for=_hidden;by=_SEVKISEK;proto=http",
            r#"for="_gazonk:_port";proto=http"#,
            r#"for="192.0.2.43:47011";proto=http"#,
            r#"for="192.0.2.43:0";by="203.0.113.43:65535";proto=http"#,
            r#"for="[2001:db8:cafe::17]:4711";by="[::1]";proto=http"#,
            r#"for="[::ffff:192.0.2.1]";proto=http"#,
            r#"host="example.com:8443";proto=http"#,
            r#"host="[2001:db8::1]:443";proto=http"#,
            "host=ex%41mple.com;proto=http",
            "host=127.0.0.1;proto=http",
            // The same name in two elements is two proxies' words.
            "proto=http, proto=http",
            "for=1.2.3.4;proto=http, for=5.6.7.8;proto=http",
        ] {
            assert!(forwarded_is_plain_http(plain), "{plain:?} is plain HTTP");
            assert!(
                !is_https_request(&request_with(&[("Forwarded", plain)])),
                "{plain:?} is a plain HTTP request"
            );
        }
    }

    fn request_with(headers: &[(&str, &str)]) -> Request {
        headers
            .iter()
            .fold(tiny_http::TestRequest::new(), |request, (name, value)| {
                request.with_header(
                    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("a test header"),
                )
            })
            .into()
    }

    /// Round 3: a request is plain HTTP with no scheme forwarded, or when
    /// every forwarded scheme, on every line of both headers, is `http`.
    /// Anything else, a line that cannot be read included, is HTTPS.
    #[test]
    fn https_requests_are_detected_from_every_forwarded_line() {
        for plain in [
            &[][..],
            &[("X-Forwarded-Proto", "http")],
            &[("X-Forwarded-Proto", "HTTP")],
            &[("X-Forwarded-Proto", "http, http")],
            &[("X-Forwarded-Proto", "http"), ("X-Forwarded-Proto", "Http")],
            &[("Forwarded", "for=1.2.3.4")],
            &[("Forwarded", "for=1.2.3.4;proto=http")],
            &[
                ("Forwarded", "for=1.2.3.4;proto=http"),
                ("Forwarded", r#"for=10.0.0.1;Proto="HTTP""#),
            ],
            &[
                ("X-Forwarded-Proto", "http"),
                ("Forwarded", "for=1.2.3.4;proto=http"),
            ],
        ] {
            assert!(
                !is_https_request(&request_with(plain)),
                "{plain:?} is plain HTTP"
            );
        }
        for https in [
            &[("X-Forwarded-Proto", "https")][..],
            &[("X-Forwarded-Proto", "HTTPS")],
            // Every value of a line, not the first alone.
            &[("X-Forwarded-Proto", "http, https")],
            &[("X-Forwarded-Proto", "https, http")],
            &[("X-Forwarded-Proto", "http,http,https")],
            // Every line, not the first alone.
            &[
                ("X-Forwarded-Proto", "http"),
                ("X-Forwarded-Proto", "https"),
            ],
            &[
                ("X-Forwarded-Proto", "https"),
                ("X-Forwarded-Proto", "http"),
            ],
            // An empty value, and schemes nobody knows.
            &[("X-Forwarded-Proto", "")],
            &[("X-Forwarded-Proto", "http,")],
            &[("X-Forwarded-Proto", ",http")],
            &[("X-Forwarded-Proto", "wss")],
            &[("X-Forwarded-Proto", "httpx")],
            &[("X-Forwarded-Proto", "on")],
            &[("Forwarded", r#"for=1.2.3.4;proto="https""#)],
            &[
                ("Forwarded", "for=1.2.3.4;proto=http"),
                ("Forwarded", r#"for=10.0.0.1;Proto="HTTPS""#),
            ],
            &[("Forwarded", "proto=gopher")],
            // What a client sends before a proxy appends its own: on the
            // same line, and on a line of its own.
            &[("Forwarded", r#"for="unclosed, proto=https"#)],
            &[
                ("Forwarded", r#"for="unclosed"#),
                ("Forwarded", "proto=https"),
            ],
            &[("Forwarded", r#"for="unclosed"#)],
            &[("Forwarded", r#"for="unclosed, proto=http"#)],
            &[("Forwarded", r#"for="dangling\"#)],
            &[
                ("Forwarded", "for=1.2.3.4;proto=http"),
                ("Forwarded", r#"by="dangling\"#),
            ],
            // The two headers disagree: either one saying HTTPS is enough.
            &[
                ("X-Forwarded-Proto", "http"),
                ("Forwarded", "for=1.2.3.4;proto=https"),
            ],
            &[
                ("X-Forwarded-Proto", "https"),
                ("Forwarded", "for=1.2.3.4;proto=http"),
            ],
            &[
                ("X-Forwarded-Proto", "http"),
                ("Forwarded", r#"for="unclosed"#),
            ],
        ] {
            assert!(
                is_https_request(&request_with(https)),
                "{https:?} fails closed"
            );
        }
    }

    /// Round 3: what follows from it. A client's unclosed quote in front of
    /// the proxy's `proto=https` no longer hides it: the device cookie is
    /// `Secure`, and a cookie-backed write from an `http://` page of the
    /// same host is not the server's own.
    #[test]
    fn a_hidden_https_marker_still_makes_the_cookie_secure_and_refuses_an_http_origin() {
        let token = "sd1.dev_0123456789abcdef.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        for forwarded in [
            &[("Forwarded", r#"for="unclosed, proto=https"#)][..],
            &[
                ("Forwarded", r#"for="unclosed"#),
                ("Forwarded", "proto=https"),
            ],
            &[
                ("Forwarded", r#"for="dangling\"#),
                ("Forwarded", "proto=https"),
            ],
            &[("X-Forwarded-Proto", "http, https")],
            &[
                ("X-Forwarded-Proto", "http"),
                ("X-Forwarded-Proto", "https"),
            ],
            &[("X-Forwarded-Proto", "wss")],
            // Round 4: a malformed parameter that is not `proto`, beside a
            // `proto=http` and with nothing else saying HTTPS.
            &[("Forwarded", "badparam;proto=http")],
            &[("Forwarded", "for;proto=http")],
            &[("Forwarded", "for=;proto=http")],
            &[("Forwarded", "=x;proto=http")],
            &[("Forwarded", r#"for="a"b;proto=http"#)],
            &[("Forwarded", "for=1.2.3.4;proto=http;")],
            &[("Forwarded", "for=1.2.3.4;;proto=http")],
            &[("Forwarded", "for=[2001:db8::1];proto=http")],
            &[
                ("Forwarded", "for=1.2.3.4;proto=http"),
                ("Forwarded", "badparam"),
            ],
            &[("X-Forwarded-Proto", "http"), ("Forwarded", "badparam")],
        ] {
            let from = |origin: &'static str| {
                let mut headers = vec![("Host", "spawn.example.com"), ("Origin", origin)];
                headers.extend_from_slice(forwarded);
                request_with(&headers)
            };
            let request = from("http://spawn.example.com");
            assert!(is_https_request(&request), "{forwarded:?}");
            let cookie = build_device_cookie_header(token, is_https_request(&request))
                .expect("a cookie header");
            assert!(cookie.value.as_str().ends_with("; Secure"), "{forwarded:?}");
            let cleared = build_clear_device_cookie_header(is_https_request(&request));
            assert!(
                cleared.value.as_str().ends_with("; Secure"),
                "{forwarded:?}"
            );
            assert!(
                !cookie_request_is_same_origin(&request),
                "an http:// origin over {forwarded:?}"
            );
            assert!(
                cookie_request_is_same_origin(&from("https://spawn.example.com")),
                "the https:// page over {forwarded:?}"
            );
            assert!(
                !cookie_request_is_same_origin(&from("https://evil.example.com")),
                "another site over {forwarded:?}"
            );
        }
        // With nothing forwarded the request is plain HTTP, as before: no
        // `Secure`, and the page's own http:// origin is its own.
        let plain = request_with(&[
            ("Host", "127.0.0.1:8787"),
            ("Origin", "http://127.0.0.1:8787"),
        ]);
        assert!(!is_https_request(&plain));
        let cookie = build_device_cookie_header(token, false).expect("a cookie header");
        assert!(!cookie.value.as_str().contains("Secure"));
        assert!(cookie_request_is_same_origin(&plain));
    }

    #[test]
    fn ua_inference_and_cookie_headers_work_cleanly() {
        assert_eq!(
            infer_device_label(Some(
                "Mozilla/5.0 (iPad; CPU OS 18_1 like Mac OS X) AppleWebKit/605.1.15 Safari/604.1"
            )),
            "iPad · Safari"
        );
        assert_eq!(
            infer_device_label(Some("Mozilla/5.0 (Macintosh; Intel Mac OS X) Chrome/131.0")),
            "macOS · Chrome"
        );
        assert_eq!(infer_device_label(None), "Web Browser");

        let hdr = build_device_cookie_header(
            "sd1.dev_0123456789abcdef.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            true,
        )
        .expect("cookie header");
        assert!(hdr.field.equiv("Set-Cookie"));
        let val = hdr.value.as_str();
        assert!(val.contains(DEVICE_COOKIE_NAME));
        assert!(val.contains("HttpOnly"));
        assert!(val.contains("SameSite=Lax"));
        assert!(val.contains("; Secure"));

        let clr = build_clear_device_cookie_header(false);
        assert!(clr.value.as_str().contains("Max-Age=0"));
        assert!(!clr.value.as_str().contains("; Secure"));
    }

    fn device(id: &str) -> DeviceTokenRecord {
        DeviceTokenRecord {
            id: id.to_string(),
            label: "Tablet".to_string(),
            role: DeviceTokenRole::Operator,
            user_agent: None,
            created_at_ms: 100,
            last_seen_at_ms: 100,
            revoked_at_ms: None,
        }
    }

    /// Round 3: an answer the store gave before it refused a token, or
    /// before a device changed, is not cached when it comes back afterwards.
    #[test]
    fn an_answer_read_before_a_refusal_or_a_device_change_is_not_cached() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let rec = device("dev_0123456789abcdef");
        let cache = DeviceAuthCache::new();
        // Nothing in between: cached.
        let started = cache.generation();
        cache.put_if_current(a.clone(), rec.clone(), started);
        assert_eq!(cache.get(&a), Some(rec.clone()));
        assert_eq!(cache.generation(), started, "caching counts for nothing");
        // The store refuses the token while a verification of it is under way.
        let started = cache.generation();
        cache.refuse(&a);
        assert_eq!(cache.get(&a), None, "the refused token's entry is gone");
        cache.put_if_current(a.clone(), rec.clone(), started);
        assert_eq!(cache.get(&a), None, "and is not put back");
        // Nor is any other token's read before the refusal: the answer may
        // be the same device's under another credential.
        cache.put_if_current(b.clone(), rec.clone(), started);
        assert_eq!(cache.get(&b), None);
        // A verification that begins after the refusal is cached again.
        cache.put_if_current(b.clone(), rec.clone(), cache.generation());
        assert_eq!(cache.get(&b), Some(rec.clone()));
        // A device change (a revocation by its id) while one is under way.
        let started = cache.generation();
        cache.invalidate_all();
        assert_eq!(cache.get(&b), None, "every entry is gone");
        cache.put_if_current(a.clone(), rec.clone(), started);
        cache.put_if_current(b.clone(), rec.clone(), started);
        assert_eq!((cache.get(&a), cache.get(&b)), (None, None));
        // One token's refusal leaves the others' entries.
        cache.put_if_current(a.clone(), rec.clone(), cache.generation());
        cache.put_if_current(b.clone(), rec.clone(), cache.generation());
        cache.refuse(&a);
        assert_eq!(cache.get(&a), None);
        assert_eq!(cache.get(&b), Some(rec));
    }

    /// A server's shared state over `devices`, with no listener behind it.
    fn shared_over(devices: &Arc<TestDeviceStore>) -> Shared {
        Shared {
            web: std::env::temp_dir(),
            token: Some("admin-secret".to_string()),
            port: None,
            hosts: Vec::new(),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            gateway_bridge: None,
            device_cache: Arc::new(DeviceAuthCache::new()),
            test_devices: Some(Arc::clone(devices)),
            subscriptions: super::super::subscriptions::Store::in_memory(),
            peers: Arc::new(PeerTable::new()),
        }
    }

    /// A device in `devices`: its token, its token's hash and its id.
    fn bound_device(devices: &TestDeviceStore) -> (String, String, String) {
        let (id, token, hash) = mint_device_token().expect("a token");
        devices
            .create(&CreateDeviceTokenParams {
                id: &id,
                label: "Tablet",
                role: DeviceTokenRole::Operator,
                token_hash: &hash,
                user_agent: None,
            })
            .expect("created");
        (token.to_string(), hash, id)
    }

    /// One verification of `token` from the cache, held by the store after
    /// it has read its answer (the device is active): `during` runs while
    /// the answer is on its way back. Returns what the held verification
    /// answered in the end.
    fn verify_around(
        shared: &Arc<Shared>,
        devices: &TestDeviceStore,
        token: &str,
        during: impl FnOnce(),
    ) -> DeviceVerdict {
        let (read, let_go) = devices.hold_next_verify();
        let held = {
            let (shared, token) = (Arc::clone(shared), token.to_string());
            std::thread::spawn(move || {
                verify_device_credential(&token, &shared, true, DeviceLookup::Cached)
            })
        };
        read.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the held verification read its answer");
        during();
        let_go.send(()).expect("let go");
        held.join().expect("the held verification ended")
    }

    /// Round 3: a verification that asked the store while the device was
    /// active and got its answer back only after the store had refused the
    /// same token to a stream (the device revoked by another process
    /// meanwhile) does not put the device back in the cache: the next
    /// ordinary request asks the store and is refused.
    #[test]
    fn a_lookup_that_overlaps_a_refusal_does_not_put_the_device_back() {
        let devices = Arc::new(TestDeviceStore::new());
        let shared = Arc::new(shared_over(&devices));
        let (token, hash, id) = bound_device(&devices);
        let stale = verify_around(&shared, &devices, &token, || {
            // Another process revokes it: this server's cache hears nothing.
            devices.revoke(&id).expect("revoked");
            // A stream opens: the store itself is asked, and refuses.
            assert_eq!(
                verify_device_credential(&token, &shared, true, DeviceLookup::Authoritative),
                DeviceVerdict::Rejected
            );
            assert_eq!(shared.device_cache.get(&hash), None);
        });
        assert!(
            matches!(stale, DeviceVerdict::Active(_)),
            "the request that asked before the revocation keeps its own answer"
        );
        assert_eq!(
            shared.device_cache.get(&hash),
            None,
            "but the cache does not hold the revoked device again"
        );
        for lookup in [DeviceLookup::Cached, DeviceLookup::Authoritative] {
            assert_eq!(
                verify_device_credential(&token, &shared, true, lookup),
                DeviceVerdict::Rejected,
                "{lookup:?}"
            );
        }
    }

    /// Round 3: the same for a revocation by the device's id that this
    /// server makes itself while the verification's answer is on its way.
    #[test]
    fn a_lookup_that_overlaps_a_revocation_does_not_put_the_device_back() {
        let devices = Arc::new(TestDeviceStore::new());
        let shared = Arc::new(shared_over(&devices));
        let (token, hash, id) = bound_device(&devices);
        let stale = verify_around(&shared, &devices, &token, || {
            store_revoke_device(&shared, &id).expect("revoked");
        });
        assert!(matches!(stale, DeviceVerdict::Active(_)));
        assert_eq!(shared.device_cache.get(&hash), None);
        assert_eq!(
            verify_device_credential(&token, &shared, false, DeviceLookup::Cached),
            DeviceVerdict::Rejected
        );
    }

    /// With nothing in between, a verification is cached and the next one
    /// does not ask the store (the control of the two tests above).
    #[test]
    fn a_lookup_nothing_overlaps_is_cached() {
        let devices = Arc::new(TestDeviceStore::new());
        let shared = Arc::new(shared_over(&devices));
        let (token, hash, id) = bound_device(&devices);
        let verdict = verify_around(&shared, &devices, &token, || {});
        assert!(matches!(verdict, DeviceVerdict::Active(_)));
        assert_eq!(
            shared.device_cache.get(&hash).map(|record| record.id),
            Some(id.clone())
        );
        // Revoked by another process: an ordinary request is still served
        // from the cache (for at most its 5 s), a stream is not.
        devices.revoke(&id).expect("revoked");
        assert!(matches!(
            verify_device_credential(&token, &shared, true, DeviceLookup::Cached),
            DeviceVerdict::Active(_)
        ));
        assert_eq!(
            verify_device_credential(&token, &shared, true, DeviceLookup::Authoritative),
            DeviceVerdict::Rejected
        );
        assert_eq!(
            verify_device_credential(&token, &shared, true, DeviceLookup::Cached),
            DeviceVerdict::Rejected,
            "the refusal took it out of the cache"
        );
    }

    #[test]
    fn cache_eviction_invalidation_and_route_matching() {
        let cache = DeviceAuthCache::new();
        let rec = device("dev_0123456789abcdef");
        cache.put_if_current("a".repeat(64), rec.clone(), cache.generation());
        assert_eq!(cache.get(&"a".repeat(64)), Some(rec.clone()));
        cache.invalidate_all();
        assert_eq!(cache.get(&"a".repeat(64)), None);
        // One token's entry is dropped alone.
        cache.put_if_current("a".repeat(64), rec.clone(), cache.generation());
        cache.put_if_current("b".repeat(64), rec.clone(), cache.generation());
        cache.refuse(&"a".repeat(64));
        assert_eq!(cache.get(&"a".repeat(64)), None);
        assert_eq!(cache.get(&"b".repeat(64)), Some(rec));

        assert!(matches!(
            parse_auth_route("/api/auth/session"),
            Some(super::AuthRoute::Session)
        ));
        assert!(matches!(
            parse_auth_route("/api/auth/device/bind"),
            Some(super::AuthRoute::Bind)
        ));
        assert!(matches!(
            parse_auth_route("/api/auth/logout"),
            Some(super::AuthRoute::Logout)
        ));
        assert!(matches!(
            parse_auth_route("/api/auth/devices"),
            Some(super::AuthRoute::Devices)
        ));
        assert!(matches!(
            parse_auth_route("/api/auth/devices/dev_0123456789abcdef"),
            Some(super::AuthRoute::DeviceItem {
                id: "dev_0123456789abcdef"
            })
        ));
        assert!(matches!(
            parse_auth_route("/api/auth/devices/dev_0123456789abcdef/revoke"),
            Some(super::AuthRoute::DeviceRevoke {
                id: "dev_0123456789abcdef"
            })
        ));
        assert!(parse_auth_route("/api/auth/devices/a/b").is_none());
    }
}
