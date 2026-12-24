//! Offline fail-closed SHA-256 summary of `spec/intent/cairn.proof.json`:
//! re-hashes pinned sources/artifacts; always returns a value, never fails the endpoint.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PROOF_REL: &str = "spec/intent/cairn.proof.json";
const ARTIFACTS: [(&str, &str); 3] = [
    ("spec/intent/cairn.h", "header_sha256"),
    ("spec/intent/cairn.release.ll", "release_llvm_ir_sha256"),
    (
        "crates/spawn-core/src/verified/cairn_verified.rs",
        "rust_sha256",
    ),
];
const EMBEDDED_PROOF: &[u8] = include_bytes!("../../../../../spec/intent/cairn.proof.json");
const EMBEDDED_FILES: [(&str, &[u8]); 7] = [
    (
        "spec/intent/cairn.h",
        include_bytes!("../../../../../spec/intent/cairn.h"),
    ),
    (
        "spec/intent/cairn.release.ll",
        include_bytes!("../../../../../spec/intent/cairn.release.ll"),
    ),
    (
        "crates/spawn-core/src/verified/cairn_verified.rs",
        include_bytes!("../../../../../crates/spawn-core/src/verified/cairn_verified.rs"),
    ),
    (
        "spec/intent/gate_policy.ca",
        include_bytes!("../../../../../spec/intent/gate_policy.ca"),
    ),
    (
        "spec/intent/node_upgrade.ca",
        include_bytes!("../../../../../spec/intent/node_upgrade.ca"),
    ),
    (
        "spec/intent/quota_routing.ca",
        include_bytes!("../../../../../spec/intent/quota_routing.ca"),
    ),
    (
        "spec/intent/task_lifecycle.ca",
        include_bytes!("../../../../../spec/intent/task_lifecycle.ca"),
    ),
];

pub(super) fn summary() -> Value {
    resolve_root().map_or_else(summarize_embedded, |root| summarize_root(&root))
}

/// Verify the compile-time embedded sealed manifest and artifacts (used on thin
/// control-plane hosts that ship only the binary without a local git checkout).
pub(super) fn summarize_embedded() -> Value {
    summarize_with(Some(EMBEDDED_PROOF.to_vec()), |rel| {
        EMBEDDED_FILES
            .iter()
            .find_map(|(k, v)| (*k == rel).then(|| (*v).to_vec()))
    })
}

/// Verify the manifest under `root` and build the summary.
pub(super) fn summarize_root(root: &Path) -> Value {
    summarize_with(std::fs::read(root.join(PROOF_REL)).ok(), |rel| {
        std::fs::read(root.join(rel)).ok()
    })
}

fn summarize_with(
    proof_bytes: Option<Vec<u8>>,
    read_file: impl Fn(&str) -> Option<Vec<u8>>,
) -> Value {
    let Some(bytes) = proof_bytes else {
        return fail("proof_missing");
    };
    let Ok(proof) = serde_json::from_slice::<Value>(&bytes) else {
        return fail("proof_unparseable");
    };
    let ir = proof
        .get("canonical_ir_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut ok =
        proof.get("schema").and_then(Value::as_str) == Some("cairn.proof.v1") && is_hex64(ir);
    let (mut units, mut ops, mut sources_ok) = (Vec::new(), 0usize, 0usize);
    let sources = proof.get("sources").and_then(Value::as_array);
    if sources.is_none() {
        ok = false;
    }
    if let Some(sources) = sources {
        for src in sources {
            let (Some(rel), Some(want)) = (
                src.get("path").and_then(Value::as_str),
                src.get("sha256").and_then(Value::as_str),
            ) else {
                ok = false;
                continue;
            };
            if !is_plain_rel(rel) {
                ok = false;
                continue;
            }
            let full_rel = format!("spec/intent/{rel}");
            let data = read_file(&full_rel);
            let matched = data.as_deref().map(hash_bytes).as_deref() == Some(want);
            ok &= matched;
            sources_ok += usize::from(matched);
            if let Some(text) = data.and_then(|raw| String::from_utf8(raw).ok()) {
                count_decls(&text, &mut units, &mut ops);
            }
        }
    }
    for (rel, key) in ARTIFACTS {
        let want = proof.get(key).and_then(Value::as_str).unwrap_or("");
        ok &= is_hex64(want) && read_file(rel).as_deref().map(hash_bytes).as_deref() == Some(want);
    }
    json!({
        "verified_ok": ok, "units": units.len(), "ops_count": ops,
        "ir_sha256": if is_hex64(ir) { json!(ir) } else { Value::Null },
        "unit_names": units,
        "verified_cases": proof.get("verified_cases").cloned().unwrap_or(Value::Null),
        "sources_verified": sources_ok,
    })
}

fn fail(reason: &str) -> Value {
    json!({"verified_ok": false, "units": 0, "ops_count": 0, "ir_sha256": Value::Null,
           "unit_names": [], "verified_cases": Value::Null, "sources_verified": 0, "reason": reason})
}

fn count_decls(text: &str, units: &mut Vec<String>, ops: &mut usize) {
    for line in text.lines() {
        let t = line.trim();
        if let Some(name) = t
            .strip_prefix("unit ")
            .and_then(|r| r.split_whitespace().next())
        {
            units.push(name.to_owned());
        } else if t.starts_with("op ") {
            *ops += 1;
        }
    }
}

/// `SPAWN_FEATURE_ROOT`, a cwd ancestor with the proof, then `CARGO_MANIFEST_DIR/../..`.
fn resolve_root() -> Option<PathBuf> {
    if let Some(root) = crate::config::env_value("SPAWN_FEATURE_ROOT")
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.join(PROOF_REL).is_file())
    {
        return Some(root);
    }
    let cwd = std::env::current_dir().ok()?;
    if let Some(dir) = cwd.ancestors().find(|d| d.join(PROOF_REL).is_file()) {
        return Some(dir.to_path_buf());
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .ok()
        .filter(|p| p.join(PROOF_REL).is_file())
}

fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_plain_rel(rel: &str) -> bool {
    !rel.starts_with('/') && !rel.contains("..") && Path::new(rel).components().count() == 1
}
