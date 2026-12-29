//! `SRW1` source-encrypted verbatim raw session container:
//! pure-Rust constant-time RFC 7748 X25519 + `ring` HKDF-SHA256 + chunked AES-256-GCM.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flate2::bufread::GzDecoder;
use flate2::{Compression, GzBuilder};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use ring::rand::{SecureRandom as _, SystemRandom};

pub use spawn_core::node_proto::raw_archive::*;

const HKDF_INFO: &[u8] = b"spawn-raw-session-v1";
const TAG_LEN: usize = 16;
const BASEPOINT_U: [u8; 32] = [
    9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// 32-byte X25519 public sealing key (`srw1pub_...`, non-secret).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ArchivePublicKey(pub [u8; 32]);

impl std::fmt::Debug for ArchivePublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ArchivePublicKey({})", self.key_id())
    }
}

impl ArchivePublicKey {
    /// Parses `srw1pub_<43 base64url chars>`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let arr = decode_key32(raw, SRW1_PUBKEY_PREFIX, "public")?;
        if is_all_zero(&arr) {
            return Err("archive public key must be non-zero".into());
        }
        Ok(Self(arr))
    }

    /// Formats as `srw1pub_<43 base64url chars>`.
    pub fn encode(&self) -> String {
        format!("{SRW1_PUBKEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(self.0))
    }

    /// 8-byte key identifier (`sha256(pub)[..8]`).
    pub fn key_id_bytes(&self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out.copy_from_slice(&digest(&SHA256, &self.0).as_ref()[..8]);
        out
    }

    /// 16 lowercase hex key identifier (`sha256(pub)[..8]`).
    pub fn key_id(&self) -> String {
        hex_lower(&self.key_id_bytes())
    }
}

/// 32-byte X25519 private decryption key (`srw1sec_...`, Owner-only secret).
#[derive(Clone)]
pub struct ArchiveSecretKey([u8; 32]);

impl Drop for ArchiveSecretKey {
    fn drop(&mut self) {
        wipe_bytes(&mut self.0);
    }
}

impl std::fmt::Debug for ArchiveSecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ArchiveSecretKey(<hidden>)")
    }
}

impl ArchiveSecretKey {
    /// Generates a fresh random X25519 key pair using the OS CSPRNG.
    pub fn generate() -> Result<Self, String> {
        let mut raw = [0u8; 32];
        SystemRandom::new()
            .fill(&mut raw)
            .map_err(|_| "OS randomness failed")?;
        Ok(Self::from_bytes(raw))
    }

    /// Constructs a secret key from 32 raw bytes (clamped per RFC 7748 on use).
    pub const fn from_bytes(raw: [u8; 32]) -> Self {
        Self(raw)
    }

    /// Deterministically derives an X25519 recipient key from an existing
    /// high-entropy Owner secret (`>= 16` bytes, e.g. `backup.key.k1` or Keep
    /// `master.key`) via HKDF-SHA256 without creating or rotating any secret.
    pub fn derive_from_seed(seed: &[u8]) -> Result<Self, String> {
        if seed.len() < 16 {
            return Err("seed must be at least 16 bytes".into());
        }
        let prk = Salt::new(HKDF_SHA256, b"spawn-raw-archive-derive-v1").extract(seed);
        let mut raw = [0u8; 32];
        prk.expand(&[b"x25519-recipient-v1"], KeyLen(32))
            .and_then(|okm| okm.fill(&mut raw))
            .map_err(|_| "HKDF-SHA256 derive failed")?;
        Ok(Self(raw))
    }

    /// Parses `srw1sec_<43 base64url chars>`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        Ok(Self(decode_key32(raw, SRW1_SECKEY_PREFIX, "secret")?))
    }

    /// Formats as `srw1sec_<43 base64url chars>`.
    pub fn encode(&self) -> String {
        format!("{SRW1_SECKEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(self.0))
    }

    /// Derives the corresponding X25519 public key.
    pub fn public_key(&self) -> ArchivePublicKey {
        ArchivePublicKey(x25519(self.0, BASEPOINT_U))
    }
}

fn decode_key32(raw: &str, prefix: &str, label: &str) -> Result<[u8; 32], String> {
    let enc = raw
        .trim()
        .strip_prefix(prefix)
        .ok_or_else(|| format!("{label} key must start with {prefix}"))?;
    URL_SAFE_NO_PAD
        .decode(enc)
        .map_err(|_| format!("invalid base64url in archive {label} key"))?
        .try_into()
        .map_err(|_| format!("archive {label} key must be 32 bytes"))
}

/// Encrypts `plaintext` into an `SRW1` container for `recipient`, applying
/// RFC 1952 `gzip` (`SRW1_FLAG_GZIP`) only when it strictly shrinks the payload.
pub fn seal(recipient: &ArchivePublicKey, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = GzBuilder::new().write(Vec::new(), Compression::default());
    encoder
        .write_all(plaintext)
        .map_err(|e| format!("gzip compress failed: {e}"))?;
    let compressed = encoder
        .finish()
        .map_err(|e| format!("gzip finish failed: {e}"))?;
    if compressed.len() < plaintext.len() {
        seal_with_flags(recipient, &compressed, SRW1_FLAG_GZIP)
    } else {
        seal_raw(recipient, plaintext)
    }
}

/// Encrypts `plaintext` verbatim (uncompressed, `flags = 0`) into an `SRW1` container.
pub fn seal_raw(recipient: &ArchivePublicKey, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    seal_with_flags(recipient, plaintext, 0)
}

fn seal_with_flags(
    recipient: &ArchivePublicKey,
    payload: &[u8],
    flags: u8,
) -> Result<Vec<u8>, String> {
    let rng = SystemRandom::new();
    let (mut eph, mut prefix) = ([0u8; 32], [0u8; 4]);
    rng.fill(&mut eph)
        .and_then(|()| rng.fill(&mut prefix))
        .map_err(|_| "OS randomness failed")?;
    let res = seal_with_flags_deterministic(recipient, payload, flags, eph, prefix);
    wipe_bytes(&mut eph);
    res
}

/// Deterministic uncompressed `SRW1` sealer (exposed for cross-language golden vector tests).
pub fn seal_deterministic(
    recipient: &ArchivePublicKey,
    plaintext: &[u8],
    ephemeral_priv: [u8; 32],
    nonce_prefix: [u8; 4],
) -> Result<Vec<u8>, String> {
    seal_with_flags_deterministic(recipient, plaintext, 0, ephemeral_priv, nonce_prefix)
}

/// Deterministic `SRW1` sealer with explicit header `flags` (exposed for golden vector tests).
pub fn seal_with_flags_deterministic(
    recipient: &ArchivePublicKey,
    payload: &[u8],
    flags: u8,
    ephemeral_priv: [u8; 32],
    nonce_prefix: [u8; 4],
) -> Result<Vec<u8>, String> {
    if (flags & !SRW1_KNOWN_FLAGS) != 0 {
        return Err("unsupported SRW1 flags".into());
    }
    let eph_pub = x25519(ephemeral_priv, BASEPOINT_U);
    let mut shared = x25519(ephemeral_priv, recipient.0);
    let key = make_aead_key(&mut shared, &eph_pub, &recipient.0)?;
    let mut header = [0u8; SRW1_HEADER_LEN];
    header[0..4].copy_from_slice(&SRW1_MAGIC);
    header[4] = flags;
    header[8..16].copy_from_slice(&recipient.key_id_bytes());
    header[16..48].copy_from_slice(&eph_pub);
    header[48..52].copy_from_slice(&nonce_prefix);
    let chunks = payload.len().div_ceil(SRW1_CHUNK_PLAIN_BYTES).max(1);
    let mut out = Vec::with_capacity(SRW1_HEADER_LEN + payload.len() + chunks * (4 + TAG_LEN));
    out.extend_from_slice(&header);
    for idx in 0..chunks {
        let start = idx * SRW1_CHUNK_PLAIN_BYTES;
        let end = (start + SRW1_CHUNK_PLAIN_BYTES).min(payload.len());
        let mut buf = Vec::with_capacity((end - start) + TAG_LEN);
        buf.extend_from_slice(&payload[start..end]);
        let aad = chunk_aad(&header, idx as u64, u8::from(idx + 1 == chunks));
        key.seal_in_place_append_tag(
            chunk_nonce(nonce_prefix, idx as u64),
            Aad::from(&aad),
            &mut buf,
        )
        .map_err(|_| "AES-256-GCM seal failed")?;
        let ct_len = u32::try_from(buf.len()).map_err(|_| "chunk overflow")?;
        out.extend_from_slice(&ct_len.to_be_bytes());
        out.extend_from_slice(&buf);
    }
    Ok(out)
}

/// Decrypts and authenticates an `SRW1` container using the Owner's private key.
pub fn open(secret: &ArchiveSecretKey, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let header: [u8; SRW1_HEADER_LEN] = ciphertext
        .get(..SRW1_HEADER_LEN)
        .and_then(|s| s.try_into().ok())
        .ok_or("SRW1 container shorter than 52-byte header")?;
    if header[0..4] != SRW1_MAGIC || (header[4] & !SRW1_KNOWN_FLAGS) != 0 || header[5..8] != [0; 3]
    {
        return Err("invalid SRW1 header magic or flags".into());
    }
    let rec_pub = secret.public_key();
    if header[8..16] != rec_pub.key_id_bytes() {
        return Err(format!(
            "SRW1 key mismatch: payload {}, key {}",
            hex_lower(&header[8..16]),
            rec_pub.key_id()
        ));
    }
    let eph_pub: [u8; 32] = header[16..48].try_into().map_err(|_| "ephemeral_pub")?;
    let prefix: [u8; 4] = header[48..52].try_into().map_err(|_| "nonce_prefix")?;
    let mut shared = x25519(secret.0, eph_pub);
    let key = make_aead_key(&mut shared, &eph_pub, &rec_pub.0)?;
    let mut pos = SRW1_HEADER_LEN;
    if pos == ciphertext.len() {
        return Err("SRW1 container has no chunks".into());
    }
    let mut payload = Vec::with_capacity(ciphertext.len().saturating_sub(SRW1_HEADER_LEN));
    let mut idx: u64 = 0;
    while pos < ciphertext.len() {
        let len_arr: [u8; 4] = ciphertext
            .get(pos..pos + 4)
            .and_then(|s| s.try_into().ok())
            .ok_or("SRW1 truncated chunk length")?;
        let ct_len = u32::from_be_bytes(len_arr) as usize;
        pos += 4;
        if !(TAG_LEN..=SRW1_CHUNK_PLAIN_BYTES + TAG_LEN).contains(&ct_len) {
            return Err("SRW1 invalid chunk length".into());
        }
        let chunk_ct = ciphertext
            .get(pos..pos + ct_len)
            .ok_or("SRW1 truncated chunk body")?;
        let aad = chunk_aad(&header, idx, u8::from(pos + ct_len == ciphertext.len()));
        let mut buf = chunk_ct.to_vec();
        let opened = key
            .open_in_place(chunk_nonce(prefix, idx), Aad::from(&aad), &mut buf)
            .map_err(|_| format!("SRW1 authentication failed at chunk {idx}"))?;
        payload.extend_from_slice(opened);
        pos += ct_len;
        idx += 1;
    }
    if (header[4] & SRW1_FLAG_GZIP) != 0 {
        let mut decoder = GzDecoder::new(payload.as_slice());
        let mut plain = Vec::new();
        let cap = MAX_SRW1_DECOMPRESSED_BYTES as u64;
        decoder
            .by_ref()
            .take(cap + 1)
            .read_to_end(&mut plain)
            .map_err(|e| format!("SRW1 gzip decompress failed: {e}"))?;
        if plain.len() > MAX_SRW1_DECOMPRESSED_BYTES {
            return Err("SRW1 decompressed payload exceeds limit".into());
        }
        if !decoder.into_inner().is_empty() {
            return Err("SRW1 trailing bytes after gzip stream".into());
        }
        Ok(plain)
    } else {
        Ok(payload)
    }
}

struct KeyLen(usize);
impl KeyType for KeyLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn make_aead_key(
    shared: &mut [u8; 32],
    eph_pub: &[u8; 32],
    rec_pub: &[u8; 32],
) -> Result<LessSafeKey, String> {
    if is_all_zero(shared) {
        wipe_bytes(shared);
        return Err("X25519 shared secret is all-zero".into());
    }
    let mut salt = [0u8; 64];
    salt[..32].copy_from_slice(eph_pub);
    salt[32..].copy_from_slice(rec_pub);
    let prk = Salt::new(HKDF_SHA256, &salt).extract(shared);
    wipe_bytes(shared);
    let mut cek = [0u8; 32];
    prk.expand(&[HKDF_INFO], KeyLen(32))
        .and_then(|okm| okm.fill(&mut cek))
        .map_err(|_| "HKDF-SHA256 failed")?;
    let unbound = UnboundKey::new(&AES_256_GCM, &cek).map_err(|_| "AES-256-GCM key init failed");
    wipe_bytes(&mut cek);
    Ok(LessSafeKey::new(unbound?))
}

fn chunk_nonce(prefix: [u8; 4], idx: u64) -> Nonce {
    let mut raw = [0u8; 12];
    raw[..4].copy_from_slice(&prefix);
    raw[4..].copy_from_slice(&idx.to_be_bytes());
    Nonce::assume_unique_for_key(raw)
}

fn chunk_aad(header: &[u8; SRW1_HEADER_LEN], idx: u64, is_final: u8) -> [u8; SRW1_HEADER_LEN + 9] {
    let mut aad = [0u8; SRW1_HEADER_LEN + 9];
    aad[..SRW1_HEADER_LEN].copy_from_slice(header);
    aad[SRW1_HEADER_LEN..SRW1_HEADER_LEN + 8].copy_from_slice(&idx.to_be_bytes());
    aad[SRW1_HEADER_LEN + 8] = is_final;
    aad
}

fn is_all_zero(bytes: &[u8; 32]) -> bool {
    bytes.iter().fold(0u8, |acc, &byte| acc | byte) == 0
}

fn wipe_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(&*bytes);
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

// Constant-time RFC 7748 X25519 over GF(2^255 - 19) (16 x 16-bit signed limbs, zero unsafe).
type Fe = [i64; 16];
const FE_ZERO: Fe = [0; 16];
const FE_ONE: Fe = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const FE_A24: Fe = [0xdb41, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

fn car25519(limbs: &mut Fe) {
    for idx in 0..16 {
        limbs[idx] += 1 << 16;
        let carry = limbs[idx] >> 16;
        limbs[(idx + 1) % 16] += if idx < 15 {
            carry - 1
        } else {
            38 * (carry - 1)
        };
        limbs[idx] -= carry << 16;
    }
}

fn sel25519(lhs: &mut Fe, rhs: &mut Fe, swap: i64) {
    let mask = !(swap - 1);
    for idx in 0..16 {
        let diff = mask & (lhs[idx] ^ rhs[idx]);
        lhs[idx] ^= diff;
        rhs[idx] ^= diff;
    }
}

fn pack25519(fe: &Fe) -> [u8; 32] {
    let mut cur = *fe;
    for _ in 0..3 {
        car25519(&mut cur);
    }
    let mut red = FE_ZERO;
    for _ in 0..2 {
        red[0] = cur[0] - 0xffed;
        for idx in 1..15 {
            red[idx] = cur[idx] - 0xffff - ((red[idx - 1] >> 16) & 1);
            red[idx - 1] &= 0xffff;
        }
        red[15] = cur[15] - 0x7fff - ((red[14] >> 16) & 1);
        let borrow = (red[15] >> 16) & 1;
        red[14] &= 0xffff;
        sel25519(&mut cur, &mut red, 1 - borrow);
    }
    std::array::from_fn(|i| u8::try_from((cur[i / 2] >> (8 * (i % 2))) & 0xff).unwrap_or(0))
}

fn fe_mul(lhs: &Fe, rhs: &Fe) -> Fe {
    let mut prod = [0i64; 31];
    for idx in 0..16 {
        for jdx in 0..16 {
            prod[idx + jdx] += lhs[idx] * rhs[jdx];
        }
    }
    for idx in 0..15 {
        prod[idx] += 38 * prod[idx + 16];
    }
    let mut out = FE_ZERO;
    out.copy_from_slice(&prod[..16]);
    car25519(&mut out);
    car25519(&mut out);
    out
}

fn x25519(scalar: [u8; 32], u_coord: [u8; 32]) -> [u8; 32] {
    let mut clamped = scalar;
    clamped[0] &= 0xf8;
    clamped[31] = (clamped[31] & 0x7f) | 0x40;
    let mut x1 =
        std::array::from_fn(|i| i64::from(u_coord[2 * i]) + (i64::from(u_coord[2 * i + 1]) << 8));
    x1[15] &= 0x7fff;
    let (mut x2, mut x3, mut z2, mut z3) = (FE_ONE, x1, FE_ZERO, FE_ONE);
    let add = |l: &Fe, r: &Fe| std::array::from_fn(|i| l[i] + r[i]);
    let sub = |l: &Fe, r: &Fe| std::array::from_fn(|i| l[i] - r[i]);
    for bit in (0..=254).rev() {
        let swap = i64::from((clamped[bit >> 3] >> (bit & 7)) & 1);
        sel25519(&mut x2, &mut x3, swap);
        sel25519(&mut z2, &mut z3, swap);
        let sum_a = add(&x2, &z2);
        x2 = sub(&x2, &z2);
        z2 = add(&x3, &z3);
        x3 = sub(&x3, &z3);
        z3 = fe_mul(&sum_a, &sum_a);
        let sq_b = fe_mul(&x2, &x2);
        x2 = fe_mul(&z2, &x2);
        z2 = fe_mul(&x3, &sum_a);
        let cross = add(&x2, &z2);
        x2 = sub(&x2, &z2);
        x3 = fe_mul(&x2, &x2);
        z2 = sub(&z3, &sq_b);
        x2 = add(&fe_mul(&z2, &FE_A24), &z3);
        z2 = fe_mul(&z2, &x2);
        x2 = fe_mul(&z3, &sq_b);
        z3 = fe_mul(&x3, &x1);
        x3 = fe_mul(&cross, &cross);
        sel25519(&mut x2, &mut x3, swap);
        sel25519(&mut z2, &mut z3, swap);
    }
    let mut inv = z2;
    for bit in (0..=253).rev() {
        inv = fe_mul(&inv, &inv);
        if bit != 2 && bit != 4 {
            inv = fe_mul(&inv, &z2);
        }
    }
    let res = fe_mul(&x2, &inv);
    wipe_bytes(&mut clamped);
    pack25519(&res)
}

#[cfg(test)]
#[path = "raw_archive_tests.rs"]
mod tests;
