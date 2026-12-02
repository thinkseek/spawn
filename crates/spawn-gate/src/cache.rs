//! Deterministic SHA-256 base cache key computation matching `scripts/rsi/gate.sh`.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

/// SHA-256 digest keying one `(base_commit, scenario, build_hook, gate_version)` tuple.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BaseCacheKey(String);

impl BaseCacheKey {
    /// Compute the deterministic lowercase hex key for caching baseline scenario results.
    pub fn compute(
        base_commit: &str,
        scenario_name: &str,
        scenario_bytes: &[u8],
        build_hook_bytes: &[u8],
        gate_version: &str,
    ) -> Self {
        let mut hasher = Sha256::new();
        hash_field(&mut hasher, b"spawn-gate-base-v1");
        hash_field(&mut hasher, base_commit.as_bytes());
        hash_field(&mut hasher, scenario_name.as_bytes());
        hash_field(&mut hasher, scenario_bytes);
        hash_field(&mut hasher, build_hook_bytes);
        hash_field(&mut hasher, gate_version.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }

    /// Borrow the 64-character lowercase hex digest string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn hash_field(hasher: &mut Sha256, bytes: &[u8]) {
    let len = bytes.len() as u64;
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
}
