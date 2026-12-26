//! `GET /api/features/truth` ([`feature_truth_answer`]): live cached truth or
//! fail-closed verified precomputed release snapshot (`feature-truth.json`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rustix::fd::OwnedFd;
use serde_json::{Value, json};
use spawn_core::coord::Sha256;

use crate::config::FeatureCoverageSource;
use crate::serve::{BAD_REQUEST, answers, now_ms};

use super::sources::{open_release_dir, open_release_file, read_regular_file_bounded};
use super::truth_target::resolve_truth_source;

const MAX_TRUTH_CACHE_ENTRIES: usize = 16;
const SNAPSHOT_TRUTH_FILE: &str = "feature-truth.json";
const MAX_SNAPSHOT_TRUTH_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SNAPSHOT_REGISTRY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TruthCacheKey {
    pub(super) canonical_root: PathBuf,
    pub(super) canonical_registry: PathBuf,
    pub(super) registry_mtime_nanos: u128,
    pub(super) registry_size: u64,
    pub(super) git_head: Option<String>,
    pub(super) today: String,
}

#[derive(Debug)]
pub(super) struct TruthCache {
    pub(super) entries: Vec<(TruthCacheKey, Arc<answers::Answer>)>,
    pub(super) cap: usize,
}

impl TruthCache {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap: cap.max(1),
        }
    }

    fn get(&mut self, key: &TruthCacheKey) -> Option<Arc<answers::Answer>> {
        let pos = self.entries.iter().position(|(seen, _)| seen == key)?;
        let entry = self.entries.remove(pos);
        let answer = Arc::clone(&entry.1);
        self.entries.push(entry);
        Some(answer)
    }

    pub(super) fn insert(&mut self, key: TruthCacheKey, answer: Arc<answers::Answer>) {
        self.entries.retain(|(seen, _)| {
            seen.canonical_root != key.canonical_root
                || seen.canonical_registry != key.canonical_registry
        });
        while self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((key, answer));
    }
}

static FEATURE_TRUTH_CACHE: OnceLock<Mutex<TruthCache>> = OnceLock::new();

pub(in crate::serve) fn feature_truth_answer(query: &str) -> answers::Answer {
    let source = match resolve_truth_source(query) {
        Ok(source) => source,
        Err((status, body)) => return answers::Answer::new(status, body.to_string(), None),
    };
    match source {
        FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } => {
            snapshot_truth_answer(&snapshot_path)
        }
        FeatureCoverageSource::LiveRepo { root, registry } => live_truth_answer(&root, &registry),
    }
}

fn live_truth_answer(root: &Path, registry_path: &Path) -> answers::Answer {
    let today = truth_utc_today();
    let cache_lock =
        FEATURE_TRUTH_CACHE.get_or_init(|| Mutex::new(TruthCache::new(MAX_TRUTH_CACHE_ENTRIES)));
    let Ok(key) = build_truth_cache_key(root, registry_path, &today) else {
        return compute_truth_answer(root, registry_path, None, &today);
    };
    if let Ok(mut cache) = cache_lock.lock()
        && let Some(hit) = cache.get(&key)
    {
        return hit.as_ref().clone();
    }
    let computed = Arc::new(compute_truth_answer(
        root,
        registry_path,
        key.git_head.as_deref(),
        &today,
    ));
    if computed.status == 200
        && let Ok(mut cache) = cache_lock.lock()
    {
        cache.insert(key, Arc::clone(&computed));
    }
    computed.as_ref().clone()
}

fn snapshot_truth_answer(snapshot_path: &Path) -> answers::Answer {
    match load_snapshot_truth(snapshot_path) {
        Ok(payload) => answers::answer("/api/features/truth", Ok(payload), BAD_REQUEST),
        Err(error) => answers::Answer::new(
            503,
            json!({"error": error, "code": "snapshot_truth_unavailable"}).to_string(),
            None,
        ),
    }
}

fn snap_err(msg: impl std::fmt::Display) -> String {
    format!("snapshot truth unavailable: {msg}")
}

fn extract_truth_bindings(truth: &Value) -> Result<(&str, &str), String> {
    let truth_head = truth
        .get("snapshot_head")
        .and_then(Value::as_str)
        .ok_or_else(|| snap_err("feature-truth.json lacks a string snapshot_head"))?;
    if !is_git_oid(truth_head) {
        return Err(snap_err(format!(
            "feature-truth.json snapshot_head {truth_head:?} is not a 40- or 64-character lowercase hex commit id"
        )));
    }
    let truth_registry_sha = truth
        .get("registry_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| snap_err("feature-truth.json lacks a string registry_sha256"))?;
    if !crate::feature_landings::is_sha256_hex(truth_registry_sha) {
        return Err(snap_err(format!(
            "feature-truth.json registry_sha256 {truth_registry_sha:?} is not 64 lowercase hex characters"
        )));
    }
    if let Some(git_head) = truth.get("git_head").and_then(Value::as_str)
        && !git_head.is_empty()
        && git_head != truth_head
    {
        return Err(snap_err(format!(
            "feature-truth.json git_head {git_head:?} does not match its snapshot_head {truth_head:?}"
        )));
    }
    Ok((truth_head, truth_registry_sha))
}

fn verify_snapshot_siblings(
    dir_fd: &OwnedFd,
    snapshot_path: &Path,
    coverage_name: &std::ffi::OsStr,
    truth_head: &str,
    truth_registry_sha: &str,
) -> Result<(), String> {
    let coverage_file = open_release_file(dir_fd, coverage_name).map_err(|e| {
        snap_err(format!(
            "open coverage snapshot {} through the pinned release directory with O_NOFOLLOW: {e}",
            snapshot_path.display()
        ))
    })?;
    let coverage =
        crate::feature_inventory::load_coverage_snapshot_from_file(coverage_file, snapshot_path)
            .map_err(|e| snap_err(format!("release binding: {e}")))?;
    if coverage.snapshot_head.as_deref() != Some(truth_head) {
        return Err(snap_err(format!(
            "feature-truth.json snapshot_head {truth_head} does not match feature-coverage.json snapshot_head {}",
            coverage.snapshot_head.as_deref().unwrap_or("<absent>")
        )));
    }
    if coverage.registry_sha256.as_deref() != Some(truth_registry_sha) {
        return Err(snap_err(format!(
            "feature-truth.json registry_sha256 {truth_registry_sha} does not match feature-coverage.json registry_sha256 {}",
            coverage.registry_sha256.as_deref().unwrap_or("<absent>")
        )));
    }
    let registry_file = open_release_file(dir_fd, "registry.json").map_err(|e| {
        snap_err(format!(
            "open sibling registry.json through the pinned release directory with O_NOFOLLOW: {e}; a symlink or non-regular entry is refused"
        ))
    })?;
    let registry_bytes =
        read_regular_file_bounded(registry_file, "registry.json", MAX_SNAPSHOT_REGISTRY_BYTES)
            .map_err(snap_err)?;
    let registry_sha = crate::feature_landings::sha256_hex(&registry_bytes);
    if registry_sha != truth_registry_sha {
        return Err(snap_err(format!(
            "sibling registry.json sha256 {registry_sha} does not match feature-truth.json registry_sha256 {truth_registry_sha}"
        )));
    }
    let registry: spawn_core::feature_coverage::FeatureRegistry =
        serde_json::from_slice(&registry_bytes)
            .map_err(|e| snap_err(format!("parse sibling registry.json: {e}")))?;
    if registry.schema_version != spawn_core::feature_coverage::SCHEMA_VERSION {
        return Err(snap_err(format!(
            "sibling registry.json schema_version {} is not {}",
            registry.schema_version,
            spawn_core::feature_coverage::SCHEMA_VERSION
        )));
    }
    Ok(())
}

fn load_snapshot_truth(snapshot_path: &Path) -> Result<Value, String> {
    let (dir_fd, coverage_name) = open_release_dir(snapshot_path).map_err(snap_err)?;
    let truth_file = open_release_file(&dir_fd, SNAPSHOT_TRUTH_FILE).map_err(|e| {
        snap_err(format!(
            "open sibling {SNAPSHOT_TRUTH_FILE} through the pinned release directory with O_NOFOLLOW: {e}; a missing, symlinked or unreadable truth artifact is refused (no source-tree crawl fallback)"
        ))
    })?;
    let truth_bytes =
        read_regular_file_bounded(truth_file, SNAPSHOT_TRUTH_FILE, MAX_SNAPSHOT_TRUTH_BYTES)
            .map_err(snap_err)?;
    let truth: Value = serde_json::from_slice(&truth_bytes)
        .map_err(|e| snap_err(format!("parse {SNAPSHOT_TRUTH_FILE}: {e}")))?;
    let (truth_head, truth_registry_sha) = extract_truth_bindings(&truth)?;
    verify_snapshot_siblings(
        &dir_fd,
        snapshot_path,
        coverage_name,
        truth_head,
        truth_registry_sha,
    )?;
    Ok(truth)
}

fn parse_feature_input_digests(payload: &Value) -> Option<BTreeMap<String, Sha256>> {
    let map = payload.get("feature_input_digests")?.as_object()?;
    let mut out = BTreeMap::new();
    for (id, value) in map {
        let digest = value.as_str()?.parse::<Sha256>().ok()?;
        out.insert(id.clone(), digest);
    }
    Some(out)
}

/// Load fail-closed `feature_input_digests` for `target_head` from `source`.
pub(super) fn load_feature_input_digests(
    source: &FeatureCoverageSource,
    target_head: &str,
) -> Option<BTreeMap<String, Sha256>> {
    match source {
        FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } => {
            let truth = load_snapshot_truth(snapshot_path).ok()?;
            (truth.get("snapshot_head").and_then(Value::as_str) == Some(target_head))
                .then(|| parse_feature_input_digests(&truth))
                .flatten()
        }
        FeatureCoverageSource::LiveRepo { root, registry } => {
            let canon = std::fs::canonicalize(root).ok()?;
            if git_head_sha(&canon).as_deref() != Some(target_head) {
                return None;
            }
            let ans = live_truth_answer(root, registry);
            if ans.status != 200 {
                return None;
            }
            let payload: Value = serde_json::from_str(&ans.body).ok()?;
            parse_feature_input_digests(&payload)
        }
    }
}

fn truth_utc_today() -> String {
    let stamp = crate::backup::Stamp::at(now_ms()).text();
    format!("{}-{}-{}", &stamp[0..4], &stamp[4..6], &stamp[6..8])
}

fn is_git_oid(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64)
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn resolve_rel(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn find_git_dirs(root: &Path) -> Option<(PathBuf, PathBuf)> {
    for dir in root.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some((dot_git.clone(), dot_git));
        }
        if meta.is_file() {
            let content = std::fs::read_to_string(&dot_git).ok()?;
            let raw = content.trim().strip_prefix("gitdir:")?.trim();
            let git_dir = resolve_rel(dir, raw);
            let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
                .map_or_else(|_| git_dir.clone(), |rel| resolve_rel(&git_dir, rel.trim()));
            return Some((git_dir, common_dir));
        }
        return None;
    }
    None
}

fn lookup_packed_ref(packed_refs: &Path, target_ref: &str) -> Option<String> {
    let contents = std::fs::read_to_string(packed_refs).ok()?;
    for line in contents.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        if let Some((sha, name)) = line.split_once(' ')
            && name.trim() == target_ref
            && is_git_oid(sha)
        {
            return Some(sha.to_string());
        }
    }
    None
}

fn git_head_sha(canonical_root: &Path) -> Option<String> {
    if let Some((git_dir, common_dir)) = find_git_dirs(canonical_root) {
        if let Ok(head_raw) = std::fs::read_to_string(git_dir.join("HEAD")) {
            let head = head_raw.trim();
            if let Some(rest) = head.strip_prefix("ref:") {
                let rel_ref = rest.trim();
                if !rel_ref.is_empty() && !rel_ref.contains("..") {
                    for base in [&git_dir, &common_dir] {
                        if let Ok(target) = std::fs::read_to_string(base.join(rel_ref))
                            && is_git_oid(target.trim())
                        {
                            return Some(target.trim().to_string());
                        }
                    }
                    if let Some(sha) = lookup_packed_ref(&common_dir.join("packed-refs"), rel_ref) {
                        return Some(sha);
                    }
                }
            } else if is_git_oid(head) {
                return Some(head.to_string());
            }
        }
    } else if crate::config::env_value("GIT_DIR").is_none() {
        return None;
    }
    let output = crate::sources::controller_git()
        .arg("-C")
        .arg(canonical_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn build_truth_cache_key(
    root: &Path,
    registry_path: &Path,
    today: &str,
) -> Result<TruthCacheKey, String> {
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|error| format!("resolve project root {}: {error}", root.display()))?;
    let canonical_registry = std::fs::canonicalize(registry_path).map_err(|error| {
        format!(
            "resolve feature registry {}: {error}",
            registry_path.display()
        )
    })?;
    let meta = std::fs::metadata(&canonical_registry)
        .map_err(|error| format!("stat feature registry {}: {error}", registry_path.display()))?;
    let registry_mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|ts| ts.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |dur| dur.as_nanos());
    Ok(TruthCacheKey {
        git_head: git_head_sha(&canonical_root),
        canonical_root,
        canonical_registry,
        registry_mtime_nanos,
        registry_size: meta.len(),
        today: today.to_string(),
    })
}

#[cfg(test)]
pub(super) fn compute_or_get_truth_answer(
    root: &Path,
    registry_path: &Path,
    today: &str,
    cache: &mut TruthCache,
) -> (Arc<answers::Answer>, bool) {
    let Ok(key) = build_truth_cache_key(root, registry_path, today) else {
        return (
            Arc::new(compute_truth_answer(root, registry_path, None, today)),
            false,
        );
    };
    if let Some(hit) = cache.get(&key) {
        return (hit, true);
    }
    let computed = Arc::new(compute_truth_answer(
        root,
        registry_path,
        key.git_head.as_deref(),
        today,
    ));
    if computed.status == 200 {
        cache.insert(key, Arc::clone(&computed));
    }
    (computed, false)
}

fn compute_truth_answer(
    root: &Path,
    registry_path: &Path,
    git_head: Option<&str>,
    today: &str,
) -> answers::Answer {
    answers::answer(
        "/api/features/truth",
        build_truth_payload(root, registry_path, git_head, today),
        BAD_REQUEST,
    )
}

pub(crate) fn build_truth_payload(
    root: &Path,
    registry_path: &Path,
    git_head: Option<&str>,
    today: &str,
) -> Result<Value, String> {
    let registry = crate::feature_inventory::load_registry(registry_path)?;
    let (code_graph, _) = crate::feature_inventory::build_code_graph(root, &registry.boundary)?;
    let policy = spawn_core::feature_deps::TruthPolicy::default();
    let truth_report = spawn_core::feature_deps::truth(&code_graph, &registry, &policy, today);
    let enforced = spawn_core::feature_deps::enforced_truth_violations(&truth_report);
    let purity_report = spawn_core::feature_deps::check_purity(&registry, Some(&code_graph));
    let production_tree =
        spawn_core::feature_deps::production_dependency_tree(&code_graph, &registry);
    let by_code = &truth_report.counts.by_code;
    let mut counts = json!({
        "error": truth_report.counts.error,
        "warn": truth_report.counts.warn,
        "info": truth_report.counts.info,
        "waived": truth_report.counts.waived,
        "enforced_violations": enforced.len(),
        "by_code": by_code,
    });
    for code in [
        "under_declared",
        "implied_only",
        "test_only_undeclared",
        "ghost",
        "inverted",
        "unverifiable",
        "static_cycle",
        "basis_without_note",
        "kernel_leak",
        "entrypoint_imported",
        "waiver_unused",
    ] {
        counts[code] = json!(by_code.get(code).copied().unwrap_or(0));
    }
    let feature_input_digests: BTreeMap<String, String> =
        crate::feature_closure::compute_feature_input_digests(root, &registry, &code_graph)?
            .into_iter()
            .map(|(id, digest)| (id, digest.to_string()))
            .collect();
    Ok(json!({
        "schema_version": spawn_core::feature_deps::TRUTH_SCHEMA_VERSION,
        "project": registry.boundary.project_name,
        "root": root.display().to_string(),
        "registry_path": registry_path.display().to_string(),
        "git_head": git_head,
        "today": today,
        "projection": truth_report.projection,
        "counts": counts,
        "enforced_violations": enforced,
        "findings": truth_report.findings,
        "purity": {
            "schema_version": purity_report.schema_version,
            "clean": purity_report.is_clean(),
            "counts": purity_report.counts,
            "findings": purity_report.findings,
        },
        "graph": {
            "units": code_graph.units.len(),
            "files": code_graph.files.len(),
            "edges": code_graph.edges.len(),
            "diagnostics": code_graph.diagnostics.len(),
        },
        "production_tree": production_tree,
        "feature_input_digests": feature_input_digests,
    }))
}
