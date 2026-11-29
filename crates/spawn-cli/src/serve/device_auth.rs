//! Persistent per-device authentication (`sd1.<device_id>.<secret>`),
//! long-lived `HttpOnly` browser cookies, CSRF origin enforcement for
//! cookie-backed mutations, and `/api/auth/*` lifecycle endpoints.

use std::collections::HashMap;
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

const VERIFY_CACHE_TTL: Duration = Duration::from_secs(5);
const VERIFY_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Clone)]
struct CachedDeviceLookup {
    record: DeviceTokenRecord,
    cached_at: Instant,
}

/// Short-lived positive verification cache keyed by SHA-256 token hash.
/// Never caches failed/revoked lookups; invalidated globally on any device mutation.
pub(super) struct DeviceAuthCache {
    entries: Mutex<HashMap<String, CachedDeviceLookup>>,
}

impl DeviceAuthCache {
    pub(super) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn get(&self, token_hash: &str) -> Option<DeviceTokenRecord> {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = guard.get(token_hash)?;
        if entry.cached_at.elapsed() >= VERIFY_CACHE_TTL {
            guard.remove(token_hash);
            return None;
        }
        Some(entry.record.clone())
    }

    pub(super) fn put(&self, token_hash: String, record: DeviceTokenRecord) {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= VERIFY_CACHE_MAX_ENTRIES {
            guard.retain(|_, v| v.cached_at.elapsed() < VERIFY_CACHE_TTL);
            if guard.len() >= VERIFY_CACHE_MAX_ENTRIES
                && let Some(oldest_key) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.cached_at)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            token_hash,
            CachedDeviceLookup {
                record,
                cached_at: Instant::now(),
            },
        );
    }

    pub(super) fn invalidate_all(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.clear();
    }
}

/// In-memory test double for persistent device token storage (allows full HTTP
/// integration coverage in `serve.rs` without requiring a live PostgreSQL instance).
#[cfg(test)]
pub(super) struct TestDeviceStore {
    rows: Mutex<Vec<(String, DeviceTokenRecord)>>,
}

#[cfg(test)]
impl TestDeviceStore {
    pub(super) fn new() -> Self {
        Self {
            rows: Mutex::new(Vec::new()),
        }
    }

    fn now_ms() -> i64 {
        super::auth_token::current_epoch_ms().unwrap_or(1_700_000_000_000)
    }

    fn verify(&self, hash_hex: &str) -> Option<DeviceTokenRecord> {
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        for (h, rec) in rows.iter_mut() {
            if h == hash_hex && rec.revoked_at_ms.is_none() {
                rec.last_seen_at_ms = Self::now_ms();
                return Some(rec.clone());
            }
        }
        None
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

    fn revoke(&self, id: &str) -> Result<DeviceTokenRecord, DeviceTokenError> {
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

/// Detects HTTPS termination via `X-Forwarded-Proto` or `Forwarded` headers.
pub(super) fn is_https_request(request: &Request) -> bool {
    if let Some(proto) = header(request, "X-Forwarded-Proto")
        && proto
            .split(',')
            .next()
            .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
    {
        return true;
    }
    header(request, "Forwarded").is_some_and(|fwd| {
        fwd.split(';')
            .any(|part| part.trim().eq_ignore_ascii_case("proto=https"))
    })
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

/// Whether `Origin` is present and names `Host`. A request that came over
/// HTTPS (`https_request`, [`is_https_request`]) is its own page's only from
/// an `https://` origin: an `http://` origin of the same host is a page
/// anyone on the network path can have written. A request not known to be
/// HTTPS takes either scheme, so a TLS proxy that forwards no scheme (and a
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

/// Verifies a `sd1.` device credential using the short-lived cache + reader pool (or test store).
pub(super) fn verify_device_credential(
    raw_token: &str,
    shared: &Shared,
    via_cookie: bool,
) -> Option<AuthPrincipal> {
    if !is_device_token_format(raw_token) {
        return None;
    }
    let token_hash = hash_device_token(raw_token);
    if let Some(cached) = shared.device_cache.get(&token_hash) {
        return Some(AuthPrincipal::from_device_record(&cached, via_cookie));
    }

    #[cfg(test)]
    if let Some(test_store) = &shared.test_devices {
        if let Some(record) = test_store.verify(&token_hash) {
            shared.device_cache.put(token_hash, record.clone());
            return Some(AuthPrincipal::from_device_record(&record, via_cookie));
        }
        return None;
    }

    let Ok(Some(pools)) = &shared.pools else {
        return None;
    };
    let slot = pools.reader.checkout_verified().ok()?;
    let record = match slot.verify_device_token(&token_hash) {
        Ok(Some(record)) => record,
        Ok(None) => return None,
        Err(err) => {
            if matches!(
                err,
                spawn_core::port::StoreError::Backend(_)
                    | spawn_core::port::StoreError::Unreachable(_)
            ) {
                slot.mark_broken();
            }
            return None;
        }
    };
    shared.device_cache.put(token_hash, record.clone());
    Some(AuthPrincipal::from_device_record(&record, via_cookie))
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
        && let Ok(principal) = super::access(&request, query, shared)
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
    use super::{
        DEVICE_COOKIE_NAME, DeviceAuthCache, build_clear_device_cookie_header,
        build_device_cookie_header, infer_device_label, origin_names_host, parse_auth_route,
    };
    use spawn_postgres::{DeviceTokenRecord, DeviceTokenRole};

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

    #[test]
    fn cache_eviction_invalidation_and_route_matching() {
        let cache = DeviceAuthCache::new();
        let rec = DeviceTokenRecord {
            id: "dev_0123456789abcdef".to_string(),
            label: "Tablet".to_string(),
            role: DeviceTokenRole::Operator,
            user_agent: None,
            created_at_ms: 100,
            last_seen_at_ms: 100,
            revoked_at_ms: None,
        };
        cache.put("a".repeat(64), rec.clone());
        assert_eq!(cache.get(&"a".repeat(64)), Some(rec));
        cache.invalidate_all();
        assert_eq!(cache.get(&"a".repeat(64)), None);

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
