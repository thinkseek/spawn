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
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for slot in &mut payload {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *slot = (state & 0xff) as u8;
    }
    let sealed = seal(&pk, &payload).unwrap();
    assert_eq!(sealed[4], 0, "incompressible payload must stay raw");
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

fn from_hex(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0);
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn srw1_gzip_compresses_jsonl_and_skips_incompressible() {
    let sk = ArchiveSecretKey::generate().unwrap();
    let pk = sk.public_key();
    let line =
        b"{\"role\":\"assistant\",\"content\":\"repeat-for-gzip-golden-vector-0123456789\"}\n";
    let plain = line.repeat(64);
    let sealed = seal(&pk, &plain).unwrap();
    assert_eq!(sealed[4], SRW1_FLAG_GZIP);
    assert!(
        sealed.len() * 3 < plain.len(),
        "expected strong gzip ratio: sealed={} plain={}",
        sealed.len(),
        plain.len()
    );
    assert_eq!(open(&sk, &sealed).unwrap(), plain);

    let tiny = b"hi";
    let sealed_tiny = seal(&pk, tiny).unwrap();
    assert_eq!(sealed_tiny[4], 0);
    assert_eq!(open(&sk, &sealed_tiny).unwrap(), tiny);

    let mut flag_tampered = sealed.clone();
    flag_tampered[4] = 0;
    assert!(open(&sk, &flag_tampered).is_err());
}

#[test]
fn srw1_gzip_cross_language_golden_vector() {
    let recipient_priv =
        from_hex32("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let eph_priv = from_hex32("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
    let sk = ArchiveSecretKey::from_bytes(recipient_priv);
    let pk = sk.public_key();
    let msg =
        b"{\"role\":\"assistant\",\"content\":\"repeat-for-gzip-golden-vector-0123456789\"}\n"
            .repeat(8);
    let gz = from_hex(
        "1f8b08000000000000ffab562acacf4955b2524a2c2ece2c2e49cc2b51d2514acecf2b4905b2ac948a520b52134b74d3f28b74d3ab320b74d3f3735252f374cb52934b8042068646c626a666e616964ab55cd5a3268d9ac4050025c292c050020000",
    );
    let sealed =
        seal_with_flags_deterministic(&pk, &gz, SRW1_FLAG_GZIP, eph_priv, [0x11, 0x22, 0x33, 0x44])
            .unwrap();
    assert_eq!(sealed[4], SRW1_FLAG_GZIP);
    assert_eq!(open(&sk, &sealed).unwrap(), msg);
    assert_eq!(
        hex_lower(&sealed),
        "5352573101000000300c9c9603b92a4bde9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f11223344000000720f33c142548edd3d09e5536018e49c0bd98849aea66b4266207b1fd91c35fa96831f3f200fe36e2d298e80792ba4cb7ba398800b4ac6f8470c38f91e7d09a507bdcc3974a3299c4e62bbe3128f57df8798067f249fb9c40bd7c7599e9cf94615b613123f61c57e9675cf17784116a71f9a09"
    );

    let mut bad_flag = sealed.clone();
    bad_flag[4] = 0x02;
    assert!(open(&sk, &bad_flag).is_err());

    let mut flipped = sealed;
    flipped[4] ^= SRW1_FLAG_GZIP;
    assert!(open(&sk, &flipped).is_err());
}

#[test]
fn srw1_gzip_rejects_decompression_bomb_and_trailing_bytes() {
    let sk = ArchiveSecretKey::generate().unwrap();
    let pk = sk.public_key();
    let mut enc = GzBuilder::new().write(Vec::new(), Compression::fast());
    let zeros = vec![0u8; 64 * 1024];
    let mut written = 0usize;
    while written < MAX_SRW1_DECOMPRESSED_BYTES + 1 {
        let take = (MAX_SRW1_DECOMPRESSED_BYTES + 1 - written).min(zeros.len());
        enc.write_all(&zeros[..take]).unwrap();
        written += take;
    }
    let bomb_gz = enc.finish().unwrap();
    assert!(bomb_gz.len() < 128 * 1024, "bomb gz should be small");
    let sealed_bomb = seal_with_flags(&pk, &bomb_gz, SRW1_FLAG_GZIP).unwrap();
    let err = open(&sk, &sealed_bomb).unwrap_err();
    assert!(err.contains("exceeds limit"), "unexpected error: {err}");

    let mut gz_with_trailing = from_hex(
        "1f8b08000000000000ffab562acacf4955b2524a2c2ece2c2e49cc2b51d2514acecf2b4905b2ac948a520b52134b74d3f28b74d3ab320b74d3f3735252f374cb52934b8042068646c626a666e616964ab55cd5a3268d9ac4050025c292c050020000",
    );
    gz_with_trailing.extend_from_slice(b"junk");
    let sealed_trailing = seal_with_flags(&pk, &gz_with_trailing, SRW1_FLAG_GZIP).unwrap();
    assert!(open(&sk, &sealed_trailing).is_err());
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
