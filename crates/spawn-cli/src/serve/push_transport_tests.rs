use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey, agree_ephemeral};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey as EcdsaPublicKey};
use serde_json::{Value, json};

use super::{PushRequest, b64url_decode, encrypt, vapid_jwt};
use crate::serve::push::{VapidKey, b64url};

struct HkdfLen(usize);

impl KeyType for HkdfLen {
    fn len(&self) -> usize {
        self.0
    }
}

#[test]
fn vapid_jwt_has_valid_es256_signature_and_claims() {
    let (public_b64, private_b64) = VapidKey::generate().expect("generate VAPID key");
    let key = VapidKey::load(&public_b64, &private_b64).expect("load VAPID key");
    let audience = "https://push.example";
    let jwt = vapid_jwt(&key, audience).expect("sign JWT");
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3, "JWT has header, claims and signature");

    let header: Value = serde_json::from_slice(&b64url_decode(parts[0]).expect("decode header"))
        .expect("header JSON");
    assert_eq!(header["alg"], "ES256");
    assert_eq!(header["typ"], "JWT");

    let claims: Value = serde_json::from_slice(&b64url_decode(parts[1]).expect("decode claims"))
        .expect("claims JSON");
    assert_eq!(claims["aud"], audience);
    assert_eq!(claims["sub"], "mailto:spawn-vapid@localhost");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let exp = claims["exp"].as_u64().expect("numeric exp");
    assert!(exp >= now + 12 * 3600 - 5);
    assert!(exp <= now + 12 * 3600 + 5);

    let public = b64url_decode(&key.public_b64).expect("decode public key");
    let verifier = EcdsaPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public);
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let signature = b64url_decode(parts[2]).expect("decode signature");
    verifier
        .verify(signing_input.as_bytes(), &signature)
        .expect("VAPID signature verifies with the matching public key");

    let mut tampered = signature;
    tampered[0] ^= 1;
    assert!(
        verifier
            .verify(signing_input.as_bytes(), &tampered)
            .is_err(),
        "one changed signature byte must fail verification"
    );
}

#[test]
fn aes128gcm_round_trips_with_independent_rfc8291_receiver() {
    let rng = SystemRandom::new();
    let receiver = EphemeralPrivateKey::generate(&ECDH_P256, &rng).expect("receiver key");
    let receiver_public = receiver
        .compute_public_key()
        .expect("receiver public key")
        .as_ref()
        .to_vec();
    let mut auth = [0u8; 16];
    rng.fill(&mut auth).expect("random auth secret");

    let payload = json!({
        "title": "Decision required",
        "body": "rfc8291-plaintext-marker must never be visible in the wire body",
        "task_id": 42,
    });
    let request = PushRequest {
        endpoint: "https://push.example/subscription".to_owned(),
        p256dh: b64url(&receiver_public),
        auth: b64url(&auth),
        payload: payload.clone(),
    };
    let encrypted = encrypt(&request).expect("RFC 8291 encryption");

    assert!(encrypted.len() > 86 + 16, "ciphertext includes a GCM tag");
    let salt = &encrypted[..16];
    assert_eq!(
        u32::from_be_bytes(encrypted[16..20].try_into().expect("rs bytes")),
        4096
    );
    assert_eq!(encrypted[20], 65, "idlen is the P-256 public key size");
    let sender_public = &encrypted[21..86];
    assert_eq!(sender_public[0], 0x04, "uncompressed P-256 point");

    let marker = b"rfc8291-plaintext-marker";
    assert!(
        !encrypted
            .windows(marker.len())
            .any(|window| window == marker),
        "the wire body must not contain plaintext"
    );

    let shared = agree_ephemeral(
        receiver,
        &UnparsedPublicKey::new(&ECDH_P256, sender_public),
        <[u8]>::to_vec,
    )
    .expect("receiver ECDH");

    // RFC 8291 section 3.4: auth-secret extraction, Web Push info, then a
    // second extraction with the salt from the 86-byte aes128gcm header.
    let prk_key = Salt::new(HKDF_SHA256, &auth).extract(&shared);
    let mut ikm = [0u8; 32];
    prk_key
        .expand(
            &[&b"WebPush: info\0"[..], &receiver_public, sender_public],
            HkdfLen(32),
        )
        .expect("Web Push IKM expansion")
        .fill(&mut ikm)
        .expect("32-byte IKM");
    let prk = Salt::new(HKDF_SHA256, salt).extract(&ikm);

    let mut cek = [0u8; 16];
    prk.expand(&[&b"Content-Encoding: aes128gcm\0"[..]], HkdfLen(16))
        .expect("CEK info")
        .fill(&mut cek)
        .expect("16-byte CEK");
    let mut nonce = [0u8; 12];
    prk.expand(&[&b"Content-Encoding: nonce\0"[..]], HkdfLen(12))
        .expect("nonce info")
        .fill(&mut nonce)
        .expect("12-byte nonce");

    let mut ciphertext = encrypted[86..].to_vec();
    let opening =
        LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).expect("receiver AES-128-GCM key"));
    let plaintext = opening
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::empty(),
            &mut ciphertext,
        )
        .expect("receiver decrypts and authenticates the payload");
    assert_eq!(plaintext.last(), Some(&0x02), "final record delimiter");
    let decoded: Value =
        serde_json::from_slice(&plaintext[..plaintext.len() - 1]).expect("plaintext JSON");
    assert_eq!(decoded, payload);
}

#[test]
fn audit60_push_endpoint_validation_blocks_ssrf_and_option_injection() {
    use super::{CurlTransport, PushTransport as _, origin_of};
    use crate::serve::push::{validate_endpoint, validate_push_keys};

    for good in [
        "https://push.example/a",
        "https://fcm.googleapis.com/fcm/send/abc?x=1",
        "https://[2001:db8::1]:443/x",
    ] {
        assert!(validate_endpoint(good).is_ok(), "expected allowed: {good}");
    }
    let overlong = format!("https://push.example/{}", "a".repeat(2048));
    for bad in [
        "",
        "--url",
        "file:///etc/passwd",
        "http://push.example/a",
        "https://user:pass@push.example/a",
        "https://push.example/a#frag",
        "https://push.example/a b",
        "https://push.example/a\nhttp://x",
        "https://localhost/a",
        "https://printer.local/a",
        "https://127.0.0.1/a",
        "https://10.0.0.1/a",
        "https://172.16.0.1/a",
        "https://192.168.1.1/a",
        "https://169.254.169.254/latest",
        "https://[::1]/a",
        "https://[fe80::1]/a",
        "https://[fc00::1]/a",
        "https://[::ffff:127.0.0.1]/a",
        "https://2130706433/a",
        "https://0x7f000001/a",
        overlong.as_str(),
    ] {
        assert!(
            validate_endpoint(bad).is_err(),
            "expected rejection: {bad:?}"
        );
    }
    assert!(validate_push_keys(&"A".repeat(87), &"B".repeat(22)).is_ok());
    assert!(validate_push_keys(&"A".repeat(257), &"B".repeat(22)).is_err());
    assert!(validate_push_keys(&"A".repeat(87), &"B".repeat(129)).is_err());
    assert!(validate_push_keys("not base64!", &"B".repeat(22)).is_err());
    assert_eq!(
        origin_of("https://push.example/a/b?x=1").unwrap(),
        "https://push.example"
    );
    assert!(origin_of("http://push.example/a").is_err());
    assert!(origin_of("https://127.0.0.1/a").is_err());

    let (public, private) = VapidKey::generate().unwrap();
    let transport = CurlTransport::new(VapidKey::load(&public, &private).unwrap());
    let request = PushRequest {
        endpoint: "https://127.0.0.1/a".into(),
        p256dh: "A".repeat(87),
        auth: "B".repeat(22),
        payload: json!({}),
    };
    assert!(transport.send(&request).is_err());
}

#[test]
fn audit87_push_blocks_extended_ipv6_ipv4_and_resolution() {
    use super::{curl_args, resolve_arg, verify_resolved};
    use crate::serve::push::{blocked_ip, validate_endpoint};

    for bad in [
        "https://[64:ff9b::7f00:1]/a",
        "https://[64:ff9b:1::1]/a",
        "https://[::ffff:8.8.8.8]/a",
        "https://[::ffff:0:8.8.8.8]/a",
        "https://[2002:7f00:1::]/a",
        "https://[2001:0:1234::]/a",
        "https://[::127.0.0.1]/a",
        "https://[fec0::1]/a",
        "https://192.0.0.1/a",
        "https://198.18.0.1/a",
        "https://198.19.255.254/a",
        "https://192.88.99.1/a",
        "https://168.63.129.16/a",
    ] {
        assert!(validate_endpoint(bad).is_err(), "expected blocked: {bad}");
    }
    for blocked in [
        "64:ff9b::7f00:1",
        "64:ff9b:1::1",
        "::ffff:8.8.8.8",
        "::ffff:0:8.8.8.8",
        "2002:7f00:1::",
        "2001:0:1234::",
        "::127.0.0.1",
        "fec0::1",
    ] {
        let ip: std::net::IpAddr = blocked.parse().unwrap();
        assert!(blocked_ip(ip), "expected blocked ip: {blocked}");
    }
    for blocked in [
        "192.0.0.1",
        "198.18.0.1",
        "198.19.255.254",
        "192.88.99.1",
        "168.63.129.16",
    ] {
        let ip: std::net::IpAddr = blocked.parse().unwrap();
        assert!(blocked_ip(ip), "expected blocked ip: {blocked}");
    }
    let public: std::net::IpAddr = "203.0.113.10".parse().unwrap();
    assert!(!blocked_ip(public));
    assert_eq!(verify_resolved(&[public]).unwrap(), public);
    let blocked: std::net::IpAddr = "168.63.129.16".parse().unwrap();
    assert!(
        verify_resolved(&[public, blocked]).is_err(),
        "ANY blocked IP rejects"
    );
    assert!(verify_resolved(&[]).is_err());
    assert_eq!(
        resolve_arg("push.example", 443, public),
        "push.example:443:203.0.113.10"
    );
    let v6: std::net::IpAddr = "2001:db8::1".parse().unwrap();
    assert_eq!(
        resolve_arg("push.example", 8443, v6),
        "push.example:8443:[2001:db8::1]"
    );
    assert_eq!(
        resolve_arg("2001:db8::1", 443, v6),
        "[2001:db8::1]:443:[2001:db8::1]"
    );
    let args = curl_args(
        "https://push.example/a",
        "push.example:443:203.0.113.10",
        "vapid t=x",
    );
    let pair = |flag: &str| {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].as_str())
    };
    assert_eq!(pair("--resolve"), Some("push.example:443:203.0.113.10"));
    assert_eq!(pair("--noproxy"), Some("*"));
    assert_eq!(
        args.last().map(String::as_str),
        Some("https://push.example/a")
    );
}
