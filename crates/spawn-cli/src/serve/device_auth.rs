//! Persistent per-device authentication (`sd1.<device_id>.<secret>`),
//! `HttpOnly` browser cookies, CSRF origin enforcement, and `/api/auth/*` routes.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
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
use super::lock::lock;
use super::{
    AccessDenied, BAD_REQUEST, Shared, authorize_mutation_request, checkout_human, err, header,
    is_json, json_response, not_allowed, presented_token, query_param, read_body,
    refuse_readonly_mutation, set_field,
};

pub(super) const DEVICE_COOKIE_NAME: &str = "spawn_device_token";
pub(super) const DEVICE_COOKIE_MAX_AGE_SECS: u64 = 315_360_000;
pub(super) const VERIFY_CACHE_TTL: Duration = Duration::from_secs(5);
const VERIFY_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Clone)]
struct CachedDeviceLookup {
    record: DeviceTokenRecord,
    cached_at: Instant,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<String, CachedDeviceLookup>,
    generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Generation(u64);

pub(super) struct DeviceAuthCache {
    state: Mutex<CacheState>,
}

impl DeviceAuthCache {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::default(),
        }
    }

    pub(super) fn get(&self, token_hash: &str) -> Option<DeviceTokenRecord> {
        let mut guard = lock(&self.state);
        let entry = guard.entries.get(token_hash)?;
        if entry.cached_at.elapsed() >= VERIFY_CACHE_TTL {
            guard.entries.remove(token_hash);
            return None;
        }
        Some(entry.record.clone())
    }

    pub(super) fn generation(&self) -> Generation {
        Generation(lock(&self.state).generation)
    }

    pub(super) fn put_if_current(
        &self,
        token_hash: String,
        record: DeviceTokenRecord,
        started: Generation,
    ) {
        let mut guard = lock(&self.state);
        if Generation(guard.generation) != started {
            return;
        }
        let entries = &mut guard.entries;
        if entries.len() >= VERIFY_CACHE_MAX_ENTRIES {
            entries.retain(|_, v| v.cached_at.elapsed() < VERIFY_CACHE_TTL);
            if entries.len() >= VERIFY_CACHE_MAX_ENTRIES
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, v)| v.cached_at)
                    .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest);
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

    pub(super) fn refuse(&self, token_hash: &str) {
        let mut guard = lock(&self.state);
        guard.entries.remove(token_hash);
        guard.generation += 1;
    }

    pub(super) fn invalidate_all(&self) {
        let mut guard = lock(&self.state);
        guard.entries.clear();
        guard.generation += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeviceLookup {
    Cached,
    Authoritative,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeviceVerdict {
    Active(AuthPrincipal),
    Rejected,
    Unavailable,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestDeviceStore {
    rows: Mutex<Vec<(String, DeviceTokenRecord)>>,
    held: Mutex<Option<Hold>>,
}

#[cfg(test)]
struct Hold {
    read: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl TestDeviceStore {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn hold_next_verify(
        &self,
    ) -> (
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        let (read, was_read) = std::sync::mpsc::sync_channel(1);
        let (let_go, release) = std::sync::mpsc::sync_channel(1);
        *lock(&self.held) = Some(Hold { read, release });
        (was_read, let_go)
    }

    fn now_ms() -> i64 {
        super::auth_token::current_epoch_ms().unwrap_or(1_700_000_000_000)
    }

    fn verify(&self, hash_hex: &str) -> Option<DeviceTokenRecord> {
        let answer = lock(&self.rows)
            .iter_mut()
            .find(|(h, rec)| h == hash_hex && rec.revoked_at_ms.is_none())
            .map(|(_, rec)| {
                rec.last_seen_at_ms = Self::now_ms();
                rec.clone()
            });
        if let Some(hold) = lock(&self.held).take() {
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
        lock(&self.rows).push((params.token_hash.to_string(), rec.clone()));
        Ok(rec)
    }

    fn list(&self, include_revoked: bool) -> Vec<DeviceTokenRecord> {
        let mut out: Vec<DeviceTokenRecord> = lock(&self.rows)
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

    fn update_active(
        &self,
        id: &str,
        f: impl FnOnce(&mut DeviceTokenRecord),
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        let mut rows = lock(&self.rows);
        let (_, rec) = rows
            .iter_mut()
            .find(|(_, r)| r.id == id && r.revoked_at_ms.is_none())
            .ok_or_else(|| DeviceTokenError::NotFound(format!("active device {id:?} not found")))?;
        f(rec);
        Ok(rec.clone())
    }

    fn touch_ua(&self, id: &str, ua: Option<&str>) -> Result<DeviceTokenRecord, DeviceTokenError> {
        self.update_active(id, |rec| {
            if let Some(clean) = sanitize_user_agent(ua) {
                rec.user_agent = Some(clean);
            }
            rec.last_seen_at_ms = Self::now_ms();
        })
    }

    fn rename(&self, id: &str, label: &str) -> Result<DeviceTokenRecord, DeviceTokenError> {
        let clean =
            spawn_postgres::validate_device_label(label).map_err(DeviceTokenError::Invalid)?;
        self.update_active(id, |rec| rec.label = clean)
    }

    pub(super) fn revoke(&self, id: &str) -> Result<DeviceTokenRecord, DeviceTokenError> {
        let mut rows = lock(&self.rows);
        let (_, rec) = rows
            .iter_mut()
            .find(|(_, r)| r.id == id)
            .ok_or_else(|| DeviceTokenError::NotFound(format!("device {id:?} not found")))?;
        rec.revoked_at_ms.get_or_insert_with(Self::now_ms);
        Ok(rec.clone())
    }
}

pub(super) fn extract_device_cookie(request: &Request) -> Option<&str> {
    for hdr in request.headers().iter().filter(|h| h.field.equiv("Cookie")) {
        for pair in hdr.value.as_str().split(';') {
            let Some((name, raw_val)) = pair.trim().split_once('=') else {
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

pub(super) fn is_https_request(request: &Request) -> bool {
    let mut https = false;
    for hdr in request.headers() {
        let value = hdr.value.as_str();
        if hdr.field.equiv("X-Forwarded-Proto") {
            let schemes: Vec<&str> = value.split(',').map(str::trim).collect();
            if schemes
                .iter()
                .any(|s| !s.eq_ignore_ascii_case("http") && !s.eq_ignore_ascii_case("https"))
            {
                return false;
            }
            https |= schemes.iter().any(|s| s.eq_ignore_ascii_case("https"));
        } else if hdr.field.equiv("Forwarded") {
            match forwarded_proto(value) {
                Some(true) => https = true,
                Some(false) => {}
                None => return false,
            }
        }
    }
    https
}

#[cfg(test)]
fn forwarded_is_plain_http(value: &str) -> bool {
    forwarded_proto(value) == Some(false)
}

fn forwarded_proto(value: &str) -> Option<bool> {
    let mut https = false;
    for element in split_outside_quotes(value, ',')? {
        let pairs = split_outside_quotes(element, ';')?;
        let mut names: Vec<String> = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let (name, value) = forwarded_pair(pair)?;
            let name = name.to_ascii_lowercase();
            if names.contains(&name) || !forwarded_value_is_valid(&name, &value) {
                return None;
            }
            names.push(name.clone());
            if name == "proto" {
                if value.eq_ignore_ascii_case("https") {
                    https = true;
                } else if !value.eq_ignore_ascii_case("http") {
                    return None;
                }
            }
        }
    }
    Some(https)
}

fn forwarded_value_is_valid(name: &str, value: &str) -> bool {
    match name {
        "for" | "by" => is_forwarded_node(value),
        "host" => is_forwarded_host(value),
        _ => true,
    }
}

fn split_port(text: &str) -> (&str, &str) {
    let at = match text.find(']') {
        Some(end) if text.starts_with('[') => end + 1,
        _ => text.find(':').unwrap_or(text.len()),
    };
    text.split_at(at)
}

fn bracketed_ipv6(text: &str) -> Option<bool> {
    text.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .map(|inner| inner.parse::<Ipv6Addr>().is_ok())
}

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
                .is_some_and(|p| is_port(p) || is_obfuscated(p)))
}

fn is_forwarded_host(host: &str) -> bool {
    let (uri_host, port) = split_port(host);
    bracketed_ipv6(uri_host).unwrap_or_else(|| is_reg_name(uri_host))
        && (port.is_empty() || port.strip_prefix(':').is_some_and(is_port))
}

fn is_obfuscated(text: &str) -> bool {
    text.strip_prefix('_').is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    })
}

fn is_port(text: &str) -> bool {
    (1..=5).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_digit())
        && text.parse::<u16>().is_ok()
}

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
            b if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=".contains(&b) => at += 1,
            _ => return false,
        }
    }
    !bytes.is_empty()
}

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

fn forwarded_pair(pair: &str) -> Option<(&str, String)> {
    let (name, value) = pair.trim_matches([' ', '\t']).split_once('=')?;
    let value = match value.strip_prefix('"') {
        Some(opened) => quoted_string_contents(opened)?,
        None => Some(value).filter(|t| is_http_token(t))?.to_string(),
    };
    (is_http_token(name) && !value.is_empty()).then_some((name, value))
}

fn is_http_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn quoted_string_contents(opened: &str) -> Option<String> {
    let text_char = |c: &char| *c == '\t' || !c.is_control();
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

fn cookie_header(value: &str, max_age: u64, secure: bool, domain: Option<&str>) -> Option<Header> {
    let sec = if secure { "; Secure" } else { "" };
    let dom = domain.map(|d| format!("; Domain={d}")).unwrap_or_default();
    Header::from_bytes(
        "Set-Cookie",
        format!(
            "{DEVICE_COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{dom}{sec}"
        ),
    )
    .ok()
}

pub(super) fn validate_cookie_domain(raw: &str) -> Result<String, String> {
    let d = raw.trim().strip_prefix('.').unwrap_or(raw.trim());
    let valid = d.contains('.')
        && d.split('.').all(|label| !label.is_empty())
        && d.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.'))
        && d.parse::<Ipv4Addr>().is_err();
    if !valid {
        return Err("invalid SPAWN_COOKIE_DOMAIN: need a dotted lowercase domain".into());
    }
    Ok(d.to_string())
}

pub(super) fn cookie_domain_for_request<'a>(
    request: &Request,
    domain: Option<&'a str>,
) -> Option<&'a str> {
    let d = domain?;
    if !is_https_request(request) {
        return None;
    }
    let (h, _) = split_host_and_port(header(request, "Host")?)?;
    let h = h.to_ascii_lowercase();
    (h == d || h.ends_with(&format!(".{d}"))).then_some(d)
}

fn build_device_cookie_header(token: &str, secure: bool, domain: Option<&str>) -> Option<Header> {
    (!token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic() && b != b';'))
        .then(|| cookie_header(token, DEVICE_COOKIE_MAX_AGE_SECS, secure, domain))
        .flatten()
}

pub(super) fn build_clear_device_cookie_header(secure: bool, domain: Option<&str>) -> Header {
    cookie_header("", 0, secure, domain).expect("static clear-cookie header is valid")
}

pub(super) fn clear_device_cookie_headers(request: &Request, domain: Option<&str>) -> Vec<Header> {
    let secure = is_https_request(request);
    let mut headers = vec![build_clear_device_cookie_header(secure, None)];
    if let Some(d) = cookie_domain_for_request(request, domain) {
        headers.push(build_clear_device_cookie_header(secure, Some(d)));
    }
    headers
}

/// Validate an SSO bounce target: absolute `https://` URL whose authority is
/// the configured domain or a strict dot-boundary subdomain; else `None`.
pub(super) fn validated_sso_next(raw_next: &str, domain: Option<&str>) -> Option<String> {
    let d = domain?;
    if raw_next.is_empty()
        || raw_next.contains(['@', '\\'])
        || raw_next
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        || !raw_next.starts_with("https://")
    {
        return None;
    }
    let authority = raw_next[8..].split(['/', '?', '#']).next().unwrap_or("");
    let (host, _) = split_host_and_port(authority)?;
    let host = host.to_ascii_lowercase();
    (host == d || host.ends_with(&format!(".{d}"))).then(|| raw_next.to_string())
}

/// Host-only clear + domain-scoped set cookie for a direct cookie-authenticated
/// HTTPS hit on a matching host; empty for `forward_auth` subrequests, other
/// hosts, plain HTTP, or bearer auth.
pub(super) fn upgrade_cookie_headers(
    request: &Request,
    access: &AuthPrincipal,
    domain: Option<&str>,
) -> Vec<Header> {
    if !access.is_cookie_auth() || header(request, "X-Forwarded-Uri").is_some() {
        return Vec::new();
    }
    let Some(d) = cookie_domain_for_request(request, domain) else {
        return Vec::new();
    };
    extract_device_cookie(request)
        .and_then(|raw| build_device_cookie_header(raw, true, Some(d)))
        .map(|set| vec![build_clear_device_cookie_header(true, None), set])
        .unwrap_or_default()
}

fn bounce_redirect(location: &str, extra: Vec<Header>) -> Response<std::io::Cursor<Vec<u8>>> {
    // Validation bans control chars; non-ASCII path bytes can still fail the
    // ASCII header conversion, so fall back to `/` instead of panicking.
    let location = Header::from_bytes("Location", location.as_bytes())
        .unwrap_or_else(|()| Header::from_bytes("Location", "/").expect("ascii root location"));
    let mut response = Response::from_data(Vec::<u8>::new())
        .with_status_code(302)
        .with_header(location)
        .with_header(super::static_header("Cache-Control", "no-store"))
        .with_header(super::static_header("Content-Length", "0"));
    for header in extra {
        response = response.with_header(header);
    }
    response
}

/// `GET|HEAD /api/auth/sso-bounce`: validated sibling redirect plus silent
/// cookie upgrade when authenticated; every failure is a clean `302 /`.
fn sso_bounce_response(
    request: &Request,
    query: &str,
    shared: &Shared,
) -> Response<std::io::Cursor<Vec<u8>>> {
    if !matches!(request.method(), Method::Get | Method::Head) {
        return not_allowed("GET");
    }
    let dom = shared.cookie_domain.as_deref();
    let next = query_param(query, "next").and_then(super::percent_decode_strict);
    match super::access(request, query, shared, DeviceLookup::Cached) {
        Ok(principal) => {
            let location = next
                .as_deref()
                .and_then(|n| validated_sso_next(n, dom))
                .unwrap_or_else(|| "/".to_string());
            bounce_redirect(&location, upgrade_cookie_headers(request, &principal, dom))
        }
        Err(AccessDenied::UnauthorizedInvalidCookie) => {
            bounce_redirect("/", clear_device_cookie_headers(request, dom))
        }
        Err(_) => bounce_redirect("/", Vec::new()),
    }
}

pub(super) fn handle_sso_bounce(
    request: Request,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    let response = sso_bounce_response(&request, query, shared);
    request.respond(response).map_err(err)
}

pub(super) fn cookie_domain_from_env() -> Result<Option<String>, String> {
    crate::config::env_value("SPAWN_COOKIE_DOMAIN")
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(validate_cookie_domain)
        .transpose()
}

pub(super) fn split_host_and_port(authority: &str) -> Option<(&str, Option<u16>)> {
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
        if close == 0 {
            return None;
        }
        let host = &trimmed[..=close + 1];
        let after = &rest[close + 1..];
        return if after.is_empty() {
            Some((host, None))
        } else {
            Some((host, Some(after.strip_prefix(':')?.parse::<u16>().ok()?)))
        };
    }
    if let Some((host, port_raw)) = trimmed.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        return Some((host, Some(port_raw.parse::<u16>().ok()?)));
    }
    Some((trimmed, None))
}

pub(super) fn cookie_request_is_same_origin(request: &Request) -> bool {
    origin_names_host(
        header(request, "Host"),
        header(request, "Origin"),
        is_https_request(request),
    )
}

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
    let Some((scheme, origin_auth)) = origin_raw.trim().split_once("://") else {
        return false;
    };
    let is_https = scheme.eq_ignore_ascii_case("https");
    let default_port = if is_https && https_request {
        443_u16
    } else if !https_request && scheme.eq_ignore_ascii_case("http") {
        80_u16
    } else {
        return false;
    };
    let Some((origin_name, origin_explicit_port)) = split_host_and_port(origin_auth) else {
        return false;
    };
    let effective = origin_explicit_port.unwrap_or(default_port);
    host_name.eq_ignore_ascii_case(origin_name)
        && host_port.map_or(effective == default_port, |port| port == effective)
}

pub(super) fn infer_device_label(user_agent: Option<&str>) -> String {
    let Some(ua) = user_agent else {
        return "Web Browser".to_string();
    };
    let lower = ua.to_ascii_lowercase();
    let os = [
        (&["ipad"][..], "iPad"),
        (&["iphone"], "iPhone"),
        (&["android"], "Android"),
        (&["macintosh", "mac os x"], "macOS"),
        (&["windows"], "Windows"),
        (&["linux"], "Linux"),
    ]
    .iter()
    .find_map(|(pats, label)| pats.iter().any(|p| lower.contains(p)).then_some(*label))
    .unwrap_or("Web");
    let client = [
        (&["edg/", "edgios/", "edga/"][..], "Edge"),
        (&["opr/", "opera"], "Opera"),
        (&["firefox/", "fxios/"], "Firefox"),
        (&["chrome/", "crios/"], "Chrome"),
        (&["safari/"], "Safari"),
        (&["curl/"], "curl"),
        (&["okhttp", "dart/"], "App"),
    ]
    .iter()
    .find_map(|(pats, label)| pats.iter().any(|p| lower.contains(p)).then_some(*label));
    match client {
        Some(client) => format!("{os} · {client}"),
        None if os == "Web" => "Web Browser".to_string(),
        None => os.to_string(),
    }
}

struct StoreUnavailable;

fn is_broken_store(err: &spawn_core::port::StoreError) -> bool {
    matches!(
        err,
        spawn_core::port::StoreError::Backend(_) | spawn_core::port::StoreError::Unreachable(_)
    )
}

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
    slot.verify_device_token(token_hash).map_err(|e| {
        if is_broken_store(&e) {
            slot.mark_broken();
        }
        StoreUnavailable
    })
}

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

pub(super) fn device_hash_still_active(shared: &Shared, token_hash: &str) -> Result<bool, ()> {
    store_verify_device(shared, token_hash)
        .map(|r| r.is_some())
        .map_err(|_| ())
}

fn no_store_json(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(status, body).with_header(super::static_header("Cache-Control", "no-store"))
}

fn respond_no_store(
    request: Request,
    result: Result<Response<std::io::Cursor<Vec<u8>>>, (u16, String)>,
) -> Result<(), String> {
    let resp = result.unwrap_or_else(|(s, msg)| no_store_json(s, &json!({ "error": msg })));
    request.respond(resp).map_err(err)
}

fn handle_method_no_store(
    mut request: Request,
    expected: &Method,
    allow: &'static str,
    f: impl FnOnce(&mut Request) -> Result<Response<std::io::Cursor<Vec<u8>>>, (u16, String)>,
) -> Result<(), String> {
    if request.method() != expected {
        return respond_no_store(request, Ok(not_allowed(allow)));
    }
    let res = f(&mut request);
    respond_no_store(request, res)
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
    op(&conn).map_err(|e| {
        if let DeviceTokenError::Store(ref store_err) = e
            && is_broken_store(store_err)
        {
            conn.mark_broken();
        }
        map_device_error(e)
    })
}

macro_rules! mutate_device {
    ($shared:expr, |$t:ident| $test_expr:expr, |$s:ident| $pg_expr:expr) => {{
        #[cfg(test)]
        let rec = match &$shared.test_devices {
            Some($t) => $test_expr.map_err(map_device_error),
            None => with_device_human($shared, |$s| $pg_expr),
        }?;
        #[cfg(not(test))]
        let rec = with_device_human($shared, |$s| $pg_expr)?;
        $shared.device_cache.invalidate_all();
        Ok::<_, (u16, String)>(rec)
    }};
}

fn store_revoke_device(shared: &Shared, id: &str) -> Result<DeviceTokenRecord, (u16, String)> {
    mutate_device!(shared, |t| t.revoke(id), |s| s
        .human_revoke_device_token(id))
}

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
                return (!id.is_empty() && !id.contains('/'))
                    .then_some(AuthRoute::DeviceRevoke { id });
            }
            (!rest.is_empty() && !rest.contains('/')).then_some(AuthRoute::DeviceItem { id: rest })
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BindDeviceBody {
    label: Option<String>,
    role: Option<String>,
    set_cookie: Option<bool>,
    mint_new: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LogoutBody {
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
    let body = super::read_optional_json_bytes(
        request,
        what,
        &format!("{what} expects Content-Type: application/json"),
    )?;
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&body)
        .map_err(|err| (400, format!("{BAD_REQUEST}invalid {what} JSON: {err}")))
}

pub(super) fn handle_logout(request: Request, query: &str, shared: &Shared) -> Result<(), String> {
    handle_method_no_store(request, &Method::Post, "POST", |request| {
        let body: LogoutBody = parse_optional_json(request, "logout request")?;
        let mut revoked = false;
        if body.revoke_current.unwrap_or(false)
            && let Ok(principal) = super::access(request, query, shared, DeviceLookup::Cached)
            && let Some(device_id) = principal.device_id()
        {
            if principal.is_cookie_auth() && !cookie_request_is_same_origin(request) {
                return Err((
                    403,
                    "forbidden: cookie logout revoke requires same-origin".to_string(),
                ));
            }
            revoked = store_revoke_device(shared, device_id).is_ok();
        }
        let mut response = no_store_json(200, &json!({ "signed_out": true, "revoked": revoked }));
        for clear in clear_device_cookie_headers(request, shared.cookie_domain.as_deref()) {
            response = response.with_header(clear);
        }
        Ok(response)
    })
}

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
                return respond_no_store(request, Ok(not_allowed("GET")));
            }
            let device = match access {
                AuthPrincipal::DeviceOperator {
                    device_id, label, ..
                }
                | AuthPrincipal::DeviceViewer {
                    device_id, label, ..
                } => Some(json!({ "id": device_id, "label": label, "role": access.role_name() })),
                _ => None,
            };
            let body = json!({
                "authenticated": true, "principal": access.principal_name(),
                "role": access.role_name(), "can_mutate": access.can_mutate(),
                "persistent": access.credential_expires_at_ms().is_none(),
                "expires_at_ms": access.credential_expires_at_ms(),
                "cookie_bound": access.is_cookie_auth(), "device": device,
            });
            let mut response = no_store_json(200, &body);
            for cookie in upgrade_cookie_headers(&request, access, shared.cookie_domain.as_deref())
            {
                response = response.with_header(cookie);
            }
            respond_no_store(request, Ok(response))
        }
        AuthRoute::Bind => handle_bind_device(request, query, access, shared),
        AuthRoute::Devices => {
            if !matches!(request.method(), Method::Get | Method::Head) {
                return respond_no_store(request, Ok(not_allowed("GET")));
            }
            if !access.can_mutate() {
                return refuse_readonly_mutation(request);
            }
            let result = (|| -> Result<_, (u16, String)> {
                let include_revoked =
                    super::parse_agents_all_query(query).map_err(|msg| (400, msg))?;
                #[cfg(test)]
                let devices = match &shared.test_devices {
                    Some(t) => t.list(include_revoked),
                    None => {
                        with_device_human(shared, |s| s.human_list_device_tokens(include_revoked))?
                    }
                };
                #[cfg(not(test))]
                let devices =
                    with_device_human(shared, |s| s.human_list_device_tokens(include_revoked))?;
                let current_id = access.device_id();
                let list: Vec<Value> = devices
                    .into_iter()
                    .map(|d| {
                        let is_current = current_id == Some(d.id.as_str());
                        let mut val = json!(d);
                        set_field(&mut val, "is_current", json!(is_current));
                        val
                    })
                    .collect();
                Ok(no_store_json(200, &json!({ "devices": list })))
            })();
            respond_no_store(request, result)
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
        return respond_no_store(request, Ok(not_allowed("POST")));
    }
    if matches!(access, AuthPrincipal::ReadOnlyViewer { .. }) {
        return refuse_readonly_mutation(request);
    }
    let pre = (|| -> Result<BindDeviceBody, (u16, String)> {
        if access.is_cookie_auth() && !cookie_request_is_same_origin(&request) {
            return Err((
                403,
                "forbidden: cookie-backed device bind requires same-origin".to_string(),
            ));
        }
        if matches!(access, AuthPrincipal::LocalOwner) {
            authorize_mutation_request(&request, access, shared, "device bind")?;
        }
        parse_optional_json(&mut request, "device bind")
    })();
    let body = match pre {
        Ok(b) => b,
        Err(err) => return respond_no_store(request, Err(err)),
    };
    if !body.mint_new.unwrap_or(false)
        && let Some(device_id) = access.device_id()
    {
        let res = bind_existing_device_cookie(&request, query, &body, device_id, access, shared);
        return respond_no_store(request, res);
    }
    if !access.can_mutate() {
        return refuse_readonly_mutation(request);
    }
    let res = mint_new_device_cookie(&request, &body, shared);
    respond_no_store(request, res)
}

fn requested_device_cookie(
    request: &Request,
    body: &BindDeviceBody,
    raw_token: &str,
    domain: Option<&str>,
) -> Option<Header> {
    let matched = cookie_domain_for_request(request, domain);
    body.set_cookie
        .unwrap_or(true)
        .then(|| build_device_cookie_header(raw_token, is_https_request(request), matched))
        .flatten()
}

fn bind_existing_device_cookie(
    request: &Request,
    query: &str,
    body: &BindDeviceBody,
    device_id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<Response<std::io::Cursor<Vec<u8>>>, (u16, String)> {
    if let Some(requested_role) = body.role.as_deref()
        && DeviceTokenRole::parse(requested_role)
            .map(DeviceTokenRole::as_str)
            .ok()
            != Some(access.role_name())
    {
        return Err((
            403,
            "cannot change role when binding an existing device token".to_string(),
        ));
    }
    let dom = shared.cookie_domain.as_deref();
    let cookie = presented_token(request, query)
        .or_else(|| extract_device_cookie(request))
        .and_then(|raw| requested_device_cookie(request, body, raw, dom));
    let ua = header(request, "User-Agent");
    let device = mutate_device!(shared, |t| t.touch_ua(device_id, ua), |s| s
        .human_touch_device_token_ua(device_id, ua))?;
    let resp = no_store_json(
        200,
        &json!({ "device": device, "reused": true, "cookie_bound": cookie.is_some() }),
    );
    Ok(match cookie {
        Some(hdr) => resp.with_header(hdr),
        None => resp,
    })
}

fn mint_new_device_cookie(
    request: &Request,
    body: &BindDeviceBody,
    shared: &Shared,
) -> Result<Response<std::io::Cursor<Vec<u8>>>, (u16, String)> {
    let role = match body.role.as_deref() {
        Some(raw) => {
            DeviceTokenRole::parse(raw).map_err(|msg| (400, format!("{BAD_REQUEST}{msg}")))?
        }
        None => DeviceTokenRole::Operator,
    };
    let ua_header = header(request, "User-Agent").map(str::to_string);
    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || infer_device_label(ua_header.as_deref()),
            ToString::to_string,
        );
    let (device_id, raw_token, token_hash) = mint_device_token().map_err(|msg| (500, msg))?;
    let params = CreateDeviceTokenParams {
        id: &device_id,
        label: &label,
        role,
        token_hash: &token_hash,
        user_agent: ua_header.as_deref(),
    };
    let record = mutate_device!(shared, |t| t.create(&params), |s| s
        .human_create_device_token(&params))?;
    let cookie =
        requested_device_cookie(request, body, &raw_token, shared.cookie_domain.as_deref());
    let mut answer = json!({
        "device": record, "reused": false, "cookie_bound": cookie.is_some(),
    });
    Ok(if let Some(hdr) = cookie {
        no_store_json(201, &answer).with_header(hdr)
    } else {
        answer["token"] = json!(&*raw_token);
        no_store_json(201, &answer)
    })
}

fn handle_rename_device(
    request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    handle_method_no_store(request, &Method::Patch, "PATCH", |request| {
        authorize_mutation_request(request, access, shared, "device rename")?;
        if !is_json(header(request, "Content-Type")) {
            return Err((
                415,
                "device rename expects Content-Type: application/json".to_string(),
            ));
        }
        let body = read_body(request)?;
        let parsed: RenameDeviceBody = serde_json::from_slice(&body)
            .map_err(|err| (400, format!("{BAD_REQUEST}invalid rename payload: {err}")))?;
        let device = mutate_device!(shared, |t| t.rename(id, &parsed.label), |s| s
            .human_rename_device_token(id, &parsed.label))?;
        Ok(no_store_json(200, &json!({ "device": device })))
    })
}

fn handle_revoke_device(
    request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    handle_method_no_store(request, &Method::Post, "POST", |request| {
        authorize_mutation_request(request, access, shared, "device revoke")?;
        let ct = header(request, "Content-Type").map(str::to_string);
        if ct.is_some() && !is_json(ct.as_deref()) {
            return Err((
                415,
                "device revoke expects no body or Content-Type: application/json".to_string(),
            ));
        }
        read_body(request)?;
        let device = store_revoke_device(shared, id)?;
        let mut resp = no_store_json(200, &json!({ "device": device }));
        if access.device_id() == Some(id) && access.is_cookie_auth() {
            for clear in clear_device_cookie_headers(request, shared.cookie_domain.as_deref()) {
                resp = resp.with_header(clear);
            }
        }
        Ok(resp)
    })
}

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
        println!("{}", json!({ "device": record, "token": &*raw_token }));
    } else {
        println!("{}", &*raw_token);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::super::auth_token::{AuthPrincipal, mint_device_token};
    use super::super::{Shared, transport};
    use super::{
        BindDeviceBody, DEVICE_COOKIE_NAME, DeviceAuthCache, TestDeviceStore,
        build_clear_device_cookie_header, build_device_cookie_header, clear_device_cookie_headers,
        cookie_domain_for_request, forwarded_is_plain_http, infer_device_label, origin_names_host,
        requested_device_cookie, sso_bounce_response, upgrade_cookie_headers,
        validate_cookie_domain, validated_sso_next,
    };
    use spawn_postgres::{CreateDeviceTokenParams, DeviceTokenRole};
    use std::sync::Arc;
    use tiny_http::{Header, TestRequest};

    fn test_request(host: &str, https: bool) -> tiny_http::Request {
        let mut req = TestRequest::new().with_header(Header::from_bytes("Host", host).unwrap());
        if https {
            req = req.with_header(Header::from_bytes("X-Forwarded-Proto", "https").unwrap());
        }
        req.into()
    }

    fn cookie_request(
        host: &str,
        https: bool,
        cookie: Option<&str>,
        extra: &[(&str, &str)],
    ) -> tiny_http::Request {
        let mut req = TestRequest::new().with_header(Header::from_bytes("Host", host).unwrap());
        if https {
            req = req.with_header(Header::from_bytes("X-Forwarded-Proto", "https").unwrap());
        }
        if let Some(raw) = cookie {
            req = req.with_header(
                Header::from_bytes("Cookie", format!("{DEVICE_COOKIE_NAME}={raw}")).unwrap(),
            );
        }
        for (name, value) in extra {
            req = req.with_header(Header::from_bytes(*name, *value).unwrap());
        }
        req.into()
    }

    fn bounce_shared(domain: Option<&str>, devices: Option<Arc<TestDeviceStore>>) -> Shared {
        Shared {
            web: std::env::temp_dir(),
            token: Some("master-secret".to_string()),
            port: Some(8787),
            hosts: Vec::new(),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(DeviceAuthCache::new()),
            agent_leases: Arc::new(crate::serve::agent_lease::AgentLeaseStore::default()),
            gateway_bridge: None,
            cookie_domain: domain.map(str::to_string),
            test_devices: devices,
            peers: Arc::new(transport::PeerTable::new()),
        }
    }

    fn header_values<'a>(
        response: &'a tiny_http::Response<std::io::Cursor<Vec<u8>>>,
        name: &'static str,
    ) -> Vec<&'a str> {
        response
            .headers()
            .iter()
            .filter(|h| h.field.equiv(name))
            .map(|h| h.value.as_str())
            .collect()
    }

    fn cookie_principal(via_cookie: bool) -> AuthPrincipal {
        AuthPrincipal::DeviceOperator {
            device_id: "dev1".to_string(),
            label: "Test".to_string(),
            via_cookie,
        }
    }

    #[test]
    fn validate_cookie_domain_rules() {
        assert_eq!(
            validate_cookie_domain(".chenllm.com").as_deref(),
            Ok("chenllm.com")
        );
        assert_eq!(
            validate_cookie_domain("chenllm.com").as_deref(),
            Ok("chenllm.com")
        );
        assert_eq!(
            validate_cookie_domain("  chenllm.com  ").as_deref(),
            Ok("chenllm.com")
        );
        for bad in [
            "",
            "   ",
            "localhost",
            "com",
            "127.0.0.1",
            "::1",
            "bad;domain",
            "bad domain",
            "..",
            "chenllm.com.",
            ".",
            "CHENLLM.COM",
            "chenllm..com",
        ] {
            assert!(
                validate_cookie_domain(bad).is_err(),
                "expected rejection: {bad:?}"
            );
        }
    }

    #[test]
    fn cookie_domain_for_request_matches_only_https_dot_boundary_hosts() {
        let configured = Some("chenllm.com");
        assert_eq!(
            cookie_domain_for_request(&test_request("spawn.chenllm.com", true), configured),
            Some("chenllm.com")
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("chenllm.com:443", true), configured),
            Some("chenllm.com")
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("SPAWN.CHENLLM.COM", true), configured),
            Some("chenllm.com")
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("graft.chenllm.com", true), configured),
            Some("chenllm.com")
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("app.flora.chat", true), configured),
            None
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("127.0.0.1", true), configured),
            None
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("spawn.chenllm.com", false), configured),
            None
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("evilchenllm.com", true), configured),
            None
        );
        assert_eq!(
            cookie_domain_for_request(
                &test_request("spawn.chenllm.com.evil.com", true),
                configured
            ),
            None
        );
        assert_eq!(
            cookie_domain_for_request(&test_request("spawn.chenllm.com", true), None),
            None
        );
    }

    #[test]
    fn domain_cookie_header_format_and_dual_clear() {
        let matched = build_device_cookie_header("tok", true, Some("chenllm.com"))
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(matched.contains("; Domain=chenllm.com"), "{matched}");
        assert!(matched.contains("; Secure"));
        assert!(matched.contains("HttpOnly"));

        let host_only = build_device_cookie_header("tok", true, None)
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(!host_only.contains("Domain="), "{host_only}");

        let plain = build_device_cookie_header("tok", false, Some("chenllm.com"))
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(plain.contains("; Domain=chenllm.com"));
        assert!(!plain.contains("; Secure"));

        let clear_domain = build_clear_device_cookie_header(true, Some("chenllm.com"))
            .value
            .as_str()
            .to_string();
        assert!(
            clear_domain.contains("Max-Age=0") && clear_domain.contains("; Domain=chenllm.com")
        );

        let matched_req = test_request("spawn.chenllm.com", true);
        let clears = clear_device_cookie_headers(&matched_req, Some("chenllm.com"));
        assert_eq!(clears.len(), 2);
        let raw: Vec<String> = clears
            .iter()
            .map(|h| h.value.as_str().to_string())
            .collect();
        assert!(raw[0].contains("Max-Age=0") && !raw[0].contains("Domain="));
        assert!(raw[1].contains("Max-Age=0") && raw[1].contains("Domain=chenllm.com"));

        let other_req = test_request("app.flora.chat", true);
        let clears = clear_device_cookie_headers(&other_req, Some("chenllm.com"));
        assert_eq!(clears.len(), 1);
        assert!(!clears[0].value.as_str().contains("Domain="));

        let http_req = test_request("spawn.chenllm.com", false);
        let clears = clear_device_cookie_headers(&http_req, Some("chenllm.com"));
        assert_eq!(clears.len(), 1);
        assert!(!clears[0].value.as_str().contains("Domain="));
        assert!(!clears[0].value.as_str().contains("Secure"));

        // requested_device_cookie must filter configured domain through cookie_domain_for_request.
        let body = BindDeviceBody::default();
        let bind_matched = requested_device_cookie(&matched_req, &body, "tok", Some("chenllm.com"))
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(bind_matched.contains("; Domain=chenllm.com") && bind_matched.contains("; Secure"));

        let bind_other = requested_device_cookie(&other_req, &body, "tok", Some("chenllm.com"))
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(!bind_other.contains("Domain=") && bind_other.contains("; Secure"));

        let bind_http = requested_device_cookie(&http_req, &body, "tok", Some("chenllm.com"))
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(!bind_http.contains("Domain=") && !bind_http.contains("Secure"));
    }

    #[test]
    fn cross_subdomain_origin_still_fails_strict_same_origin() {
        assert!(origin_names_host(
            Some("spawn.chenllm.com"),
            Some("https://spawn.chenllm.com"),
            true
        ));
        assert!(!origin_names_host(
            Some("spawn.chenllm.com"),
            Some("https://graft.chenllm.com"),
            true
        ));
        assert!(!origin_names_host(
            Some("spawn.chenllm.com"),
            Some("http://spawn.chenllm.com"),
            true
        ));
    }

    #[test]
    fn device_auth_origin_forwarded_https_cookie_and_cache_race_matrix() {
        assert!(origin_names_host(
            Some("127.0.0.1:8787"),
            Some("http://127.0.0.1:8787"),
            false
        ));
        assert!(!origin_names_host(
            Some("127.0.0.1:8787"),
            Some("http://127.0.0.1:8787"),
            true
        ));
        assert!(origin_names_host(
            Some("127.0.0.1:8787"),
            Some("https://127.0.0.1:8787"),
            true
        ));
        assert!(!origin_names_host(
            Some("127.0.0.1:8787"),
            Some("https://evil.example"),
            true
        ));

        assert!(forwarded_is_plain_http("proto=http"));
        assert!(!forwarded_is_plain_http("proto=https"));
        assert!(!forwarded_is_plain_http("for=1.2.3.4;proto=\"https\""));
        assert!(!forwarded_is_plain_http("proto=https;proto=http"));
        assert!(!forwarded_is_plain_http("bad=val=extra"));

        let set_sec = build_device_cookie_header("tok", true, None)
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(set_sec.contains(DEVICE_COOKIE_NAME) && set_sec.contains("; Secure"));
        let set_plain = build_device_cookie_header("tok", false, None)
            .unwrap()
            .value
            .as_str()
            .to_string();
        assert!(!set_plain.contains("; Secure"));
        let clr = build_clear_device_cookie_header(true, None)
            .value
            .as_str()
            .to_string();
        assert!(clr.contains("Max-Age=0"));
        assert!(
            infer_device_label(Some("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0)")).contains("iPhone")
        );

        // Overlapping verification vs revocation does not re-populate cache with stale device.
        let store = Arc::new(TestDeviceStore::new());
        let (id, _raw, hash) = mint_device_token().unwrap();
        let rec = store
            .create(&CreateDeviceTokenParams {
                id: &id,
                label: "Phone",
                role: DeviceTokenRole::Operator,
                token_hash: &hash,
                user_agent: None,
            })
            .unwrap();
        let cache = Arc::new(DeviceAuthCache::new());
        let (was_read, let_go) = store.hold_next_verify();
        let (s_t, c_t, h_t) = (Arc::clone(&store), Arc::clone(&cache), hash.clone());
        let lookup_t = std::thread::spawn(move || {
            let started = c_t.generation();
            let got = s_t.verify(&h_t);
            if let Some(ref r) = got {
                c_t.put_if_current(h_t.clone(), r.clone(), started);
            }
            got
        });
        was_read.recv().unwrap();
        store.revoke(&rec.id).unwrap();
        cache.invalidate_all();
        let_go.send(()).unwrap();
        assert!(lookup_t.join().unwrap().is_some());
        assert!(cache.get(&hash).is_none());
    }

    #[test]
    fn validated_sso_next_accepts_dot_boundary_siblings_and_apex() {
        let dom = Some("chenllm.com");
        assert_eq!(
            validated_sso_next("https://pa.chenllm.com/", dom).as_deref(),
            Some("https://pa.chenllm.com/")
        );
        assert_eq!(
            validated_sso_next("https://graft.chenllm.com/repo/thinkseek/pa", dom).as_deref(),
            Some("https://graft.chenllm.com/repo/thinkseek/pa")
        );
        assert_eq!(
            validated_sso_next("https://chenllm.com/", dom).as_deref(),
            Some("https://chenllm.com/")
        );
        assert_eq!(
            validated_sso_next("https://chenllm.com:8443/sso?x=1#f", dom).as_deref(),
            Some("https://chenllm.com:8443/sso?x=1#f")
        );
    }

    #[test]
    fn validated_sso_next_rejects_evil_schemes_hosts_and_injection() {
        let dom = Some("chenllm.com");
        for bad in [
            "http://pa.chenllm.com/",
            "https://evil.example/",
            "https://evilchenllm.com/",
            "//evil.example",
            "https://pa.chenllm.com@evil.example/",
            "https://pa.chenllm.com/\\@evil.example/",
            "https://pa.chenllm.com/\r\nSet-Cookie: x",
            "https://pa.chenllm.com/ javascript:alert(1)",
            "javascript:alert(1)",
            "",
            "   ",
        ] {
            assert_eq!(
                validated_sso_next(bad, dom),
                None,
                "expected rejection: {bad:?}"
            );
        }
        assert_eq!(validated_sso_next("https://pa.chenllm.com/", None), None);
    }

    #[test]
    fn upgrade_cookie_headers_emits_clear_then_domain_set_only_when_eligible() {
        let req = cookie_request("spawn.chenllm.com", true, Some("sd1.dev.secret"), &[]);
        let headers = upgrade_cookie_headers(&req, &cookie_principal(true), Some("chenllm.com"));
        assert_eq!(headers.len(), 2);
        let clear = headers[0].value.as_str();
        let set = headers[1].value.as_str();
        assert!(clear.contains("Max-Age=0"), "{clear}");
        assert!(!clear.contains("Domain="), "{clear}");
        assert!(clear.contains("; Secure"));
        assert!(set.contains("sd1.dev.secret"), "{set}");
        assert!(set.contains("Domain=chenllm.com"), "{set}");
        assert!(set.contains("; Secure") && set.contains("HttpOnly"));
        assert!(
            set.contains("SameSite=Lax") && set.contains("Max-Age=315360000"),
            "{set}"
        );

        // Caddy forward_auth subrequest must not emit upgrade cookies.
        let fwd = cookie_request(
            "spawn.chenllm.com",
            true,
            Some("sd1.dev.secret"),
            &[("X-Forwarded-Uri", "/api/auth/session")],
        );
        assert!(
            upgrade_cookie_headers(&fwd, &cookie_principal(true), Some("chenllm.com")).is_empty()
        );

        // Foreign host, plain HTTP, and bearer auth all skip the upgrade.
        let flora = cookie_request("app.flora.chat", true, Some("sd1.dev.secret"), &[]);
        assert!(
            upgrade_cookie_headers(&flora, &cookie_principal(true), Some("chenllm.com")).is_empty()
        );
        let http = cookie_request("spawn.chenllm.com", false, Some("sd1.dev.secret"), &[]);
        assert!(
            upgrade_cookie_headers(&http, &cookie_principal(true), Some("chenllm.com")).is_empty()
        );
        let bearer = cookie_request("spawn.chenllm.com", true, Some("sd1.dev.secret"), &[]);
        assert!(
            upgrade_cookie_headers(&bearer, &cookie_principal(false), Some("chenllm.com"))
                .is_empty()
        );

        // No cookie present -> nothing to upgrade.
        let none = cookie_request("spawn.chenllm.com", true, None, &[]);
        assert!(
            upgrade_cookie_headers(&none, &cookie_principal(true), Some("chenllm.com")).is_empty()
        );
    }

    #[test]
    fn sso_bounce_authenticated_valid_next_redirects_and_upgrades() {
        let store = Arc::new(TestDeviceStore::new());
        let (id, raw, hash) = mint_device_token().unwrap();
        store
            .create(&CreateDeviceTokenParams {
                id: &id,
                label: "Browser",
                role: DeviceTokenRole::Operator,
                token_hash: &hash,
                user_agent: None,
            })
            .unwrap();
        let shared = bounce_shared(Some("chenllm.com"), Some(store));
        let req = cookie_request("spawn.chenllm.com", true, Some(&raw), &[]);
        let resp = sso_bounce_response(&req, "next=https%3A%2F%2Fpa.chenllm.com%2F", &shared);
        assert_eq!(resp.status_code().0, 302);
        assert_eq!(
            header_values(&resp, "Location"),
            vec!["https://pa.chenllm.com/"]
        );
        assert_eq!(header_values(&resp, "Cache-Control"), vec!["no-store"]);
        let cookies = header_values(&resp, "Set-Cookie");
        assert_eq!(cookies.len(), 2, "{cookies:?}");
        assert!(cookies[0].contains("Max-Age=0") && !cookies[0].contains("Domain="));
        assert!(cookies[1].contains("Domain=chenllm.com") && cookies[1].contains(raw.as_str()));
    }

    #[test]
    fn sso_bounce_evil_next_falls_back_to_root_but_keeps_upgrade() {
        let store = Arc::new(TestDeviceStore::new());
        let (id, raw, hash) = mint_device_token().unwrap();
        store
            .create(&CreateDeviceTokenParams {
                id: &id,
                label: "Browser",
                role: DeviceTokenRole::Operator,
                token_hash: &hash,
                user_agent: None,
            })
            .unwrap();
        let shared = bounce_shared(Some("chenllm.com"), Some(store));
        let req = cookie_request("spawn.chenllm.com", true, Some(&raw), &[]);
        let resp = sso_bounce_response(&req, "next=https%3A%2F%2Fevil.example%2F", &shared);
        assert_eq!(resp.status_code().0, 302);
        assert_eq!(header_values(&resp, "Location"), vec!["/"]);
        assert_eq!(header_values(&resp, "Set-Cookie").len(), 2);
    }

    #[test]
    fn sso_bounce_unauthenticated_is_clean_redirect_not_json_401() {
        let shared = bounce_shared(Some("chenllm.com"), None);
        let req = cookie_request("spawn.chenllm.com", true, None, &[]);
        let resp = sso_bounce_response(&req, "next=https%3A%2F%2Fpa.chenllm.com%2F", &shared);
        assert_eq!(resp.status_code().0, 302);
        assert_eq!(header_values(&resp, "Location"), vec!["/"]);
        assert!(header_values(&resp, "Set-Cookie").is_empty());
    }

    #[test]
    fn sso_bounce_invalid_cookie_redirects_and_clears_cookies() {
        let shared = bounce_shared(Some("chenllm.com"), Some(Arc::new(TestDeviceStore::new())));
        let req = cookie_request("spawn.chenllm.com", true, Some("sd1.unknown.deadbeef"), &[]);
        let resp = sso_bounce_response(&req, "", &shared);
        assert_eq!(resp.status_code().0, 302);
        assert_eq!(header_values(&resp, "Location"), vec!["/"]);
        let cookies = header_values(&resp, "Set-Cookie");
        assert_eq!(cookies.len(), 2, "{cookies:?}");
        assert!(cookies[0].contains("Max-Age=0") && !cookies[0].contains("Domain="));
        assert!(cookies[1].contains("Max-Age=0") && cookies[1].contains("Domain=chenllm.com"));
    }

    #[test]
    fn sso_bounce_rejects_non_get_methods() {
        let shared = bounce_shared(Some("chenllm.com"), None);
        let req: tiny_http::Request = TestRequest::new()
            .with_method(tiny_http::Method::Post)
            .with_header(Header::from_bytes("Host", "spawn.chenllm.com").unwrap())
            .into();
        let resp = sso_bounce_response(&req, "", &shared);
        assert_eq!(resp.status_code().0, 405);
        assert_eq!(header_values(&resp, "Allow"), vec!["GET"]);
    }
}
#[cfg(test)]
#[path = "device_auth_tests.rs"]
mod audit60_tests;
