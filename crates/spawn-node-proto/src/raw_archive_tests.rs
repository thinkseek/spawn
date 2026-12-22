use super::*;
use ring::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};

fn from_hex32(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (idx, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let text = std::str::from_utf8(chunk).unwrap();
        out[idx] = u8::from_str_radix(text, 16).unwrap();
    }
    out
}

#[test]
fn rfc7748_official_vectors() {
    let scalar1 = from_hex32("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4");
    let u1 = from_hex32("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c");
    let want1 = from_hex32("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552");
    assert_eq!(x25519(scalar1, u1), want1);

    let scalar2 = from_hex32("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d");
    let u2 = from_hex32("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493");
    let want2 = from_hex32("95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957");
    assert_eq!(x25519(scalar2, u2), want2);

    let alice_priv = from_hex32("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let alice_pub_want =
        from_hex32("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
    let bob_priv = from_hex32("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
    let bob_pub_want =
        from_hex32("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
    let shared_want =
        from_hex32("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    let alice_pub = x25519(alice_priv, BASEPOINT_U);
    let bob_pub = x25519(bob_priv, BASEPOINT_U);
    assert_eq!(alice_pub, alice_pub_want);
    assert_eq!(bob_pub, bob_pub_want);
    assert_eq!(x25519(alice_priv, bob_pub), shared_want);
    assert_eq!(x25519(bob_priv, alice_pub), shared_want);
}

#[test]
fn x25519_matches_ring_ephemeral_agreement() {
    let rng = SystemRandom::new();
    let recipient = ArchiveSecretKey::generate().unwrap();
    let recipient_pub = recipient.public_key();
    for _ in 0..8 {
        let eph = EphemeralPrivateKey::generate(&X25519, &rng).unwrap();
        let eph_pub_bytes: [u8; 32] = eph
            .compute_public_key()
            .unwrap()
            .as_ref()
            .try_into()
            .unwrap();
        let ring_shared: [u8; 32] = agree_ephemeral(
            eph,
            &UnparsedPublicKey::new(&X25519, recipient_pub.0),
            |material| material.try_into().unwrap(),
        )
        .unwrap();
        assert_eq!(x25519(recipient.0, eph_pub_bytes), ring_shared);
    }
}

#[test]
fn srw1_roundtrip_multichunk_and_tamper_rejection() {
    let sk = ArchiveSecretKey::generate().unwrap();
    let pk = sk.public_key();
    assert_eq!(ArchivePublicKey::parse(&pk.encode()).unwrap(), pk);
    assert_eq!(
        ArchiveSecretKey::parse(&sk.encode()).unwrap().public_key(),
        pk
    );

    let mut payload = vec![0u8; SRW1_CHUNK_PLAIN_BYTES * 2 + 137];
    for (idx, slot) in payload.iter_mut().enumerate() {
        *slot = u8::try_from(idx % 251).unwrap();
    }
    let sealed = seal(&pk, &payload).unwrap();
    assert_eq!(inspect_srw1_header(&sealed).unwrap(), pk.key_id());
    assert_eq!(open(&sk, &sealed).unwrap(), payload);

    let mut tampered = sealed.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert!(open(&sk, &tampered).is_err());

    let first_ct_len = u32::from_be_bytes(sealed[52..56].try_into().unwrap()) as usize;
    assert!(open(&sk, &sealed[..56 + first_ct_len]).is_err());

    let other = ArchiveSecretKey::generate().unwrap();
    assert!(open(&other, &sealed).is_err());
}

#[test]
fn deterministic_cross_language_golden_vector() {
    let recipient_priv =
        from_hex32("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let eph_priv = from_hex32("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
    let sk = ArchiveSecretKey::from_bytes(recipient_priv);
    let pk = sk.public_key();
    let msg = b"{\"role\":\"user\",\"content\":\"secret-token-sk-12345 verbatim\"}\n";
    let sealed = seal_deterministic(&pk, msg, eph_priv, [0x11, 0x22, 0x33, 0x44]).unwrap();
    assert_eq!(open(&sk, &sealed).unwrap(), msg);
    assert_eq!(&sealed[..4], b"SRW1");
    assert_eq!(hex_lower(&sealed[8..16]), "300c9c9603b92a4b");
    assert_eq!(
        hex_lower(&sealed),
        "5352573100000000300c9c9603b92a4bde9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f112233440000004b6b9abb2d38ebff072b6f8b53400c7f60ef557590ef2bf8683410a0972e95cea860a47b026f3fefcac8f1ba190bdb8a88277686ba80809a5efdb6809a861328e5aad081dc44df1a7ff905a5"
    );
}

#[test]
fn derive_from_seed_is_deterministic_and_roundtrips() {
    assert!(ArchiveSecretKey::derive_from_seed(b"too-short").is_err());
    let seed = b"existing-owner-backup-key-material-32bytes!";
    let sk1 = ArchiveSecretKey::derive_from_seed(seed).unwrap();
    let sk2 = ArchiveSecretKey::derive_from_seed(seed).unwrap();
    assert_eq!(sk1.public_key(), sk2.public_key());
    let sealed = seal(&sk1.public_key(), b"verbatim-turn").unwrap();
    assert_eq!(open(&sk2, &sealed).unwrap(), b"verbatim-turn");
}
