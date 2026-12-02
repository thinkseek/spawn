//! Shared safe-integer domain for `FoldSpec` integer literals.
//!
//! All targets must agree on the JavaScript safe-integer range
//! `[-(2^53 - 1), 2^53 - 1]` (the same domain `Number.isSafeInteger`
//! enforces in the TypeScript validators). Rust stores literals in `i64`
//! (which can represent the full `±2^63` range), and SQL uses `bigint`, but
//! a literal outside the safe range would lose precision when serialized
//! through JSON/JS and break cross-target parity. The parser rejects such
//! literals with an exact span; the checker walks the whole AST as a
//! backstop.

/// Largest integer exactly representable as a JavaScript `number`: `2^53 - 1`.
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Smallest safe integer: `-(2^53 - 1)`.
pub const MIN_SAFE_INTEGER: i64 = -9_007_199_254_740_991;

/// Return `true` when `n` lies in the shared safe-integer domain.
#[must_use]
pub fn is_safe_integer(n: i64) -> bool {
    (MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundaries_are_safe() {
        assert!(is_safe_integer(MAX_SAFE_INTEGER));
        assert!(is_safe_integer(MIN_SAFE_INTEGER));
        assert!(is_safe_integer(0));
        // Existing millisecond timestamps (~1.7e12) fit comfortably.
        assert!(is_safe_integer(1_733_000_000_000));
    }

    #[test]
    fn beyond_boundaries_are_rejected() {
        assert!(!is_safe_integer(MAX_SAFE_INTEGER + 1));
        assert!(!is_safe_integer(MIN_SAFE_INTEGER - 1));
        assert!(!is_safe_integer(i64::MAX));
        assert!(!is_safe_integer(i64::MIN));
    }
}
