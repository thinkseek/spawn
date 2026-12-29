//! Browser Web Push registration layer: owner opt-in, subscription
//! persistence and server-generated VAPID identity. The terminal-event fan-out
//! and RFC 8291 transport live in `push_events`.

use base64::Engine;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use serde_json::{Value, json};

use super::answers;
use super::ipc::{RoleConnPool, ServePools, with_write};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
const MAX_ENDPOINT_LEN: usize = 2048;
const MAX_P256DH_LEN: usize = 256;
const MAX_AUTH_LEN: usize = 128;

fn blocked_ipv4(ip: core::net::Ipv4Addr) -> bool {
    let [a, b, c, d] = ip.octets();
    matches!(a, 0 | 10 | 127)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 168)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && matches!(b, 18 | 19))
        || [168, 63, 129, 16] == [a, b, c, d]
        || a >= 224
}

fn blocked_ipv6(ip: core::net::Ipv6Addr) -> bool {
    let s = ip.segments();
    (ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || ip.is_multicast())
        || (s[0] & 0xffc0) == 0xfec0
        || s[0] == 0x2002
        || (s[0] == 0x2001 && s[1] == 0)
        || (s[0] == 0x64 && s[1] == 0xff9b && (s[2] == 1 || s[2..6].iter().all(|&x| x == 0)))
        || s[..6].iter().all(|&x| x == 0)
        || (s[..5].iter().all(|&x| x == 0) && s[5] == 0xffff)
        || (s[..4].iter().all(|&x| x == 0) && s[4] == 0xffff && s[5] == 0)
}

pub(crate) fn blocked_ip(ip: core::net::IpAddr) -> bool {
    match ip {
        core::net::IpAddr::V4(v4) => blocked_ipv4(v4),
        core::net::IpAddr::V6(v6) => blocked_ipv6(v6),
    }
}

fn blocked_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    let is_local = |s: &str| h == s || h.ends_with(&format!(".{s}"));
    if is_local("localhost") || is_local("local") {
        return true;
    }
    if let Ok(v6) = h.parse::<core::net::Ipv6Addr>() {
        return blocked_ipv6(v6);
    }
    if let Ok(v4) = h.parse::<core::net::Ipv4Addr>() {
        return blocked_ipv4(v4);
    }
    let odd =
        |l: &str| !l.is_empty() && (l.bytes().all(|b| b.is_ascii_digit()) || l.starts_with("0x"));
    h.split('.').all(odd)
}

fn endpoint_authority(endpoint: &str) -> Result<(&str, u16), String> {
    let bad = || "invalid push endpoint".to_owned();
    if endpoint.is_empty()
        || endpoint.len() > MAX_ENDPOINT_LEN
        || !endpoint.starts_with("https://")
        || endpoint.starts_with('-')
        || !endpoint
            .chars()
            .all(|c| !c.is_control() && !c.is_whitespace())
        || endpoint.contains(['@', '#', '\\'])
    {
        return Err(bad());
    }
    let auth = endpoint[8..].split(['/', '?']).next().unwrap_or("");
    let bracketed = auth.starts_with('[');
    let (host, port) = if let Some(rest) = auth.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(bad)?;
        let port = tail.strip_prefix(':');
        if !tail.is_empty() && port.is_none() {
            return Err(bad());
        }
        (host, port)
    } else if let Some((host, port)) = auth.rsplit_once(':') {
        (host, Some(port))
    } else {
        (auth, None)
    };
    let port = match port {
        Some(p) if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) => return Err(bad()),
        Some(p) => p.parse::<u16>().map_err(|_| bad())?,
        None => 443,
    };
    if host.is_empty()
        || (!bracketed && host.contains(':'))
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
        || blocked_host(host)
    {
        return Err(bad());
    }
    Ok((host, port))
}

/// Return the bare host (IPv6 without brackets) and port of a validated endpoint.
pub(crate) fn endpoint_host_port(endpoint: &str) -> Result<(String, u16), String> {
    endpoint_authority(endpoint).map(|(host, port)| (host.to_owned(), port))
}

/// Validate a Web Push endpoint before storage or outbound curl use.
pub(crate) fn validate_endpoint(endpoint: &str) -> Result<(), String> {
    endpoint_authority(endpoint).map(|_| ())
}

pub(crate) fn validate_push_keys(p256dh: &str, auth: &str) -> Result<(), String> {
    let ok = |s: &str, max: usize| {
        (8..=max).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if ok(p256dh, MAX_P256DH_LEN) && ok(auth, MAX_AUTH_LEN) {
        Ok(())
    } else {
        Err("push keys must be base64url and within length limits".to_owned())
    }
}

pub(crate) fn b64url(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

/// Persisted VAPID application-server identity. The private DER never leaves
/// the server; only `public_b64` is sent to browsers.
pub(crate) struct VapidKey {
    pub(crate) public_b64: String,
    pub(crate) private_der: Vec<u8>,
}

impl VapidKey {
    pub(crate) fn load(public_b64: &str, private_der_b64: &str) -> Result<Self, String> {
        let der = B64
            .decode(private_der_b64)
            .map_err(|e| format!("decode VAPID key: {e}"))?;
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &SystemRandom::new())
            .map_err(|e| format!("invalid VAPID private key: {e}"))?;
        Ok(Self {
            public_b64: public_b64.to_owned(),
            private_der: der,
        })
    }

    pub(crate) fn generate() -> Result<(String, String), String> {
        let rng = SystemRandom::new();
        let document = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|e| format!("generate VAPID key: {e}"))?;
        let keypair = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            document.as_ref(),
            &SystemRandom::new(),
        )
        .map_err(|e| format!("load generated VAPID key: {e}"))?;
        let public = b64url(keypair.public_key().as_ref());
        let private = b64url(document.as_ref());
        Ok((public, private))
    }
}

/// Load the persisted VAPID key or generate and store the first one.
pub(crate) fn ensure_vapid(human: &std::sync::Arc<RoleConnPool>) -> Result<VapidKey, String> {
    let existing = with_write(human, |store| store.push_human("vapid_get", &json!({})))
        .map_err(|(status, msg)| format!("vapid_get {status}: {msg}"))?;
    if let (Some(public), Some(private)) = (
        existing["public_key"].as_str(),
        existing["private_pkcs8"].as_str(),
    ) {
        return VapidKey::load(public, private);
    }
    let (public, private) = VapidKey::generate()?;
    with_write(human, |store| {
        store.push_human(
            "vapid_put",
            &json!({"public_key": public, "private_pkcs8": private}),
        )
    })
    .map_err(|(status, msg)| format!("vapid_put {status}: {msg}"))?;
    VapidKey::load(&public, &private)
}

/// Provision the VAPID identity once at serve startup (best effort).
pub(crate) fn provision_background(pools: Option<std::sync::Arc<ServePools>>) {
    let Some(pools) = pools else { return };
    let Some(human) = pools.human.clone() else {
        return;
    };
    std::thread::Builder::new()
        .name("serve-push-vapid".to_owned())
        .spawn(move || match ensure_vapid(&human) {
            Ok(key) => eprintln!(
                "serve: web push VAPID ready (public {} B, private {} B)",
                key.public_b64.len(),
                key.private_der.len()
            ),
            Err(error) => eprintln!("serve: web push VAPID unavailable: {error}"),
        })
        .ok();
}

pub(crate) fn config_answer(owner: &str) -> answers::Answer {
    let value = match super::open_store() {
        Ok(store) => match store.push_status(owner) {
            Ok(status) => json!({
                "enabled": status.enabled,
                "vapid_public_key": status.vapid_public_key,
                "subscriptions": status.subscriptions,
            }),
            Err(error) => {
                return answers::Answer::new(
                    500,
                    json!({"error": error.to_string()}).to_string(),
                    None,
                );
            }
        },
        Err(error) => return answers::Answer::new(500, json!({"error": error}).to_string(), None),
    };
    answers::Answer::new(200, value.to_string(), None)
}

fn parse_body(body: &[u8]) -> Result<Value, (u16, String)> {
    serde_json::from_slice(body).map_err(|e| (400, format!("push body is not JSON: {e}")))
}

fn human_write(
    human: Result<&std::sync::Arc<RoleConnPool>, &(u16, String)>,
    op: &str,
    payload: &Value,
) -> Result<(u16, Value), (u16, String)> {
    let pool = human.map_err(Clone::clone)?;
    let value = with_write(pool, |store| store.push_human(op, payload))?;
    Ok((200, value))
}

pub(crate) fn set_enabled(
    body: &[u8],
    owner: &str,
    human: Result<&std::sync::Arc<RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let value = parse_body(body)?;
    let enabled = value
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| (400, "enabled must be a boolean".to_owned()))?;
    human_write(
        human,
        "set_enabled",
        &json!({"owner": owner, "enabled": enabled}),
    )
}

pub(crate) fn subscribe(
    body: &[u8],
    owner: &str,
    human: Result<&std::sync::Arc<RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let value = parse_body(body)?;
    let endpoint = value.get("endpoint").and_then(Value::as_str).unwrap_or("");
    let p256dh = value
        .pointer("/keys/p256dh")
        .and_then(Value::as_str)
        .unwrap_or("");
    let auth = value
        .pointer("/keys/auth")
        .and_then(Value::as_str)
        .unwrap_or("");
    if endpoint.is_empty() || p256dh.is_empty() || auth.is_empty() {
        return Err((
            400,
            "endpoint and keys.p256dh/keys.auth are required".to_owned(),
        ));
    }
    validate_endpoint(endpoint).map_err(|e| (400, e))?;
    validate_push_keys(p256dh, auth).map_err(|e| (400, e))?;
    human_write(
        human,
        "register",
        &json!({"owner": owner, "endpoint": endpoint,
                "keys": {"p256dh": p256dh, "auth": auth}}),
    )
}

pub(crate) fn unsubscribe(
    body: &[u8],
    owner: &str,
    human: Result<&std::sync::Arc<RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let value = parse_body(body)?;
    let endpoint = value.get("endpoint").and_then(Value::as_str).unwrap_or("");
    if endpoint.is_empty() {
        return Err((400, "endpoint is required".to_owned()));
    }
    human_write(
        human,
        "unregister",
        &json!({"owner": owner, "endpoint": endpoint}),
    )
}
