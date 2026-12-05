//! `spawn context verify-chain --trust-anchors <file> <file|->`: stateless,
//! IO-free verification of a serialized [`ChainBundle`] against out-of-bundle
//! Ed25519 trust anchors, returning exit 0 with its [`ChainReceipt`] on success
//! or exit 1 with the full list of [`ChainViolation`]s on refusal.

use std::path::Path;

use serde_json::{Value, json};
use spawn_core::coord::{ChainBundle, TrustPolicy, verify_chain};

use super::input::read_capped;
use crate::coord_store::keys::{load_trust_policy, verify_ed25519_raw};

/// Maximum serialized [`ChainBundle`] size accepted on the CLI (16 MiB).
pub(crate) const MAX_CHAIN_BUNDLE_BYTES: usize = 16 * 1024 * 1024;

/// Usage text for `spawn context verify-chain`.
pub(crate) const VERIFY_CHAIN_USAGE: &str =
    "usage: spawn context verify-chain --trust-anchors <file> <file|->
      (checks a chain bundle JSON for continuity, Merkle diff & scope, signed Ed25519
       attestation against --trust-anchors, proof integrity, split conservation, and
       ADR-013 env hygiene; prints {ok, receipt|violations} and exits 0 when valid or 1
       when refused)";

/// Parse a JSON [`ChainBundle`] and verify it against `trust` without touching disk, DB, or env.
pub(crate) fn verify_bytes(bytes: &[u8], trust: &TrustPolicy) -> Result<(i32, Value), String> {
    if bytes.len() > MAX_CHAIN_BUNDLE_BYTES {
        return Err(format!(
            "a chain bundle is at most {MAX_CHAIN_BUNDLE_BYTES} bytes, not {}",
            bytes.len()
        ));
    }
    let bundle: ChainBundle = serde_json::from_slice(bytes)
        .map_err(|error| format!("chain bundle JSON refused: {error}"))?;
    match verify_chain(&bundle, trust, verify_ed25519_raw) {
        Ok(receipt) => Ok((0, json!({ "ok": true, "receipt": receipt }))),
        Err(violations) => Ok((1, json!({ "ok": false, "violations": violations }))),
    }
}

fn parse_verify_args(rest: &[String]) -> Result<(String, String), String> {
    let mut trust_anchors: Option<String> = None;
    let mut source: Option<String> = None;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix("--trust-anchors=") {
            if trust_anchors.replace(val.to_string()).is_some() {
                return Err(format!("duplicate --trust-anchors\n{VERIFY_CHAIN_USAGE}"));
            }
        } else if arg == "--trust-anchors" {
            let val = iter
                .next()
                .ok_or_else(|| format!("--trust-anchors requires a path\n{VERIFY_CHAIN_USAGE}"))?;
            if trust_anchors.replace(val.clone()).is_some() {
                return Err(format!("duplicate --trust-anchors\n{VERIFY_CHAIN_USAGE}"));
            }
        } else if arg != "-" && arg.starts_with('-') {
            return Err(format!("unknown flag {arg}\n{VERIFY_CHAIN_USAGE}"));
        } else if source.replace(arg.clone()).is_some() {
            return Err(VERIFY_CHAIN_USAGE.to_string());
        }
    }
    let anchors = trust_anchors
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("--trust-anchors <file> is required\n{VERIFY_CHAIN_USAGE}"))?;
    let input = source.ok_or_else(|| VERIFY_CHAIN_USAGE.to_string())?;
    Ok((anchors, input))
}

/// Execute `spawn context verify-chain --trust-anchors <file> <file|->`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let (anchors_path, source) = parse_verify_args(rest)?;
    let trust = load_trust_policy(Path::new(&anchors_path))?;
    let bytes = if source == "-" {
        read_capped(
            std::io::stdin().lock(),
            MAX_CHAIN_BUNDLE_BYTES,
            "a chain bundle",
        )?
    } else {
        let file =
            std::fs::File::open(&source).map_err(|error| format!("read {source}: {error}"))?;
        read_capped(file, MAX_CHAIN_BUNDLE_BYTES, "a chain bundle")?
    };
    let (code, answer) = verify_bytes(&bytes, &trust)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_default()
    );
    Ok(code)
}
