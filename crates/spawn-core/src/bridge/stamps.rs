//! The timestamps a binding is checked by ([`rfc3339_ms`], [`BIND_SKEW_MS`]).

pub(super) const BIND_SKEW_MS: u64 = 5_000;

pub(super) fn rfc3339_ms(text: &str) -> Option<i64> {
    crate::time::parse_rfc3339_ms(text)
}
