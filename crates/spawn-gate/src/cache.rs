//! Deterministic SHA-256 base cache key computation matching the dimensions
//! of `objective_key` in `scripts/rsi/gate.sh`.
//!
//! The shell key is the SHA-256 of a length-free text envelope
//! (`base %s\nscenario %s\n%s\ntoolchain %s\nscenarios %s\nbinds %s\n`
//! plus an optional `runs alone` line and the `depends_on` file contents).
//! The Rust key uses explicit u64-LE length prefixes for every field so that
//! field boundaries cannot be confused by embedded newlines or NUL bytes, and
//! uses the `spawn-gate-base-v2` domain label so v1 keys (which only covered
//! commit, scenario name/bytes, one build hook and a gate version) can never
//! collide with v2 entries.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

/// Domain label for the v2 key envelope.
pub const BASE_CACHE_KEY_PREFIX: &str = "spawn-gate-base-v2";

/// Every input that decides a cached baseline scenario result.
///
/// All borrowed so the CLI and the runner can pass file bytes without
/// copying; the key itself is an owned hex string.
#[derive(Debug, Clone)]
pub struct BaseCacheKeyInputs<'a> {
    /// Base commit SHA (the shell `base <commit>` line).
    pub base_commit: &'a str,
    /// Canonical scenario file name (for example `001-objective.sh`).
    pub scenario_name: &'a str,
    /// Scenario script bytes (the shell hashes the scenario blob; for a
    /// committed scenario that is exactly the file's raw bytes).
    pub scenario_bytes: &'a [u8],
    /// Fingerprint of the gate script and the URL parser it sources
    /// (`gate_key`).
    pub gate_key: &'a str,
    /// Toolchain fingerprint (`toolchain_key`).
    pub toolchain_key: &'a str,
    /// Fingerprint of the scenarios directory contents (`scenarios_key`).
    pub scenarios_key: &'a str,
    /// Fingerprint of the sandbox bind specification (`binds_key`).
    pub binds_key: &'a str,
    /// Whether the scenario declares it must run alone (the shell emits a
    /// `runs alone` line when `runs_alone "$scenario"` succeeds).
    pub runs_alone: bool,
    /// Controller files the scenario depends on, as `(name, bytes)` pairs.
    /// The pairs are sorted by name internally, so callers may pass them in
    /// any order.
    pub depends_on: &'a [(&'a str, &'a [u8])],
}

/// SHA-256 digest keying one `(base commit, scenario, environment)` baseline
/// result. The inner string is the 64-character lowercase hex digest.
///
/// `Ord`/`PartialOrd` order the hex strings lexicographically so the key can
/// be the typed key of a `BTreeMap` cache store (Codex R3 P1 #10).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BaseCacheKey(String);

impl BaseCacheKey {
    /// Compute the deterministic lowercase hex v2 key for the given inputs.
    pub fn compute_v2(inputs: &BaseCacheKeyInputs<'_>) -> Self {
        let mut hasher = Sha256::new();
        hash_field(&mut hasher, BASE_CACHE_KEY_PREFIX.as_bytes());

        hash_field(&mut hasher, b"base");
        hash_field(&mut hasher, inputs.base_commit.as_bytes());

        hash_field(&mut hasher, b"scenario");
        hash_field(&mut hasher, inputs.scenario_name.as_bytes());
        hash_field(&mut hasher, inputs.scenario_bytes);

        hash_field(&mut hasher, b"gate");
        hash_field(&mut hasher, inputs.gate_key.as_bytes());

        hash_field(&mut hasher, b"toolchain");
        hash_field(&mut hasher, inputs.toolchain_key.as_bytes());

        hash_field(&mut hasher, b"scenarios");
        hash_field(&mut hasher, inputs.scenarios_key.as_bytes());

        hash_field(&mut hasher, b"binds");
        hash_field(&mut hasher, inputs.binds_key.as_bytes());

        hash_field(&mut hasher, b"runs-alone");
        hash_field(&mut hasher, if inputs.runs_alone { b"1" } else { b"0" });

        // Normalize dependency order: the shell walks declared needs in
        // scenario order and then sorts the missing list, while the key
        // envelope itself appends `depends_on` output in filesystem order;
        // the Rust contract makes the key independent of caller ordering.
        let mut deps: Vec<(&str, &[u8])> = inputs.depends_on.to_vec();
        deps.sort_by(|a, b| a.0.cmp(b.0));
        hash_field(&mut hasher, b"depends-on");
        hash_field(&mut hasher, &(deps.len() as u64).to_le_bytes());
        for (name, bytes) in deps {
            hash_field(&mut hasher, name.as_bytes());
            hash_field(&mut hasher, bytes);
        }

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

/// Append one length-prefixed field: the u64-LE byte length followed by the
/// raw bytes. Length prefixes make the encoding unambiguous even when field
/// contents contain separators or NUL bytes.
fn hash_field(hasher: &mut Sha256, bytes: &[u8]) {
    let len = bytes.len() as u64;
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_inputs() -> BaseCacheKeyInputs<'static> {
        BaseCacheKeyInputs {
            base_commit: "0123456789abcdef0123456789abcdef01234567",
            scenario_name: "001-objective.sh",
            scenario_bytes: b"#!/bin/sh\nexit 1\n",
            gate_key: "gate-blob-sha",
            toolchain_key: "rustc-1.95.0",
            scenarios_key: "scenarios-dir-sha",
            binds_key: "binds-spec-sha",
            runs_alone: false,
            depends_on: &[("controller/helper.sh", b"echo helper")],
        }
    }

    #[test]
    fn key_is_deterministic_64_lower_hex() {
        let k1 = BaseCacheKey::compute_v2(&base_inputs());
        let k2 = BaseCacheKey::compute_v2(&base_inputs());
        assert_eq!(k1.as_str(), k2.as_str());
        assert_eq!(k1.as_str().len(), 64);
        assert!(k1.as_str().chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(k1.as_str(), k1.as_str().to_lowercase());
    }

    #[test]
    fn every_dimension_changes_the_key() {
        let baseline = BaseCacheKey::compute_v2(&base_inputs());
        let mut changed: Vec<(&str, BaseCacheKey)> = Vec::new();

        let mut i = base_inputs();
        i.base_commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        changed.push(("base_commit", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.scenario_name = "002-other.sh";
        changed.push(("scenario_name", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.scenario_bytes = b"#!/bin/sh\nexit 0\n";
        changed.push(("scenario_bytes", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.gate_key = "other-gate";
        changed.push(("gate_key", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.toolchain_key = "rustc-1.94.0";
        changed.push(("toolchain_key", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.scenarios_key = "other-scenarios";
        changed.push(("scenarios_key", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.binds_key = "other-binds";
        changed.push(("binds_key", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.runs_alone = true;
        changed.push(("runs_alone", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.depends_on = &[("controller/helper.sh", b"echo changed")];
        changed.push(("dep_bytes", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.depends_on = &[("controller/other.sh", b"echo helper")];
        changed.push(("dep_name", BaseCacheKey::compute_v2(&i)));

        let mut i = base_inputs();
        i.depends_on = &[
            ("controller/helper.sh", b"echo helper"),
            ("controller/extra.sh", b"echo extra"),
        ];
        changed.push(("dep_added", BaseCacheKey::compute_v2(&i)));

        for (name, key) in &changed {
            assert_ne!(
                key.as_str(),
                baseline.as_str(),
                "dimension `{name}` must change the cache key"
            );
        }
        // All perturbed keys are mutually distinct as well.
        for a in 0..changed.len() {
            for b in (a + 1)..changed.len() {
                assert_ne!(
                    changed[a].1.as_str(),
                    changed[b].1.as_str(),
                    "dimensions {} and {} collided",
                    changed[a].0,
                    changed[b].0
                );
            }
        }
    }

    #[test]
    fn depends_on_order_is_normalized() {
        let deps_ab: &[(&str, &[u8])] = &[
            ("controller/a.sh", b"a-bytes"),
            ("controller/b.sh", b"b-bytes"),
        ];
        let deps_ba: &[(&str, &[u8])] = &[
            ("controller/b.sh", b"b-bytes"),
            ("controller/a.sh", b"a-bytes"),
        ];
        let mut i_ab = base_inputs();
        i_ab.depends_on = deps_ab;
        let mut i_ba = base_inputs();
        i_ba.depends_on = deps_ba;
        let k_ab = BaseCacheKey::compute_v2(&i_ab);
        let k_ba = BaseCacheKey::compute_v2(&i_ba);
        assert_eq!(k_ab.as_str(), k_ba.as_str());

        // Same names with swapped bytes are a different key.
        let deps_swap: &[(&str, &[u8])] = &[
            ("controller/a.sh", b"b-bytes"),
            ("controller/b.sh", b"a-bytes"),
        ];
        let mut i_swap = base_inputs();
        i_swap.depends_on = deps_swap;
        let k_swap = BaseCacheKey::compute_v2(&i_swap);
        assert_ne!(k_ab.as_str(), k_swap.as_str());
    }

    #[test]
    fn length_prefixes_keep_boundaries_unambiguous() {
        // Two fields whose contents could run together without length
        // prefixes must still hash differently.
        let mut k1_input = base_inputs();
        k1_input.scenario_name = "ab";
        k1_input.scenario_bytes = b"c";
        let k1 = BaseCacheKey::compute_v2(&k1_input);

        let mut k2_input = base_inputs();
        k2_input.scenario_name = "a";
        k2_input.scenario_bytes = b"bc";
        let k2 = BaseCacheKey::compute_v2(&k2_input);
        assert_ne!(k1.as_str(), k2.as_str());
    }
}
