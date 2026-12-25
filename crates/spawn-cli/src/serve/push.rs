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
