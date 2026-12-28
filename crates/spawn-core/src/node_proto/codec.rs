//! The wire's scalar encodings that need no `base64`: lowercase hex, SHA-256,

use sha2::{Digest as _, Sha256};

use super::Error;

/// 2^53: every wire integer is below it (JSON numbers, `seq`, `ts_ms`).
pub const MAX_SAFE: u64 = 1 << 53;

/// The SHA-256 of the empty string, the signed-body hash of a GET.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// The raw SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256(bytes))
}

/// True when `text` is exactly `len` lowercase hex digits.
pub fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// True when `text` is `[a-z0-9][a-z0-9_-]{0,}` with at most `max_len` bytes.
pub(crate) fn is_bounded_id(text: &str, max_len: usize) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= max_len
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Fewest hex digits of a heartbeat's `build_sha` (an abbreviated commit).
pub const MIN_BUILD_SHA_LEN: usize = 7;
/// Most hex digits of a heartbeat's `build_sha` (a SHA-256 object name).
pub const MAX_BUILD_SHA_LEN: usize = 64;
/// Most bytes of a heartbeat's `node_version`.
pub const MAX_NODE_VERSION_LEN: usize = 64;

/// True when `text` is a commit id of 7 to 64 lowercase hex digits: a
pub fn is_build_sha(text: &str) -> bool {
    (MIN_BUILD_SHA_LEN..=MAX_BUILD_SHA_LEN).contains(&text.len()) && is_lower_hex(text, text.len())
}

/// True when `text` is 1 to 64 bytes of printable ASCII (`0x20..=0x7e`): a
pub fn is_node_version(text: &str) -> bool {
    (1..=MAX_NODE_VERSION_LEN).contains(&text.len())
        && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// The bytes of `len` lowercase hex digits; `None` for anything else.
pub fn unhex(text: &str, len: usize) -> Option<Vec<u8>> {
    if !is_lower_hex(text, len) || !len.is_multiple_of(2) {
        return None;
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => b - b'0',
        _ => b - b'a' + 10,
    };
    Some(
        text.as_bytes()
            .chunks_exact(2)
            .map(|pair| (nibble(pair[0]) << 4) | nibble(pair[1]))
            .collect(),
    )
}

/// A wire decimal: ASCII digits only, no sign, no leading zero (except `0`
pub fn parse_decimal(text: &str) -> Result<u64, Error> {
    let bytes = text.as_bytes();
    let canonical = !bytes.is_empty()
        && bytes.len() <= 16
        && bytes.iter().all(u8::is_ascii_digit)
        && (bytes[0] != b'0' || bytes.len() == 1);
    if !canonical {
        return Err(Error::Decimal);
    }
    let value: u64 = text.parse().map_err(|_| Error::Decimal)?;
    if value >= MAX_SAFE {
        return Err(Error::Decimal);
    }
    Ok(value)
}
