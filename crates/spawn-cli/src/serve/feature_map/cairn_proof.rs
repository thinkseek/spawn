//! Offline fail-closed SHA-256 summary of all Cairn proof kernels:
//! the 4 sealed `spec/intent/cairn.proof.json` kernels plus all per-kernel
//! `spec/cairn/*.proof.json` proofs. Always returns a value; never fails the endpoint.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PROOF_REL: &str = "spec/intent/cairn.proof.json";
const INTENT_KERNELS: [&str; 4] = [
    "gate_policy",
    "node_upgrade",
    "quota_routing",
    "task_lifecycle",
];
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

struct SpecKernel {
    name: &'static str,
    proof_rel: &'static str,
    ca_rel: &'static str,
    rust_rel: &'static str,
    proof_bytes: &'static [u8],
    ca_bytes: &'static [u8],
    rust_bytes: &'static [u8],
}

macro_rules! spec_kernel {
    ($name:literal, $rust:literal) => {
        SpecKernel {
            name: $name,
            proof_rel: concat!("spec/cairn/", $name, ".proof.json"),
            ca_rel: concat!("spec/cairn/", $name, ".ca"),
            rust_rel: $rust,
            proof_bytes: include_bytes!(concat!(
                "../../../../../spec/cairn/",
                $name,
                ".proof.json"
            )),
            ca_bytes: include_bytes!(concat!("../../../../../spec/cairn/", $name, ".ca")),
            rust_bytes: include_bytes!(concat!("../../../../../", $rust)),
        }
    };
}

const SPEC_KERNELS: [SpecKernel; 17] = [
    spec_kernel!(
        "agent_control_lease",
        "crates/spawn-cli/src/serve/agent_lease_verified.rs"
    ),
    spec_kernel!(
        "baseline_ttl_fence",
        "crates/spawn-cli/src/serve/feature_map/baseline_ttl_fence_verified.rs"
    ),
    spec_kernel!(
        "canary_routing",
        "crates/spawn-cli/src/grading/canary_routing_verified.rs"
    ),
    spec_kernel!(
        "cas_gc_fence",
        "crates/spawn-cas/src/cas_gc_fence_verified.rs"
    ),
    spec_kernel!(
        "effect_scoring",
        "crates/spawn-core/src/grading/resource_router/effect_scoring_verified.rs"
    ),
    spec_kernel!(
        "feature_priority",
        "crates/spawn-core/src/feature_priority_verified.rs"
    ),
    spec_kernel!(
        "feature_truth_rollup",
        "crates/spawn-cli/src/serve/feature_map/feature_truth_rollup_verified.rs"
    ),
    spec_kernel!(
        "gate_pregate_scheduler",
        "crates/spawn-cli/src/integrate/gate_pregate_scheduler_verified.rs"
    ),
    spec_kernel!(
        "grading_calibration",
        "crates/spawn-core/src/grading/calibration_verified.rs"
    ),
    spec_kernel!(
        "l0_budget",
        "crates/spawn-core/src/l0_budget/cairn_verified.rs"
    ),
    spec_kernel!(
        "lease_fence",
        "crates/spawn-core/src/node_proto/lease_fence_verified.rs"
    ),
    spec_kernel!(
        "mission_halt_fence",
        "crates/spawn-core/src/verified/mission_halt_fence.rs"
    ),
    spec_kernel!(
        "ops_triage",
        "crates/spawn-cli/src/ops/ops_triage_verified.rs"
    ),
    spec_kernel!(
        "result_outcome",
        "crates/spawn-core/src/node_proto/result_outcome_verified.rs"
    ),
    spec_kernel!(
        "task_recovery_aimd",
        "crates/spawn-core/src/task_recovery_verified.rs"
    ),
    spec_kernel!(
        "three_pillar_score",
        "crates/spawn-cli/src/grading/three_pillar_score_verified.rs"
    ),
    spec_kernel!(
        "tier_watermarks",
        "crates/spawn-core/src/node_proto/tier_watermarks_verified.rs"
    ),
];

pub(super) fn summary() -> Value {
    resolve_root().map_or_else(summarize_embedded, |root| summarize_root(&root))
}

/// Verify compile-time embedded sealed manifests and repo artifacts for all registered kernels.
pub(super) fn summarize_embedded() -> Value {
    summarize_with(|rel| embedded_bytes(rel).map(<[u8]>::to_vec))
}

/// Verify all registered manifests under `root` and build the unified summary.
pub(super) fn summarize_root(root: &Path) -> Value {
    summarize_with(|rel| std::fs::read(root.join(rel)).ok())
}

#[cfg(test)]
pub(super) fn registered_spec_kernels() -> Vec<(&'static str, &'static str)> {
    SPEC_KERNELS.iter().map(|k| (k.name, k.rust_rel)).collect()
}

#[cfg(test)]
pub(super) fn is_embedded(rel: &str) -> bool {
    embedded_bytes(rel).is_some()
}

fn embedded_bytes(rel: &str) -> Option<&'static [u8]> {
    if rel == PROOF_REL {
        return Some(EMBEDDED_PROOF);
    }
    if let Some((_, b)) = EMBEDDED_FILES.iter().find(|(k, _)| *k == rel) {
        return Some(b);
    }
    SPEC_KERNELS.iter().find_map(|k| {
        if k.proof_rel == rel {
            Some(k.proof_bytes)
        } else if k.ca_rel == rel {
            Some(k.ca_bytes)
        } else if k.rust_rel == rel {
            Some(k.rust_bytes)
        } else {
            None
        }
    })
}

fn summarize_with(read_file: impl Fn(&str) -> Option<Vec<u8>>) -> Value {
    let mut out = verify_intent(&read_file);
    let mut kernels = out["kernels"]
        .take()
        .as_array()
        .cloned()
        .unwrap_or_default();
    kernels.extend(
        SPEC_KERNELS
            .iter()
            .map(|s| verify_spec_kernel(s, &read_file)),
    );
    let kernels_total = kernels.len();
    let kernels_ok = kernels.iter().filter(|k| k["verified_ok"] == true).count();
    let verified_ok = out["verified_ok"] == true && kernels_ok == kernels_total;
    out["verified_ok"] = json!(verified_ok);
    out["kernels_ok"] = json!(kernels_ok);
    out["kernels_total"] = json!(kernels_total);
    out["kernels"] = Value::Array(kernels);
    if !verified_ok && out.get("reason").is_none() {
        out["reason"] = json!("kernel_failed");
    }
    out
}

fn verify_intent(read_file: &impl Fn(&str) -> Option<Vec<u8>>) -> Value {
    let Some(proof) = read_file(PROOF_REL).and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        let reason = if read_file(PROOF_REL).is_none() {
            "proof_missing"
        } else {
            "proof_unparseable"
        };
        let kernels: Vec<Value> = INTENT_KERNELS
            .iter()
            .map(|n| {
                kernel_json(
                    n,
                    PROOF_REL,
                    Some(reason),
                    (0, 1),
                    (0, ARTIFACTS.len()),
                    &Value::Null,
                    &Value::Null,
                )
            })
            .collect();
        return json!({"verified_ok": false, "units": 0, "ops_count": 0, "ir_sha256": Value::Null, "unit_names": [], "verified_cases": Value::Null, "sources_verified": 0, "reason": reason, "kernels": kernels});
    };
    let (header_reason, ir) = check_header(&proof);
    let (src_reason, src_ok, _, statuses, units, ops) =
        check_sources(&proof, "spec/intent", read_file, true);
    let (mut art_ok, mut art_reason) = (0usize, None);
    for (rel, key) in ARTIFACTS {
        let want = proof.get(key).and_then(Value::as_str).unwrap_or("");
        match check_hash(
            read_file(rel).as_deref(),
            want,
            "artifact_missing",
            "artifact_mismatch",
        ) {
            None => art_ok += 1,
            Some(r) => {
                art_reason.get_or_insert(r);
            }
        }
    }
    let mut ok = header_reason.is_none() && src_reason.is_none() && art_reason.is_none();
    let kernels: Vec<Value> = INTENT_KERNELS
        .iter()
        .map(|name| {
            let file = format!("{name}.ca");
            let s_reason = statuses
                .iter()
                .find(|(p, _)| *p == file)
                .map_or(Some("source_missing"), |(_, r)| *r);
            let k_reason = header_reason.or(s_reason).or(art_reason);
            ok &= k_reason.is_none();
            kernel_json(
                name,
                PROOF_REL,
                k_reason,
                (usize::from(s_reason.is_none()), 1),
                (art_ok, ARTIFACTS.len()),
                &Value::Null,
                &proof,
            )
        })
        .collect();
    let mut out = json!({
        "verified_ok": ok, "units": units.len(), "ops_count": ops, "ir_sha256": ir,
        "unit_names": units, "verified_cases": proof.get("verified_cases").cloned().unwrap_or(Value::Null),
        "sources_verified": src_ok, "kernels": kernels,
    });
    if let Some(r) = header_reason.or(src_reason).or(art_reason) {
        out["reason"] = json!(r);
    }
    out
}

fn verify_spec_kernel(spec: &SpecKernel, read_file: &impl Fn(&str) -> Option<Vec<u8>>) -> Value {
    let Some(bytes) = read_file(spec.proof_rel) else {
        return kernel_json(
            spec.name,
            spec.proof_rel,
            Some("proof_missing"),
            (0, 1),
            (0, 1),
            &Value::Null,
            &Value::Null,
        );
    };
    let Ok(proof) = serde_json::from_slice::<Value>(&bytes) else {
        return kernel_json(
            spec.name,
            spec.proof_rel,
            Some("proof_unparseable"),
            (0, 1),
            (0, 1),
            &Value::Null,
            &Value::Null,
        );
    };
    let (header_reason, _) = check_spec_header(&proof);
    let (src_reason, src_ok, src_total, _, _, _) =
        check_sources(&proof, "spec/cairn", read_file, false);
    let want = proof
        .get("rust_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let art_reason = check_hash(
        read_file(spec.rust_rel).as_deref(),
        want,
        "artifact_missing",
        "artifact_mismatch",
    );
    let reason = header_reason.or(src_reason).or(art_reason);
    let cases = proof.get("verified_cases").unwrap_or(&Value::Null);
    kernel_json(
        spec.name,
        spec.proof_rel,
        reason,
        (src_ok, src_total),
        (usize::from(art_reason.is_none()), 1),
        cases,
        &proof,
    )
}

type SourceScan<'a> = (
    Option<&'static str>,
    usize,
    usize,
    Vec<(&'a str, Option<&'static str>)>,
    Vec<String>,
    usize,
);

fn check_sources<'a>(
    proof: &'a Value,
    dir: &str,
    read_file: &impl Fn(&str) -> Option<Vec<u8>>,
    decls: bool,
) -> SourceScan<'a> {
    let (mut ok, mut reason, mut statuses, mut units, mut ops) =
        (0usize, None, Vec::new(), Vec::new(), 0usize);
    let Some(sources) = proof
        .get("sources")
        .and_then(Value::as_array)
        .filter(|s| !s.is_empty())
    else {
        return (Some("sources_missing"), 0, 0, statuses, units, 0);
    };
    for src in sources {
        let (Some(rel), Some(want)) = (
            src.get("path").and_then(Value::as_str),
            src.get("sha256").and_then(Value::as_str),
        ) else {
            reason.get_or_insert("source_invalid");
            continue;
        };
        if !is_plain_rel(rel) {
            reason.get_or_insert("source_invalid");
            continue;
        }
        let data = read_file(&format!("{dir}/{rel}"));
        let r = check_hash(data.as_deref(), want, "source_missing", "source_mismatch");
        if let Some(err) = r {
            reason.get_or_insert(err);
        } else {
            ok += 1;
        }
        if decls && let Some(text) = data.and_then(|raw| String::from_utf8(raw).ok()) {
            count_decls(&text, &mut units, &mut ops);
        }
        statuses.push((rel, r));
    }
    (reason, ok, sources.len(), statuses, units, ops)
}

fn check_spec_header(proof: &Value) -> (Option<&'static str>, Value) {
    if proof.get("schema").and_then(Value::as_str) != Some("cairn.proof.v1") {
        let ir = proof
            .get("canonical_ir_sha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        return (
            Some("bad_schema"),
            if is_hex64(ir) { json!(ir) } else { Value::Null },
        );
    }
    match proof.get("canonical_ir_sha256") {
        Some(Value::Null) => (None, Value::Null),
        Some(Value::String(ir)) if is_hex64(ir) => (None, json!(ir)),
        _ => (Some("bad_ir_hash"), Value::Null),
    }
}

fn check_header(proof: &Value) -> (Option<&'static str>, Value) {
    let ir = proof
        .get("canonical_ir_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    if proof.get("schema").and_then(Value::as_str) != Some("cairn.proof.v1") {
        return (
            Some("bad_schema"),
            if is_hex64(ir) { json!(ir) } else { Value::Null },
        );
    }
    if !is_hex64(ir) {
        return (Some("bad_ir_hash"), Value::Null);
    }
    (None, json!(ir))
}

fn kernel_json(
    name: &str,
    proof_rel: &str,
    reason: Option<&str>,
    src: (usize, usize),
    art: (usize, usize),
    cases: &Value,
    proof: &Value,
) -> Value {
    json!({
        "kernel": name, "proof": proof_rel, "verified_ok": reason.is_none(),
        "reason": reason.map_or(Value::Null, |r| json!(r)),
        "sources_ok": src.0, "sources_total": src.1, "artifacts_ok": art.0, "artifacts_total": art.1,
        "verified_cases": cases,
        "canonical_ir_sha256": hash_field(proof, "canonical_ir_sha256"),
        "release_llvm_ir_sha256": hash_field(proof, "release_llvm_ir_sha256"),
        "rust_sha256": hash_field(proof, "rust_sha256"),
        "go_sha256": hash_field(proof, "go_sha256"),
    })
}

fn hash_field(proof: &Value, key: &str) -> Value {
    proof
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| is_hex64(s))
        .map_or(Value::Null, |s| json!(s))
}

fn check_hash(
    data: Option<&[u8]>,
    want: &str,
    missing: &'static str,
    mismatch: &'static str,
) -> Option<&'static str> {
    if !is_hex64(want) {
        return Some(mismatch);
    }
    data.map_or(Some(missing), |b| {
        (hash_bytes(b) != want).then_some(mismatch)
    })
}

fn count_decls(text: &str, units: &mut Vec<String>, ops: &mut usize) {
    for t in text.lines().map(str::trim) {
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
    if let Some(dir) = std::env::current_dir()
        .ok()?
        .ancestors()
        .find(|d| d.join(PROOF_REL).is_file())
    {
        return Some(dir.to_path_buf());
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .ok()
        .filter(|p| p.join(PROOF_REL).is_file())
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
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
