//! `spawn context verify-chain <file|->`: stateless, IO-free verification of
//! a serialized [`ChainBundle`], returning exit 0 with its [`ChainReceipt`] on
//! success or exit 1 with the full list of [`ChainViolation`]s on refusal.

use serde_json::{Value, json};
use spawn_core::coord::{ChainBundle, verify_chain};

use super::input::read_capped;

/// Maximum serialized [`ChainBundle`] size accepted on the CLI (16 MiB).
const MAX_CHAIN_BUNDLE_BYTES: usize = 16 * 1024 * 1024;

/// Usage text for `spawn context verify-chain`.
pub(crate) const VERIFY_CHAIN_USAGE: &str = "usage: spawn context verify-chain <file|->
      (checks a chain bundle JSON for continuity, scope, attestation, proof integrity,
       split monotonicity, and ADR-013 env hygiene; prints {ok, receipt|violations} and
       exits 0 when valid or 1 when refused)";

/// Parse a JSON [`ChainBundle`] and verify it without touching disk, DB, or env.
pub(crate) fn verify_bytes(bytes: &[u8]) -> Result<(i32, Value), String> {
    if bytes.len() > MAX_CHAIN_BUNDLE_BYTES {
        return Err(format!(
            "a chain bundle is at most {MAX_CHAIN_BUNDLE_BYTES} bytes, not {}",
            bytes.len()
        ));
    }
    let bundle: ChainBundle = serde_json::from_slice(bytes)
        .map_err(|error| format!("chain bundle JSON refused: {error}"))?;
    match verify_chain(&bundle) {
        Ok(receipt) => Ok((0, json!({ "ok": true, "receipt": receipt }))),
        Err(violations) => Ok((1, json!({ "ok": false, "violations": violations }))),
    }
}

/// Execute `spawn context verify-chain <file|->`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let [source] = rest else {
        return Err(VERIFY_CHAIN_USAGE.to_string());
    };
    let bytes = if source == "-" {
        read_capped(
            std::io::stdin().lock(),
            MAX_CHAIN_BUNDLE_BYTES,
            "a chain bundle",
        )?
    } else {
        let file =
            std::fs::File::open(source).map_err(|error| format!("read {source}: {error}"))?;
        read_capped(file, MAX_CHAIN_BUNDLE_BYTES, "a chain bundle")?
    };
    let (code, answer) = verify_bytes(&bytes)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_default()
    );
    Ok(code)
}
