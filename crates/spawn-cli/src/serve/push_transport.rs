//! Standard Web Push transport: VAPID JWT, RFC 8291 `aes128gcm` encryption and
//! the curl subprocess sender, plus claim/dispatch state transitions.

use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde_json::{Value, json};
use spawn_postgres::{PostgresStore, PushClaim};

use super::push::{
    VapidKey, b64url, blocked_ip, endpoint_host_port, ensure_vapid, validate_endpoint,
    validate_push_keys,
};

const TTL_SECS: u64 = 2_419_200;
const VAPID_SUB: &str = "mailto:spawn-vapid@localhost";

struct HkdfLen(usize);

impl KeyType for HkdfLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// One push request handed to a transport.
#[derive(Debug, Clone)]
pub(crate) struct PushRequest {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub payload: Value,
}

/// Delivery outcome used by the state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendStatus {
    Delivered,
    Gone,
    Retry,
}

/// Closed sink seam: a later IM channel is another implementation/variant.
pub(crate) trait PushTransport: Send + Sync {
    fn send(&self, request: &PushRequest) -> Result<SendStatus, String>;
}

/// Closed outbound sink ADT. Only zero-credential standard Web Push ships; a
/// later IM sink is a new variant here, not a rewrite of the pipeline.
pub(crate) enum PushSink {
    WebPush(CurlTransport),
}

impl PushTransport for PushSink {
    fn send(&self, request: &PushRequest) -> Result<SendStatus, String> {
        match self {
            Self::WebPush(transport) => transport.send(request),
        }
    }
}

fn vapid_jwt(key: &VapidKey, aud: &str) -> Result<String, String> {
    let rng = SystemRandom::new();
    let keypair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &key.private_der, &rng)
            .map_err(|e| format!("load VAPID key: {e}"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let header = b64url(json!({"alg": "ES256", "typ": "JWT"}).to_string().as_bytes());
    let claims = b64url(
        json!({"aud": aud, "exp": now + 12 * 3600, "sub": VAPID_SUB})
            .to_string()
            .as_bytes(),
    );
    let input = format!("{header}.{claims}");
    let signature = keypair
        .sign(&rng, input.as_bytes())
        .map_err(|e| format!("sign VAPID JWT: {e}"))?;
    Ok(format!("{input}.{}", b64url(signature.as_ref())))
}

fn origin_of(endpoint: &str) -> Result<String, String> {
    validate_endpoint(endpoint)?;
    let host = endpoint
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?']).next())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "push endpoint has no https origin".to_owned())?;
    Ok(format!("https://{host}"))
}

/// Encrypt JSON payload with RFC 8291 (`aes128gcm`).
fn encrypt(request: &PushRequest) -> Result<Vec<u8>, String> {
    let peer = b64url_decode(&request.p256dh)?;
    let auth = b64url_decode(&request.auth)?;
    if peer.len() != 65 || auth.len() != 16 {
        return Err("invalid subscription key lengths".to_owned());
    }
    let rng = SystemRandom::new();
    let ephemeral = EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|e| format!("ephemeral key: {e}"))?;
    let public = ephemeral
        .compute_public_key()
        .map_err(|e| format!("ephemeral public key: {e}"))?;
    let peer_key = UnparsedPublicKey::new(&ECDH_P256, peer.as_slice());
    let shared = agree_ephemeral(ephemeral, &peer_key, |secret: &[u8]| secret.to_vec())
        .map_err(|e| format!("ECDH: {e}"))?;

    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(|e| format!("salt rng: {e}"))?;
    let prk_key = Salt::new(HKDF_SHA256, &auth).extract(&shared);
    let mut ikm = [0u8; 32];
    prk_key
        .expand(
            &[b"WebPush: info\0", peer.as_slice(), public.as_ref()],
            HkdfLen(32),
        )
        .map_err(|e| format!("HKDF webpush info: {e}"))?
        .fill(&mut ikm)
        .map_err(|e| format!("HKDF ikm fill: {e}"))?;
    let prk = Salt::new(HKDF_SHA256, &salt).extract(&ikm);
    let cek = prk
        .expand(&[b"Content-Encoding: aes128gcm\0"], HkdfLen(16))
        .map_err(|e| format!("HKDF cek: {e}"))?;
    let mut key = [0u8; 16];
    cek.fill(&mut key)
        .map_err(|e| format!("HKDF cek fill: {e}"))?;
    let nonce_okm = prk
        .expand(&[b"Content-Encoding: nonce\0"], HkdfLen(12))
        .map_err(|e| format!("HKDF nonce: {e}"))?;
    let mut nonce = [0u8; 12];
    nonce_okm
        .fill(&mut nonce)
        .map_err(|e| format!("HKDF nonce fill: {e}"))?;

    let mut plaintext = request.payload.to_string().into_bytes();
    plaintext.push(0x02); // RFC 8188 final-record delimiter.
    let unbound = UnboundKey::new(&AES_128_GCM, &key).map_err(|e| format!("aead key: {e}"))?;
    let sealing = LessSafeKey::new(unbound);
    sealing
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut plaintext,
        )
        .map_err(|e| format!("encrypt: {e}"))?;

    let key_id_len =
        u8::try_from(public.as_ref().len()).map_err(|_| "ephemeral key id too long".to_owned())?;
    let mut header = Vec::with_capacity(86);
    header.extend_from_slice(&salt);
    header.extend_from_slice(&4096u32.to_be_bytes());
    header.push(key_id_len);
    header.extend_from_slice(public.as_ref());
    header.extend_from_slice(&plaintext);
    Ok(header)
}

fn b64url_decode(value: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value.trim())
        .map_err(|e| format!("decode push key: {e}"))
}

/// Production transport: the `curl` binary (same outbound pattern as S3
/// offload); no new HTTP/TLS dependency.
pub(crate) struct CurlTransport {
    vapid: VapidKey,
}

impl CurlTransport {
    pub(crate) fn new(vapid: VapidKey) -> Self {
        Self { vapid }
    }
}

fn resolve_arg(host: &str, port: u16, ip: core::net::IpAddr) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let ip = match ip {
        core::net::IpAddr::V4(v4) => v4.to_string(),
        core::net::IpAddr::V6(v6) => format!("[{v6}]"),
    };
    format!("{host}:{port}:{ip}")
}

fn verify_resolved(addrs: &[core::net::IpAddr]) -> Result<core::net::IpAddr, String> {
    if addrs.iter().any(|ip| blocked_ip(*ip)) {
        return Err("push endpoint resolves to a blocked address".to_owned());
    }
    addrs
        .first()
        .copied()
        .ok_or_else(|| "push endpoint resolved to no address".to_owned())
}

fn curl_args(endpoint: &str, resolve: &str, authorization: &str) -> Vec<String> {
    vec![
        "-q".into(),
        "-sS".into(),
        "--proto".into(),
        "=https".into(),
        "--proto-redir".into(),
        "=https".into(),
        "--max-redirs".into(),
        "0".into(),
        "--noproxy".into(),
        "*".into(),
        "--resolve".into(),
        resolve.into(),
        "-o".into(),
        "/dev/null".into(),
        "-w".into(),
        "%{http_code}".into(),
        "--max-time".into(),
        "30".into(),
        "-X".into(),
        "POST".into(),
        "-H".into(),
        format!("Authorization: {authorization}"),
        "-H".into(),
        format!("TTL: {TTL_SECS}"),
        "-H".into(),
        "Content-Type: application/octet-stream".into(),
        "-H".into(),
        "Content-Encoding: aes128gcm".into(),
        "--data-binary".into(),
        "@-".into(),
        "--".into(),
        endpoint.into(),
    ]
}

impl PushTransport for CurlTransport {
    fn send(&self, request: &PushRequest) -> Result<SendStatus, String> {
        validate_push_keys(&request.p256dh, &request.auth)?;
        let (host, port) = endpoint_host_port(&request.endpoint)?;
        let ip = verify_resolved(&spawn_core::bridge::resolve_host_addresses(&host, port)?)?;
        let resolve = resolve_arg(&host, port, ip);
        let body = encrypt(request)?;
        let jwt = vapid_jwt(&self.vapid, &origin_of(&request.endpoint)?)?;
        let authorization = format!("vapid t={jwt}, k={}", self.vapid.public_b64);
        let args = curl_args(&request.endpoint, &resolve, &authorization);
        let mut child = Command::new("curl")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn curl: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin
                .write_all(&body)
                .map_err(|e| format!("curl stdin: {e}"))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("wait curl: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "curl failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let code: u16 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(0);
        Ok(match code {
            200..=299 => SendStatus::Delivered,
            404 | 410 => SendStatus::Gone,
            _ => SendStatus::Retry,
        })
    }
}

/// Claim pending deliveries, send them and record the outcome.
pub(crate) fn deliver_pending(writer: &PostgresStore, transport: &dyn PushTransport) -> usize {
    let claims: Vec<PushClaim> = match writer.push_claim(20) {
        Ok(claims) => claims,
        Err(_) => return 0,
    };
    let mut sent = 0;
    for claim in claims {
        let request = PushRequest {
            endpoint: claim.endpoint,
            p256dh: claim.p256dh,
            auth: claim.auth,
            payload: claim.payload,
        };
        let outcome = transport.send(&request);
        let marked = match outcome {
            Ok(SendStatus::Delivered) => writer.push_mark(claim.id, "sent"),
            Ok(SendStatus::Gone) => writer.push_mark(claim.id, "gone"),
            _ => {
                if claim.attempts >= 5 {
                    writer.push_mark(claim.id, "failed")
                } else {
                    writer.push_requeue(claim.id)
                }
            }
        };
        if marked.is_ok() && matches!(outcome, Ok(SendStatus::Delivered)) {
            sent += 1;
        }
    }
    sent
}

/// Background sender loop: claims the outbox and dispatches via Web Push.
pub(crate) fn start_sender_loop(pools: Option<std::sync::Arc<super::ipc::ServePools>>) {
    let Some(pools) = pools else { return };
    let Some(human) = pools.human.clone() else {
        eprintln!("serve: web push sender disabled (no writes pool)");
        return;
    };
    std::thread::Builder::new()
        .name("serve-push-sender".to_owned())
        .spawn(move || {
            let vapid = match ensure_vapid(&human) {
                Ok(key) => key,
                Err(error) => {
                    eprintln!("serve: web push VAPID unavailable: {error}");
                    return;
                }
            };
            let transport = PushSink::WebPush(CurlTransport::new(vapid));
            loop {
                if let Ok(conn) = human.checkout_verified() {
                    deliver_pending(&conn, &transport);
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
        })
        .ok();
}

#[cfg(test)]
#[path = "push_transport_tests.rs"]
mod tests;

#[cfg(test)]
mod audit102_tests {
    use super::curl_args;

    #[test]
    fn curl_isolated() {
        let a = curl_args("https://x/a", "x:443:203.0.113.10", "t");
        let has = |f: &str, v: &str| a.windows(2).any(|w| w[0] == f && w[1] == v);
        assert_eq!(a[0], "-q");
        assert!(has("--proto-redir", "=https") && has("--max-redirs", "0"));
    }
}
