//! Times an engine writes, read as milliseconds since the epoch.

/// Milliseconds since the epoch of an RFC 3339 timestamp.
pub fn utc_ms(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.get(10) != Some(&b'T') || b.last() == Some(&b'z') || text.starts_with("0000-") {
        return None;
    }
    crate::time::parse_rfc3339_ms(text)
}
